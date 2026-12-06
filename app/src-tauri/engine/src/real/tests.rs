//! RealEngine tests that run on any platform: the recorder is a fake that
//! writes real journal rows and segment files, everything else is the real
//! thing (settings and enrollment files, token store, recovery, uploader).

use super::*;
use crate::shell::{
    resume_after_install, seal_before_install, seal_before_quit, seal_before_session_end,
    tray_click, ExitGate, Sealed, TrayMenu,
};
use crate::store::{FileTokenStore, SETTINGS_FILE};
use segcap_core::fsutil::sha256_file;
use segcap_core::model::{
    events_file_name, segment_file_name, SegmentInfo, SessionMeta, SessionState, VideoCodec,
};
use segcap_core::redaction::{AppRule, RedactionReason};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::AtomicU32;

mod reliability;

/* ------------------------------------------------------------------ */
/* Fake recorder                                                       */
/* ------------------------------------------------------------------ */

fn meta(id: SessionId, fps: u32) -> SessionMeta {
    SessionMeta {
        session_id: id,
        started_at: now_rfc3339(),
        device_name: "test".into(),
        os_version: "test".into(),
        width: 64,
        height: 64,
        fps,
        video_codec: VideoCodec::H264,
        encoder_name: "Fake H.264".into(),
        hardware_encoder: false,
        audio: false,
        input_events: true,
        segment_target_hns: 4 * HNS_PER_SEC,
    }
}

/// One fake recording: a session in the journal whose segments the test
/// seals by hand.
struct FakeSession {
    journal: Journal,
    id: SessionId,
    dir: PathBuf,
    next: Mutex<SegmentIndex>,
    on_sealed: Mutex<Option<segcap_capture::config::OnSealed>>,
    failed: AtomicBool,
    error: Mutex<Option<String>>,
    reason: Mutex<StopReason>,
    /// The sleep the recorder reports having seen when it is stopped.
    slept: Mutex<Duration>,
    notices: Mutex<Vec<String>>,
    input_logging: Mutex<Vec<bool>>,
    /// Every set of redaction rules the engine handed over while live.
    redaction_rules: Mutex<Vec<RedactionRules>>,
    /// What the recorder reports as being redacted right now.
    redacting: Mutex<Option<RedactionReason>>,
    /// The reason the engine gave when it stopped the recorder.
    asked: Mutex<Option<StopReason>>,
}

impl FakeSession {
    fn paths(&self, index: SegmentIndex) -> (PathBuf, PathBuf) {
        (
            self.dir.join(segment_file_name(index)),
            self.dir.join(events_file_name(index)),
        )
    }

    fn begin(&self, index: SegmentIndex) {
        let (path, events) = self.paths(index);
        self.journal
            .begin_segment(self.id, index, &path, &events)
            .unwrap();
    }

    fn write_and_seal(&self, index: SegmentIndex) -> SealedSegment {
        let (path, events_path) = self.paths(index);
        std::fs::write(&path, vec![index as u8; 1000 + index as usize]).unwrap();
        std::fs::write(&events_path, b"").unwrap();
        self.journal
            .seal_segment(&SegmentInfo {
                session_id: self.id,
                index,
                start_hns: i64::from(index) * 4 * HNS_PER_SEC,
                duration_hns: 4 * HNS_PER_SEC,
                size_bytes: std::fs::metadata(&path).unwrap().len(),
                sha256: sha256_file(&path).unwrap(),
                recovered: false,
            })
            .unwrap();
        SealedSegment {
            index,
            path,
            events_path,
        }
    }

    /// Seal the open segment and begin the next, as the segmenter does.
    fn seal(&self) {
        let sealed = {
            let mut next = self.next.lock().unwrap();
            let sealed = self.write_and_seal(*next);
            *next += 1;
            self.begin(*next);
            sealed
        };
        if let Some(cb) = self.on_sealed.lock().unwrap().as_ref() {
            cb(sealed);
        }
    }

    /// The pipeline dies, as when the encoder or the capture device fails.
    fn fail(&self, error: &str) {
        self.fail_with(StopReason::Error, error);
    }

    /// The pipeline ends itself for `reason`, as the capture crate reports
    /// a suspend or a lost display.
    fn fail_with(&self, reason: StopReason, error: &str) {
        *self.error.lock().unwrap() = Some(error.into());
        *self.reason.lock().unwrap() = reason;
        self.failed.store(true, Ordering::SeqCst);
    }

    /// The pipeline ends itself after the machine slept for `secs`: the
    /// capture loop found the sleep on its clocks once it ran again.
    fn fail_after_sleeping(&self, secs: u64) {
        *self.slept.lock().unwrap() = Duration::from_secs(secs);
        self.fail_with(
            StopReason::Suspend,
            "the system was suspended; ending the recording at the last frame before the suspend",
        );
    }
}

struct FakeRecorder(Arc<FakeSession>);

impl ActiveRecorder for FakeRecorder {
    fn session_id(&self) -> SessionId {
        self.0.id
    }
    fn stats(&self) -> RecorderStats {
        RecorderStats {
            current_segment: *self.0.next.lock().unwrap(),
            encoder_name: Some("Fake H.264".into()),
            hardware_encoder: Some(false),
            process_cpu_percent: Some(3.5),
            notices: self.0.notices.lock().unwrap().clone(),
            redaction: *self.0.redacting.lock().unwrap(),
            ..RecorderStats::default()
        }
    }
    fn is_failed(&self) -> bool {
        self.0.failed.load(Ordering::SeqCst)
    }
    fn set_input_logging(&self, enabled: bool) {
        self.0.input_logging.lock().unwrap().push(enabled);
    }
    fn set_redaction_rules(&self, rules: &RedactionRules) {
        self.0.redaction_rules.lock().unwrap().push(rules.clone());
    }
    fn stop(self: Box<Self>) -> anyhow::Result<StopOutcome> {
        let s = &self.0;
        let last = *s.next.lock().unwrap();
        let sealed = s.write_and_seal(last);
        s.journal
            .set_session_state(s.id, SessionState::Stopped)
            .unwrap();
        if let Some(cb) = s.on_sealed.lock().unwrap().as_ref() {
            cb(sealed);
        }
        Ok(StopOutcome {
            reason: *s.reason.lock().unwrap(),
            error: s.error.lock().unwrap().clone(),
            slept: *s.slept.lock().unwrap(),
        })
    }
    fn stop_because(self: Box<Self>, reason: StopReason) -> anyhow::Result<StopOutcome> {
        *self.0.asked.lock().unwrap() = Some(reason);
        let mut outcome = self.stop()?;
        // As the pipeline does: a recorder that stopped on its own keeps
        // its own reason.
        if outcome.reason == StopReason::Requested {
            outcome.reason = reason;
        }
        Ok(outcome)
    }
}

/// What the engine asked the recorder for.
#[derive(Debug, Clone, PartialEq)]
struct SeenConfig {
    fps: u32,
    bitrate: Option<u32>,
    segment_target: i64,
    audio: bool,
    input_events: bool,
    input_logging_paused: bool,
    titles: bool,
    encoder: segcap_capture::EncoderPreference,
    capture: segcap_capture::CaptureMethod,
    redaction: RedactionRules,
}

#[derive(Default)]
struct FakeState {
    starts: AtomicU32,
    refuse: Mutex<Option<String>>,
    session: Mutex<Option<Arc<FakeSession>>>,
    config: Mutex<Option<SeenConfig>>,
    /// Whether the session started paused, asked the way the capture
    /// pipeline asks: at the moment it goes live.
    paused_when_live: Mutex<Option<bool>>,
    /// The clocks automatic restarts go by, in seconds: (wall, awake).
    /// They only move when a test moves them.
    clocks: Mutex<(u64, u64)>,
    /// The frame rate the fake session reports, when not the one asked for
    /// (a software encoder limit).
    effective_fps: Mutex<Option<u32>>,
    /// Runs at the end of `start`: the pipeline is live, the engine does
    /// not have the recorder yet.
    after_live: Mutex<Option<Hook>>,
}

impl FakeState {
    /// Time passes with the machine awake.
    fn awake_for(&self, secs: u64) {
        let mut c = self.clocks.lock().unwrap();
        *c = (c.0 + secs, c.1 + secs);
    }

    /// The machine sleeps.
    fn asleep_for(&self, secs: u64) {
        self.clocks.lock().unwrap().0 += secs;
    }

    fn starts(&self) -> u32 {
        self.starts.load(Ordering::SeqCst)
    }
}

struct FakeBackend(Arc<FakeState>);

impl RecorderBackend for FakeBackend {
    fn clocks(&self) -> Clocks {
        let (wall, awake) = *self.0.clocks.lock().unwrap();
        Clocks {
            wall: Duration::from_secs(wall),
            awake: Duration::from_secs(awake),
        }
    }

    fn start(&self, cfg: RecorderConfig) -> anyhow::Result<Box<dyn ActiveRecorder>> {
        self.0.starts.fetch_add(1, Ordering::SeqCst);
        if let Some(why) = self.0.refuse.lock().unwrap().clone() {
            anyhow::bail!(why);
        }
        *self.0.config.lock().unwrap() = Some(SeenConfig {
            fps: cfg.fps,
            bitrate: cfg.bitrate,
            segment_target: cfg.segment_target,
            audio: cfg.audio,
            input_events: cfg.input_events,
            input_logging_paused: cfg.input_logging_paused,
            titles: cfg.capture_window_titles,
            encoder: cfg.encoder_pref,
            capture: cfg.capture_method,
            redaction: cfg.redaction.clone(),
        });
        *self.0.paused_when_live.lock().unwrap() = Some(cfg.starts_paused());
        let id = SessionId::new();
        let dir = cfg.data_dir.join("sessions").join(id.to_string());
        std::fs::create_dir_all(&dir)?;
        let fps = self.0.effective_fps.lock().unwrap().unwrap_or(cfg.fps);
        cfg.journal.create_session(&meta(id, fps), &dir)?;
        let session = Arc::new(FakeSession {
            journal: cfg.journal,
            id,
            dir,
            next: Mutex::new(0),
            on_sealed: Mutex::new(cfg.on_sealed),
            failed: AtomicBool::new(false),
            error: Mutex::new(None),
            reason: Mutex::new(StopReason::Requested),
            slept: Mutex::new(Duration::ZERO),
            notices: Mutex::new(Vec::new()),
            input_logging: Mutex::new(Vec::new()),
            redaction_rules: Mutex::new(Vec::new()),
            redacting: Mutex::new(None),
            asked: Mutex::new(None),
        });
        session.begin(0);
        *self.0.session.lock().unwrap() = Some(session.clone());
        if let Some(hook) = self.0.after_live.lock().unwrap().as_ref() {
            hook();
        }
        Ok(Box::new(FakeRecorder(session)))
    }
}

/* ------------------------------------------------------------------ */
/* Harness                                                             */
/* ------------------------------------------------------------------ */

/// The machine as the test wants it. Unknown free space by default, like
/// a volume that does not say: nothing is ever held back for that.
#[derive(Default)]
struct FakeHost {
    free: Mutex<Option<u64>>,
    /// Every "start with Windows" the engine asked for, in order.
    autostart: Mutex<Vec<bool>>,
    /// The next such request fails.
    autostart_fails: AtomicBool,
    metered: AtomicBool,
    on_battery: AtomicBool,
}

impl FakeHost {
    fn set_free_gb(&self, gb: u64) {
        *self.free.lock().unwrap() = Some(gb << 30);
    }
}

impl crate::host::Host for FakeHost {
    fn free_space(&self, _dir: &Path) -> Option<u64> {
        *self.free.lock().unwrap()
    }

    fn metered(&self) -> bool {
        self.metered.load(Ordering::SeqCst)
    }

    fn on_battery(&self) -> bool {
        self.on_battery.load(Ordering::SeqCst)
    }

    fn set_autostart(&self, wanted: bool) -> Result<(), String> {
        if self.autostart_fails.load(Ordering::SeqCst) {
            return Err("Starting segcap with Windows could not be switched.".into());
        }
        self.autostart.lock().unwrap().push(wanted);
        Ok(())
    }
}

struct Harness {
    dir: tempfile::TempDir,
    fake: Arc<FakeState>,
    host: Arc<FakeHost>,
    events: Arc<Mutex<Vec<EngineEvent>>>,
    /// The app's exit gate, shared with every engine of this harness.
    gate: Arc<ExitGate>,
}

impl Harness {
    fn new() -> Self {
        let h = Self {
            dir: tempfile::tempdir().unwrap(),
            fake: Arc::new(FakeState::default()),
            host: Arc::new(FakeHost::default()),
            events: Arc::new(Mutex::new(Vec::new())),
            gate: Arc::new(ExitGate::default()),
        };
        h.write_settings(|_| {});
        h
    }

    fn config_dir(&self) -> PathBuf {
        self.dir.path().join("config")
    }

    fn data_dir(&self) -> PathBuf {
        self.dir.path().join("data")
    }

    /// Settings on disk before the engine starts, pointing at the temp dirs.
    fn write_settings(&self, change: impl FnOnce(&mut Settings)) {
        let mut s = Settings {
            data_dir: self.data_dir().to_string_lossy().into_owned(),
            ..Settings::default()
        };
        change(&mut s);
        store::save_settings(&self.config_dir(), &s).unwrap();
    }

    fn engine(&self) -> RealEngine {
        self.engine_with(Box::new(FakeBackend(self.fake.clone())))
    }

    fn engine_with(&self, recorder: Box<dyn RecorderBackend>) -> RealEngine {
        let events = self.events.clone();
        RealEngine::with_parts(
            Arc::new(move |e| events.lock().unwrap().push(e)),
            EngineParts {
                config_dir: self.config_dir(),
                tokens: Box::new(FileTokenStore::new(&self.config_dir())),
                recorder,
                restart: RestartPolicy::default(),
                gate: self.gate.clone(),
                host: self.host.clone(),
            },
        )
    }

    fn session(&self) -> Arc<FakeSession> {
        self.fake.session.lock().unwrap().clone().unwrap()
    }

    fn errors(&self) -> Vec<EngineError> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                EngineEvent::Error(e) => Some(e.clone()),
                _ => None,
            })
            .collect()
    }

    fn settings_file(&self) -> String {
        std::fs::read_to_string(self.config_dir().join(SETTINGS_FILE)).unwrap()
    }
}

fn wait_for(what: &str, mut ok: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !ok() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(20));
    }
}

/// A tiny HTTP server that enrolls devices presenting `good-key-123` and
/// answers 404 to everything else (which is all the uploader gets from it).
fn fake_server(token: &'static str) -> String {
    fake_server_with(token, Arc::new(|| {}))
}

/// The same, running `before_enrolling` before each enrollment is answered:
/// a server that takes its time.
fn fake_server_with(token: &'static str, before_enrolling: Arc<dyn Fn() + Send + Sync>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let before_enrolling = before_enrolling.clone();
            thread::spawn(move || {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut req = Vec::new();
                let mut buf = [0u8; 4096];
                while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut buf) {
                        Ok(n) if n > 0 => req.extend_from_slice(&buf[..n]),
                        _ => break,
                    }
                }
                let head = String::from_utf8_lossy(&req).to_ascii_lowercase();
                let (status, body) = if !head.starts_with("post /v1/devices ") {
                    (
                        "404 Not Found",
                        r#"{"error":"not_found","message":"no such route"}"#.to_string(),
                    )
                } else if head.contains("authorization: bearer good-key-123\r\n") {
                    before_enrolling();
                    (
                        "201 Created",
                        format!(r#"{{"device_id":"dev-1","token":"{token}"}}"#),
                    )
                } else {
                    (
                        "401 Unauthorized",
                        r#"{"error":"unauthorized","message":"bad enrollment key"}"#.to_string(),
                    )
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
            });
        }
    });
    format!("http://{addr}")
}

/* ------------------------------------------------------------------ */
/* Tests                                                               */
/* ------------------------------------------------------------------ */

#[test]
fn starts_idle_and_honest_without_a_server() {
    let h = Harness::new();
    let e = h.engine();
    let st = e.status();
    assert_eq!(st.state, RecorderState::Idle);
    assert!(!st.simulated && !st.enrolled);
    assert_eq!(st.backlog_segments, 0);
    assert!(st.recovery.is_none() && st.last_error.is_none() && st.upload_error.is_none());
    assert!(e.recent_sessions().is_empty());
    // The data directory is locked for the life of the engine.
    assert!(matches!(
        InstanceLock::acquire(&h.data_dir()),
        Err(InstanceLockError::Busy { .. })
    ));
    drop(e);
    wait_for("the lock to be released", || {
        InstanceLock::acquire(&h.data_dir()).is_ok()
    });
}

/// A sealed segment whose file is gone at startup is left to the
/// uploader, which waits for it. The banner must not count it as kept:
/// it may still end up lost.
#[test]
fn recovery_does_not_count_a_missing_file_as_kept() {
    let h = Harness::new();
    let id = SessionId::new();
    {
        let data = h.data_dir();
        let journal = Journal::open(&data.join(JOURNAL_FILE_NAME)).unwrap();
        let dir = data.join("sessions").join(id.to_string());
        std::fs::create_dir_all(&dir).unwrap();
        journal.create_session(&meta(id, 30), &dir).unwrap();
        let crashed = FakeSession {
            journal,
            id,
            dir: dir.clone(),
            next: Mutex::new(0),
            on_sealed: Mutex::new(None),
            failed: AtomicBool::new(false),
            error: Mutex::new(None),
            reason: Mutex::new(StopReason::Requested),
            slept: Mutex::new(Duration::ZERO),
            notices: Mutex::new(Vec::new()),
            input_logging: Mutex::new(Vec::new()),
            redaction_rules: Mutex::new(Vec::new()),
            redacting: Mutex::new(None),
            asked: Mutex::new(None),
        };
        for i in 0..3 {
            crashed.begin(i);
            crashed.write_and_seal(i);
        }
        // Segment 1 lost its video before the app came back.
        std::fs::remove_file(dir.join(segment_file_name(1))).unwrap();
    }

    let e = h.engine();
    let report = e.status().recovery.expect("recovery report in status");
    assert_eq!(
        (
            report.kept_segments,
            report.missing_segments,
            report.unreachable_segments,
            report.repaired_segments,
            report.lost_segments
        ),
        (2, 1, 0, 0, 0)
    );
}

/// Recordings on storage that is away when the app starts (the session
/// folder is a link to a volume that is not mounted) are not missing:
/// nothing gives them up, and the banner must not say it would.
#[cfg(unix)]
#[test]
fn recovery_tells_storage_that_is_away_from_a_missing_file() {
    let h = Harness::new();
    let elsewhere = tempfile::tempdir().unwrap();
    let id = SessionId::new();
    {
        let data = h.data_dir();
        let journal = Journal::open(&data.join(JOURNAL_FILE_NAME)).unwrap();
        let storage = elsewhere.path().join(id.to_string());
        std::fs::create_dir_all(&storage).unwrap();
        std::fs::create_dir_all(data.join("sessions")).unwrap();
        let dir = data.join("sessions").join(id.to_string());
        std::os::unix::fs::symlink(&storage, &dir).unwrap();
        journal.create_session(&meta(id, 30), &dir).unwrap();
        let crashed = FakeSession {
            journal,
            id,
            dir,
            next: Mutex::new(0),
            on_sealed: Mutex::new(None),
            failed: AtomicBool::new(false),
            error: Mutex::new(None),
            reason: Mutex::new(StopReason::Requested),
            slept: Mutex::new(Duration::ZERO),
            notices: Mutex::new(Vec::new()),
            input_logging: Mutex::new(Vec::new()),
            redaction_rules: Mutex::new(Vec::new()),
            redacting: Mutex::new(None),
            asked: Mutex::new(None),
        };
        for i in 0..2 {
            crashed.begin(i);
            crashed.write_and_seal(i);
        }
        // The volume goes away.
        std::fs::remove_dir_all(&storage).unwrap();
    }

    let e = h.engine();
    let report = e.status().recovery.expect("recovery report in status");
    assert_eq!(
        (
            report.kept_segments,
            report.missing_segments,
            report.unreachable_segments,
            report.lost_segments
        ),
        (0, 0, 2, 0)
    );
}

#[test]
fn the_status_says_what_the_uploader_knows_about_missing_files() {
    use segcap_uploader::client::{EventsLostSegment, KeptLostFile};
    let session_id = SessionId::new();
    let lost = |index, file_returned| EventsLostSegment {
        session_id,
        index,
        sealed_count: 3,
        sealed_size: 120,
        file_returned,
    };
    let up = UploaderStats {
        waiting_for_files_segments: 4,
        events_lost_segments: vec![lost(1, false), lost(2, true), lost(5, false)],
        lost_files_kept: vec![KeptLostFile {
            session_id,
            index: 7,
        }],
        ..UploaderStats::default()
    };
    let mut st = Status::idle(&Settings::default());
    assert_eq!(
        (
            st.waiting_for_files_segments,
            st.events_lost_segments,
            st.events_files_returned,
            st.lost_files_kept
        ),
        (0, 0, 0, 0)
    );
    apply_file_stats(&mut st, &up);
    assert_eq!(
        (
            st.waiting_for_files_segments,
            st.events_lost_segments,
            st.events_files_returned,
            st.lost_files_kept
        ),
        (4, 3, 1, 1)
    );
    // And takes it back when the uploader does.
    apply_file_stats(&mut st, &UploaderStats::default());
    assert_eq!(
        (
            st.waiting_for_files_segments,
            st.events_lost_segments,
            st.events_files_returned,
            st.lost_files_kept
        ),
        (0, 0, 0, 0)
    );
}

#[test]
fn recovery_is_surfaced_at_startup() {
    let h = Harness::new();
    // A session that was recording when the process died: segment 0 sealed,
    // segment 1 begun but never written.
    let id = SessionId::new();
    {
        let data = h.data_dir();
        let journal = Journal::open(&data.join(JOURNAL_FILE_NAME)).unwrap();
        let dir = data.join("sessions").join(id.to_string());
        std::fs::create_dir_all(&dir).unwrap();
        journal.create_session(&meta(id, 30), &dir).unwrap();
        let crashed = FakeSession {
            journal,
            id,
            dir,
            next: Mutex::new(0),
            on_sealed: Mutex::new(None),
            failed: AtomicBool::new(false),
            error: Mutex::new(None),
            reason: Mutex::new(StopReason::Requested),
            slept: Mutex::new(Duration::ZERO),
            notices: Mutex::new(Vec::new()),
            input_logging: Mutex::new(Vec::new()),
            redaction_rules: Mutex::new(Vec::new()),
            redacting: Mutex::new(None),
            asked: Mutex::new(None),
        };
        crashed.begin(0);
        crashed.write_and_seal(0);
        crashed.begin(1);
    }

    let e = h.engine();
    let report = e.status().recovery.expect("recovery report in status");
    assert_eq!(report.session_id, id.to_string());
    assert_eq!(
        (
            report.kept_segments,
            report.repaired_segments,
            report.lost_segments
        ),
        (1, 0, 1)
    );
    assert!(h
        .events
        .lock()
        .unwrap()
        .iter()
        .any(|e| matches!(e, EngineEvent::RecoveryReport(r) if r.session_id == id.to_string())));

    let sessions = e.recent_sessions();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].state, SessionState::Interrupted);
    assert_eq!((sessions[0].segments, sessions[0].lost_segments), (2, 1));
    // Not connected: the surviving segment is counted as kept on this PC.
    let st = e.status();
    assert_eq!(st.backlog_segments, 1);
    assert!(st.backlog_bytes > 0);

    e.dismiss_recovery();
    assert!(e.status().recovery.is_none());
    drop(e);

    // Recovery already ran: the next start has nothing to report.
    wait_for("the lock to be released", || {
        InstanceLock::acquire(&h.data_dir()).is_ok()
    });
    let e = h.engine();
    assert!(e.status().recovery.is_none());
    assert_eq!(e.recent_sessions()[0].state, SessionState::Interrupted);
}

#[test]
fn records_seals_and_stops() {
    let h = Harness::new();
    h.write_settings(|s| {
        s.fps = 60;
        s.bitrate_kbps = Some(6000);
        s.audio = false;
        s.record_window_titles = false;
        s.encoder = EncoderPreference::Software;
        s.capture_method = CaptureMethod::DesktopDuplication;
    });
    let e = h.engine();

    assert!(matches!(e.stop_recording(), Err(EngineFailure::Busy(_))));
    e.start_recording().unwrap();
    assert_eq!(
        h.fake.config.lock().unwrap().clone().unwrap(),
        SeenConfig {
            fps: 60,
            bitrate: Some(6_000_000),
            segment_target: 4 * HNS_PER_SEC,
            audio: false,
            input_events: true,
            input_logging_paused: false,
            titles: false,
            encoder: segcap_capture::EncoderPreference::Software,
            capture: segcap_capture::CaptureMethod::DxgiDuplication,
            redaction: RedactionRules::default(),
        }
    );

    let st = e.status();
    assert_eq!(st.state, RecorderState::Recording);
    assert_eq!(st.session_id, Some(h.session().id.to_string()));
    assert_eq!((st.fps, st.current_segment), (60, Some(0)));
    assert_eq!(st.encoder_name, "Fake H.264");
    assert_eq!(st.recent_segments.len(), 1);
    assert_eq!(st.recent_segments[0].state, SegmentState::Recording);

    // Starting twice is refused and does not reach the recorder.
    assert!(matches!(e.start_recording(), Err(EngineFailure::Busy(_))));
    assert_eq!(h.fake.starts.load(Ordering::SeqCst), 1);

    h.session().seal();
    h.session().seal();
    let st = e.status();
    assert_eq!(st.current_segment, Some(2));
    let states: Vec<_> = st.recent_segments.iter().map(|t| t.state).collect();
    assert_eq!(
        states,
        [
            SegmentState::Sealed,
            SegmentState::Sealed,
            SegmentState::Recording
        ]
    );
    assert!(st.recent_segments[0].size_bytes > 0);
    let sealed: Vec<_> = h
        .events
        .lock()
        .unwrap()
        .iter()
        .filter_map(|e| match e {
            EngineEvent::SegmentSealed(s) => Some(s.index),
            _ => None,
        })
        .collect();
    assert_eq!(sealed, [0, 1]);
    e.tick_now();
    assert!(e.status().cpu_percent > 3.0);

    e.stop_recording().unwrap();
    let st = e.status();
    assert_eq!(st.state, RecorderState::Idle);
    assert!(st.session_id.is_none() && st.current_segment.is_none());
    // The strip keeps the finished session, all sealed, none uploading.
    assert!(st
        .recent_segments
        .iter()
        .all(|t| t.state == SegmentState::Sealed));
    assert_eq!(st.recent_segments.len(), 3);
    // No server: nothing claims to upload, the segments are counted here.
    assert!(!st.enrolled);
    assert_eq!(st.backlog_segments, 3);
    assert_eq!(st.upload_rate_bps, 0);

    assert!(matches!(e.stop_recording(), Err(EngineFailure::Busy(_))));
    let sessions = e.recent_sessions();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].state, SessionState::Stopped);
    assert_eq!(sessions[0].segments, 3);
    assert_eq!(sessions[0].duration_hns, 12 * HNS_PER_SEC);

    // A second session works after the first.
    e.start_recording().unwrap();
    assert_eq!(e.status().recent_segments.len(), 1);
    e.stop_recording().unwrap();
    assert_eq!(e.recent_sessions().len(), 2);
}

#[test]
fn recorder_failure_returns_to_idle() {
    let h = Harness::new();
    let e = h.engine();
    e.start_recording().unwrap();
    h.session().seal();
    h.session().fail("encoder: device removed");

    // The monitor thread notices, seals what exists and goes idle.
    wait_for("the engine to go idle", || {
        e.status().state == RecorderState::Idle
    });
    let st = e.status();
    let shown = st.last_error.expect("the failure in status");
    assert!(shown.contains("encoder: device removed"), "{shown}");
    // The event is emitted after the state lock is released.
    wait_for("the error event", || !h.errors().is_empty());
    let errors = h.errors();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].code, "recorder_failed");
    // Everything recorded before the failure was sealed and kept.
    assert_eq!(st.recent_segments.len(), 2);
    assert_eq!(e.recent_sessions()[0].state, SessionState::Stopped);

    // Idle again: stop is refused, a new recording starts and clears the error.
    assert!(matches!(e.stop_recording(), Err(EngineFailure::Busy(_))));
    e.start_recording().unwrap();
    assert!(e.status().last_error.is_none());
    e.stop_recording().unwrap();
}

#[test]
fn a_refused_start_leaves_the_engine_idle() {
    let h = Harness::new();
    *h.fake.refuse.lock().unwrap() = Some("no capture device".into());
    let e = h.engine();
    match e.start_recording() {
        Err(EngineFailure::Internal(m)) => assert!(m.contains("no capture device"), "{m}"),
        other => panic!("expected an internal error, got {other:?}"),
    }
    let st = e.status();
    assert_eq!(st.state, RecorderState::Idle);
    assert!(st.last_error.unwrap().contains("no capture device"));
    assert!(e.recent_sessions().is_empty());

    *h.fake.refuse.lock().unwrap() = None;
    e.start_recording().unwrap();
    e.stop_recording().unwrap();
}

#[cfg(not(windows))]
#[test]
fn the_capture_backend_reports_the_platform() {
    let h = Harness::new();
    let e = h.engine_with(Box::new(CaptureBackend));
    match e.start_recording() {
        Err(EngineFailure::Internal(m)) => assert!(m.contains("unsupported platform"), "{m}"),
        other => panic!("expected an internal error, got {other:?}"),
    }
    assert_eq!(e.status().state, RecorderState::Idle);
}

#[test]
fn settings_round_trip_through_the_file() {
    let h = Harness::new();
    let e = h.engine();
    let mut s = e.settings();
    assert_eq!(s.segment_seconds, 4);
    s.fps = 24;
    s.segment_seconds = 6;
    s.bitrate_kbps = Some(4000);
    s.pause_hotkey = "Ctrl+Alt+P".into();
    // Only enrolling changes the server.
    s.server_url = "https://elsewhere.example".into();
    let saved = e.save_settings(s, false).unwrap();
    assert_eq!(saved.server_url, "");
    assert_eq!((saved.fps, saved.segment_seconds), (24, 6));

    let mut bad = e.settings();
    bad.fps = 31;
    assert!(matches!(
        e.save_settings(bad, false),
        Err(EngineFailure::Invalid(_))
    ));
    assert_eq!(e.settings().fps, 24);
    drop(e);

    wait_for("the lock to be released", || {
        InstanceLock::acquire(&h.data_dir()).is_ok()
    });
    let e = h.engine();
    let s = e.settings();
    assert_eq!(
        (s.fps, s.segment_seconds, s.bitrate_kbps, s.pause_hotkey),
        (24, 6, Some(4000), "Ctrl+Alt+P".to_string())
    );
    assert_eq!(e.status().fps, 24);
}

/// "Record without a server" is a choice made once. It is kept in the
/// settings file, so the next launch, an update and a reinstall over the
/// old version (all of which start a new process on the same config
/// folder) do not open on the enrollment page again.
#[test]
fn the_choice_to_record_without_a_server_survives_a_relaunch() {
    let h = Harness::new();
    let e = h.engine();
    assert!(!e.status().local_only, "a fresh install has not chosen yet");
    e.choose_local_only().unwrap();
    assert!(e.status().local_only);
    assert!(h.settings_file().contains(r#""local_only": true"#));
    // Saving the Settings page, even from a copy read before the choice,
    // does not take it back.
    let mut s = e.settings();
    s.local_only = false;
    s.fps = 60;
    assert!(e.save_settings(s, false).unwrap().local_only);
    drop(e);

    wait_for("the lock to be released", || {
        InstanceLock::acquire(&h.data_dir()).is_ok()
    });
    let e = h.engine();
    let st = e.status();
    assert!(!st.enrolled);
    assert!(
        st.local_only,
        "the choice is asked for again after a relaunch"
    );
    assert_eq!(e.settings().fps, 60);
}

/// Only the choice counts: a device that recorded from the tray without
/// it is still not enrolled and idle at the next launch, and its window
/// opens on the enrollment page as before.
#[test]
fn recording_from_the_tray_is_not_the_choice() {
    let h = Harness::new();
    let e = h.engine();
    e.start_recording().unwrap();
    e.stop_recording().unwrap();
    drop(e);
    wait_for("the lock to be released", || {
        InstanceLock::acquire(&h.data_dir()).is_ok()
    });
    assert!(!h.engine().status().local_only);
}

#[test]
fn input_logging_toggles_the_live_recorder_and_persists() {
    let h = Harness::new();
    h.write_settings(|s| s.input_logging = false);
    let e = h.engine();
    assert!(!e.status().input_logging);

    e.start_recording().unwrap();
    // Paused at start, with the hooks in place so it can be resumed.
    let cfg = h.fake.config.lock().unwrap().clone().unwrap();
    assert!(cfg.input_events && cfg.input_logging_paused);

    e.set_input_logging(true).unwrap();
    assert!(e.status().input_logging);
    assert!(h.settings_file().contains(r#""input_logging": true"#));
    e.set_input_logging(false).unwrap();
    assert!(h.settings_file().contains(r#""input_logging": false"#));
    // Saving settings with a different choice reaches the recorder too.
    let mut s = e.settings();
    s.input_logging = true;
    e.save_settings(s, false).unwrap();
    // The first entry is the choice as it stood when the session went
    // live (the recorder is always told); the rest are the three changes.
    assert_eq!(
        *h.session().input_logging.lock().unwrap(),
        [false, true, false, true]
    );
    e.stop_recording().unwrap();

    // With nothing recording the choice is still stored.
    e.set_input_logging(false).unwrap();
    assert!(!e.settings().input_logging);
}

#[test]
fn redaction_rules_reach_the_recorder_at_start_and_while_recording() {
    let h = Harness::new();
    let e = h.engine();
    // Out of the box: the built-in list, and no allow list.
    assert_eq!(e.settings().redaction, RedactionRules::default());
    assert!(!e.settings().redaction.blocklist.is_empty());

    e.start_recording().unwrap();
    let cfg = h.fake.config.lock().unwrap().clone().unwrap();
    assert_eq!(cfg.redaction, RedactionRules::default());
    let told = || h.session().redaction_rules.lock().unwrap().clone();
    // Told once more when the session went live, like input logging.
    assert_eq!(told(), [RedactionRules::default()]);

    // A change while recording reaches the recorder with the save.
    let mut s = e.settings();
    s.redaction.blocklist.push(AppRule::app("  Notepad.exe "));
    s.redaction.blocklist.push(AppRule::app("notepad.exe"));
    // A path, as pasted from a file manager, is the same program again.
    s.redaction
        .blocklist
        .push(AppRule::app("C:\\Program Files\\Notepad\\NOTEPAD.exe"));
    s.redaction.allow_only = true;
    s.redaction.allowlist = vec![AppRule::window("code.exe", "segcap")];
    let saved = e.save_settings(s, false).unwrap();
    // Stored tidy: trimmed, a path reduced to its file name, and the
    // repeats dropped.
    assert_eq!(
        saved.redaction.blocklist.len(),
        RedactionRules::default().blocklist.len() + 1
    );
    assert_eq!(
        saved.redaction.blocklist.last(),
        Some(&AppRule::app("Notepad.exe"))
    );
    assert_eq!(told().len(), 2);
    assert_eq!(told()[1], saved.redaction);
    assert!(h.settings_file().contains(r#""allow_only": true"#));

    // A save that leaves the rules alone does not bother the recorder.
    let mut s = e.settings();
    s.fps = 24;
    e.save_settings(s, false).unwrap();
    assert_eq!(told().len(), 2);

    // Rules that cannot be used are refused whole; the old ones stay.
    let mut bad = e.settings();
    bad.redaction.blocklist.push(AppRule::app("*"));
    assert!(matches!(
        e.save_settings(bad, false),
        Err(EngineFailure::Invalid(_))
    ));
    assert_eq!(e.settings().redaction, saved.redaction);
    assert_eq!(told().len(), 2);

    // What the recorder is leaving out right now shows in the status.
    assert_eq!(e.status().redaction, None);
    *h.session().redacting.lock().unwrap() = Some(RedactionReason::BlockedApp);
    wait_for("the redaction to show", || {
        e.status().redaction == Some(RedactionReason::BlockedApp)
    });
    e.stop_recording().unwrap();
    assert_eq!(e.status().redaction, None);
    drop(e);

    // The next session starts with the saved rules.
    wait_for("the lock to be released", || {
        InstanceLock::acquire(&h.data_dir()).is_ok()
    });
    let e = h.engine();
    assert_eq!(e.settings().redaction, saved.redaction);
    e.start_recording().unwrap();
    let cfg = h.fake.config.lock().unwrap().clone().unwrap();
    assert_eq!(cfg.redaction, saved.redaction);
    e.stop_recording().unwrap();
}

#[test]
fn enrollment_stores_the_token_outside_settings() {
    const TOKEN: &str = "sct_SECRET_TOKEN_VALUE_0123456789";
    let h = Harness::new();
    let server = fake_server(TOKEN);
    let e = h.engine();

    // Address rules: https, or http for this machine only.
    for bad in [
        "capture.example.com",
        "http://capture.example.com",
        "ftp://capture.example.com",
        "https://user:pw@capture.example.com",
        "https://capture.example.com/api",
    ] {
        assert!(
            matches!(
                e.enroll(bad, "good-key-123", false),
                Err(EngineFailure::Invalid(_))
            ),
            "{bad} should be refused"
        );
    }
    assert!(matches!(
        e.enroll(&server, "  ", false),
        Err(EngineFailure::Invalid(_))
    ));
    // A wrong key is the user's to fix; nothing is stored.
    match e.enroll(&server, "wrong-key-123", false) {
        Err(EngineFailure::Invalid(m)) => assert!(m.contains("enrollment key"), "{m}"),
        other => panic!("expected the key to be refused, got {other:?}"),
    }
    assert!(!e.status().enrolled);
    assert_eq!(e.settings().server_url, "");
    // Nobody listening is a network error.
    let dead = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}", l.local_addr().unwrap())
    };
    assert!(matches!(
        e.enroll(&dead, "good-key-123", false),
        Err(EngineFailure::Network(_))
    ));

    let enrolled = e
        .enroll(&format!(" {server}/ "), "good-key-123", false)
        .unwrap();
    assert_eq!(enrolled.device_id, "dev-1");
    assert_eq!(enrolled.server_url, server);
    let st = e.status();
    assert!(st.enrolled);
    assert_eq!(st.device_name, enrolled.device_name);
    assert_eq!(e.settings().server_url, server);

    // The token is in the token store and in no other file.
    let config = h.config_dir();
    let mut holders = Vec::new();
    for entry in std::fs::read_dir(&config).unwrap() {
        let path = entry.unwrap().path();
        if std::fs::read_to_string(&path).unwrap().contains(TOKEN) {
            holders.push(path.file_name().unwrap().to_string_lossy().into_owned());
        }
    }
    assert_eq!(holders, [FileTokenStore::FILE]);
    assert!(!h.settings_file().contains(TOKEN));
    assert!(h.settings_file().contains(&server));
    assert!(!format!("{:?} {:?}", e.settings(), enrolled).contains(TOKEN));

    // Recording while enrolled: sealed segments are the uploader's backlog.
    e.start_recording().unwrap();
    h.session().seal();
    e.stop_recording().unwrap();
    wait_for("the uploader to see the backlog", || {
        e.status().backlog_segments == 2
    });
    // This server only enrolls, so uploads fail and the status says why.
    wait_for("the upload error to show", || {
        e.status().upload_error.is_some()
    });
    assert!(!e.status().upload_error.unwrap().contains(TOKEN));
    e.shutdown();
    drop(e);

    // The next start is enrolled again, with uploads running.
    wait_for("the lock to be released", || {
        InstanceLock::acquire(&h.data_dir()).is_ok()
    });
    let e = h.engine();
    let st = e.status();
    assert!(st.enrolled && st.last_error.is_none());
    wait_for("the uploader to resume the backlog", || {
        e.status().backlog_segments == 2
    });
    e.shutdown();
}

#[test]
fn a_missing_token_means_not_enrolled() {
    let h = Harness::new();
    h.write_settings(|s| s.server_url = "https://capture.example.com".into());
    store::save_enrollment(
        &h.config_dir(),
        &Enrollment {
            device_id: "dev-1".into(),
            device_name: "EDIT-BAY-04".into(),
            server_url: "https://capture.example.com".into(),
        },
    )
    .unwrap();
    let e = h.engine();
    let st = e.status();
    assert!(!st.enrolled);
    assert!(st.last_error.unwrap().contains("Enroll again"));
    // Recording still works; it stays on this PC.
    e.start_recording().unwrap();
    e.stop_recording().unwrap();
    assert_eq!(e.status().backlog_segments, 1);
}

#[test]
fn a_busy_data_folder_fails_softly() {
    let h = Harness::new();
    let _held = InstanceLock::acquire(&h.data_dir()).unwrap();
    let e = h.engine();
    let st = e.status();
    assert_eq!(st.state, RecorderState::Idle);
    assert!(st.last_error.unwrap().contains("Another segcap process"));
    match e.start_recording() {
        Err(EngineFailure::Internal(m)) => assert!(m.contains("Another segcap process"), "{m}"),
        other => panic!("expected an internal error, got {other:?}"),
    }
    assert_eq!(h.fake.starts.load(Ordering::SeqCst), 0);
    assert!(e.recent_sessions().is_empty());
    // Settings do not need the data folder.
    let mut s = e.settings();
    s.fps = 60;
    assert_eq!(e.save_settings(s, false).unwrap().fps, 60);
}

/* ------------------------------------------------------------------ */
/* Transitions under load: blocked and panicking recorders             */
/* ------------------------------------------------------------------ */

type Hook = Box<dyn Fn() + Send + Sync>;

/// Test hooks around the fake recorder: each runs just before the call it
/// is named after, and may block or panic.
struct Hooks {
    start: Hook,
    stats: Hook,
    stop: Hook,
}

impl Default for Hooks {
    fn default() -> Self {
        Self {
            start: Box::new(|| {}),
            stats: Box::new(|| {}),
            stop: Box::new(|| {}),
        }
    }
}

struct HookedBackend {
    fake: FakeBackend,
    hooks: Arc<Hooks>,
}

struct HookedRecorder {
    inner: Box<dyn ActiveRecorder>,
    hooks: Arc<Hooks>,
}

impl RecorderBackend for HookedBackend {
    fn clocks(&self) -> Clocks {
        self.fake.clocks()
    }

    fn start(&self, cfg: RecorderConfig) -> anyhow::Result<Box<dyn ActiveRecorder>> {
        (self.hooks.start)();
        Ok(Box::new(HookedRecorder {
            inner: self.fake.start(cfg)?,
            hooks: self.hooks.clone(),
        }))
    }
}

impl ActiveRecorder for HookedRecorder {
    fn session_id(&self) -> SessionId {
        self.inner.session_id()
    }
    fn stats(&self) -> RecorderStats {
        (self.hooks.stats)();
        self.inner.stats()
    }
    fn is_failed(&self) -> bool {
        self.inner.is_failed()
    }
    fn set_input_logging(&self, enabled: bool) {
        self.inner.set_input_logging(enabled)
    }
    fn stop(self: Box<Self>) -> anyhow::Result<StopOutcome> {
        (self.hooks.stop)();
        self.inner.stop()
    }
    fn stop_because(self: Box<Self>, reason: StopReason) -> anyhow::Result<StopOutcome> {
        (self.hooks.stop)();
        self.inner.stop_because(reason)
    }
}

/// A hook that blocks each call until the test lets one through.
struct Gate {
    entered: Arc<AtomicU32>,
    release: mpsc::Sender<()>,
}

impl Gate {
    fn new() -> (Self, Hook) {
        let entered = Arc::new(AtomicU32::new(0));
        let (release, wait) = mpsc::channel::<()>();
        let wait = Mutex::new(wait);
        let seen = entered.clone();
        let hook: Hook = Box::new(move || {
            seen.fetch_add(1, Ordering::SeqCst);
            let _ = lock(&wait).recv_timeout(Duration::from_secs(30));
        });
        (Self { entered, release }, hook)
    }

    fn wait_entered(&self) {
        wait_for("the recorder call to begin", || {
            self.entered.load(Ordering::SeqCst) > 0
        });
    }

    fn open(&self) {
        self.release.send(()).unwrap();
    }
}

/// A hook that panics while `armed` is set.
fn panics_while(armed: &Arc<AtomicBool>) -> Hook {
    let armed = armed.clone();
    Box::new(move || {
        if armed.load(Ordering::SeqCst) {
            panic!("boom");
        }
    })
}

impl Harness {
    fn hooked_engine(&self, hooks: Hooks) -> Arc<RealEngine> {
        Arc::new(self.engine_with(Box::new(HookedBackend {
            fake: FakeBackend(self.fake.clone()),
            hooks: Arc::new(hooks),
        })))
    }

    fn state_changes(&self) -> usize {
        self.events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| matches!(e, EngineEvent::StateChanged))
            .count()
    }
}

#[test]
fn a_pause_during_start_reaches_the_recorder() {
    let h = Harness::new();
    let (gate, start) = Gate::new();
    let e = h.hooked_engine(Hooks {
        start,
        ..Hooks::default()
    });
    assert!(e.settings().input_logging);

    let starter = {
        let e = e.clone();
        thread::spawn(move || e.start_recording())
    };
    gate.wait_entered();
    let st = e.status();
    assert_eq!(st.state, RecorderState::Starting);
    assert!(st.recent_segments.is_empty());

    // The user pauses while the pipeline is still coming up.
    e.set_input_logging(false).unwrap();
    assert!(!e.status().input_logging);
    assert!(h.settings_file().contains(r#""input_logging": false"#));

    gate.open();
    starter.join().unwrap().unwrap();
    assert_eq!(e.status().state, RecorderState::Recording);
    // The recorder was configured before the pause, and told about it once
    // it existed: what the UI says is what the recorder does.
    let cfg = h.fake.config.lock().unwrap().clone().unwrap();
    assert!(!cfg.input_logging_paused);
    assert_eq!(*h.session().input_logging.lock().unwrap(), [false]);
    assert!(!e.status().input_logging);

    // Later toggles still arrive, in order.
    e.set_input_logging(true).unwrap();
    assert_eq!(*h.session().input_logging.lock().unwrap(), [false, true]);
    e.stop_recording().unwrap();
}

#[test]
fn a_settings_save_during_start_reaches_the_recorder() {
    let h = Harness::new();
    let (gate, start) = Gate::new();
    let e = h.hooked_engine(Hooks {
        start,
        ..Hooks::default()
    });
    // A finished session first: its strip is not shown for the next one.
    gate.open();
    e.start_recording().unwrap();
    e.stop_recording().unwrap();
    assert!(!e.status().recent_segments.is_empty());

    let starter = {
        let e = e.clone();
        thread::spawn(move || e.start_recording())
    };
    wait_for("the second start to begin", || {
        gate.entered.load(Ordering::SeqCst) == 2
    });
    assert!(e.status().recent_segments.is_empty());
    let mut s = e.settings();
    s.input_logging = false;
    e.save_settings(s, false).unwrap();
    gate.open();
    starter.join().unwrap().unwrap();
    assert_eq!(
        h.session().input_logging.lock().unwrap().last(),
        Some(&false)
    );
    e.stop_recording().unwrap();
}

#[test]
fn a_panicking_start_returns_to_idle() {
    let h = Harness::new();
    let armed = Arc::new(AtomicBool::new(true));
    let e = h.hooked_engine(Hooks {
        start: panics_while(&armed),
        ..Hooks::default()
    });
    match e.start_recording() {
        Err(EngineFailure::Internal(m)) => {
            assert!(
                m.starts_with("Recording could not start: internal error"),
                "{m}"
            )
        }
        other => panic!("expected an internal error, got {other:?}"),
    }
    let st = e.status();
    assert_eq!(st.state, RecorderState::Idle);
    assert!(st
        .last_error
        .unwrap()
        .starts_with("Recording could not start: internal error"));

    // Not stuck: the next start works.
    armed.store(false, Ordering::SeqCst);
    e.start_recording().unwrap();
    assert_eq!(e.status().state, RecorderState::Recording);
    e.stop_recording().unwrap();
}

#[test]
fn a_panic_anywhere_in_start_returns_to_idle() {
    let h = Harness::new();
    let armed = Arc::new(AtomicBool::new(true));
    // Panics after the recorder exists, outside the guarded backend call.
    let e = h.hooked_engine(Hooks {
        stats: panics_while(&armed),
        ..Hooks::default()
    });
    let before = h.state_changes();
    let result = catch_unwind(AssertUnwindSafe(|| e.start_recording()));
    assert!(result.is_err(), "the panic should reach the caller");
    let st = e.status();
    assert_eq!(st.state, RecorderState::Idle);
    assert_eq!(
        st.last_error.as_deref(),
        Some("Recording could not start: internal error")
    );
    // Entering `starting` and leaving it were both announced.
    assert_eq!(h.state_changes(), before + 2);

    armed.store(false, Ordering::SeqCst);
    e.start_recording().unwrap();
    e.stop_recording().unwrap();
}

#[test]
fn a_panicking_stop_returns_to_idle() {
    let h = Harness::new();
    let armed = Arc::new(AtomicBool::new(false));
    let e = h.hooked_engine(Hooks {
        stop: panics_while(&armed),
        ..Hooks::default()
    });
    e.start_recording().unwrap();
    h.session().seal();
    armed.store(true, Ordering::SeqCst);
    match e.stop_recording() {
        Err(EngineFailure::Internal(m)) => assert!(m.contains("internal error"), "{m}"),
        other => panic!("expected an internal error, got {other:?}"),
    }
    let st = e.status();
    assert_eq!(st.state, RecorderState::Idle);
    assert!(st.session_id.is_none());
    assert!(st.last_error.unwrap().contains("internal error"));
    assert!(matches!(e.stop_recording(), Err(EngineFailure::Busy(_))));

    // The same when the monitor thread does the stopping.
    armed.store(false, Ordering::SeqCst);
    e.start_recording().unwrap();
    armed.store(true, Ordering::SeqCst);
    h.session().fail("encoder: device removed");
    wait_for("the engine to go idle", || {
        e.status().state == RecorderState::Idle
    });
    assert!(e.status().last_error.unwrap().contains("internal error"));

    // The monitor survived and a new recording works.
    armed.store(false, Ordering::SeqCst);
    e.start_recording().unwrap();
    h.session().fail("again");
    wait_for("the monitor to stop the recording", || {
        e.status().state == RecorderState::Idle
    });
}

#[test]
fn quitting_waits_for_a_start_and_seals_the_recording() {
    let h = Harness::new();
    let (gate, start) = Gate::new();
    let e = h.hooked_engine(Hooks {
        start,
        ..Hooks::default()
    });
    let starter = {
        let e = e.clone();
        thread::spawn(move || e.start_recording())
    };
    gate.wait_entered();
    // Too short a wait gives up and says so.
    assert!(!seal_before_quit(&e, Duration::from_millis(100)));
    assert_eq!(e.status().state, RecorderState::Starting);

    let quitter = {
        let e = e.clone();
        thread::spawn(move || seal_before_quit(&e, Duration::from_secs(20)))
    };
    thread::sleep(Duration::from_millis(150));
    assert!(!quitter.is_finished());
    gate.open();
    starter.join().unwrap().unwrap();
    assert!(quitter.join().unwrap());
    assert_eq!(e.status().state, RecorderState::Idle);
    let sessions = e.recent_sessions();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].state, SessionState::Stopped);
    assert_eq!(sessions[0].segments, 1);
}

#[test]
fn quitting_waits_for_a_stop_to_finish() {
    let h = Harness::new();
    let (gate, stop) = Gate::new();
    let e = h.hooked_engine(Hooks {
        stop,
        ..Hooks::default()
    });
    e.start_recording().unwrap();
    let stopper = {
        let e = e.clone();
        thread::spawn(move || e.stop_recording())
    };
    gate.wait_entered();
    assert_eq!(e.status().state, RecorderState::Stopping);
    let quitter = {
        let e = e.clone();
        thread::spawn(move || seal_before_quit(&e, Duration::from_secs(20)))
    };
    thread::sleep(Duration::from_millis(150));
    assert!(!quitter.is_finished());
    gate.open();
    stopper.join().unwrap().unwrap();
    assert!(quitter.join().unwrap());
    assert_eq!(e.recent_sessions()[0].state, SessionState::Stopped);
}

/* ------------------------------------------------------------------ */
/* Settings, data folder and server changes                            */
/* ------------------------------------------------------------------ */

#[test]
fn a_backlog_is_never_sent_to_a_different_server() {
    let h = Harness::new();
    let first = fake_server("sct_first_server_token_0123456789");
    let second = fake_server("sct_second_server_token_012345678");
    let e = h.engine();

    // Recorded before any server was connected.
    e.start_recording().unwrap();
    h.session().seal();
    e.stop_recording().unwrap();
    assert_eq!(e.status().backlog_segments, 2);

    // The first enrollment takes the local backlog with it.
    e.enroll(&first, "good-key-123", false).unwrap();
    wait_for("the uploader to see the local backlog", || {
        e.status().enrolled && e.status().backlog_segments == 2
    });

    // A different server is refused while those segments wait, with what
    // is at stake spelled out for the confirmation step.
    match e.enroll(&second, "good-key-123", false) {
        Err(EngineFailure::NeedsConfirmation { message, backlog }) => {
            assert_eq!(
                backlog,
                BacklogAtRisk {
                    pending_segments: 2,
                    pending_bytes: 2001,
                    old_server: first.clone(),
                    folder: h.data_dir().display().to_string(),
                }
            );
            assert!(
                message.starts_with(&format!(
                    "2 segments recorded for {first} are still waiting to upload."
                )),
                "{message}"
            );
            // The way out it names is the confirmation, nothing refused.
            assert!(message.contains("confirm leaving them in"), "{message}");
            assert!(!message.contains("new data folder"), "{message}");
        }
        other => panic!("expected a confirmation to be asked for, got {other:?}"),
    }
    assert_eq!(e.settings().server_url, first);
    assert!(h.settings_file().contains(&first));
    assert!(!h.settings_file().contains(&second));
    assert!(e.status().enrolled);

    // Enrolling again with the same server is fine.
    e.enroll(&first, "good-key-123", false).unwrap();
    assert_eq!(e.settings().server_url, first);
    e.shutdown();
}

/// Every file under `dir`, with its size.
fn files_in(dir: &Path) -> Vec<(PathBuf, u64)> {
    let mut found = Vec::new();
    let mut todo = vec![dir.to_path_buf()];
    while let Some(d) = todo.pop() {
        for entry in std::fs::read_dir(&d).unwrap() {
            let entry = entry.unwrap();
            let meta = entry.metadata().unwrap();
            if meta.is_dir() {
                todo.push(entry.path());
            } else {
                found.push((entry.path(), meta.len()));
            }
        }
    }
    found.sort();
    found
}

fn abandon_events(e: &RealEngine, id: SessionId) -> Vec<serde_json::Value> {
    let core = e.inner.core.as_ref().unwrap();
    core.reads
        .events(id)
        .unwrap()
        .into_iter()
        .filter(|(_, kind, _)| kind == "backlog_abandoned")
        .map(|(_, _, detail)| detail)
        .collect()
}

#[test]
fn a_confirmed_server_change_leaves_the_backlog_in_its_folder() {
    let h = Harness::new();
    let first = fake_server("sct_first_server_token_0123456789");
    let second = fake_server("sct_second_server_token_012345678");
    let e = h.engine();
    e.enroll(&first, "good-key-123", false).unwrap();
    e.start_recording().unwrap();
    let id = h.session().id;
    h.session().seal();

    // A recording in progress is refused, confirmed or not.
    for confirm in [false, true] {
        match e.enroll(&second, "good-key-123", confirm) {
            Err(EngineFailure::Invalid(m)) => assert!(m.contains("in progress"), "{m}"),
            other => panic!("expected the change to be refused, got {other:?}"),
        }
    }
    e.stop_recording().unwrap();
    assert!(matches!(
        e.enroll(&second, "good-key-123", false),
        Err(EngineFailure::NeedsConfirmation { .. })
    ));
    assert!(abandon_events(&e, id).is_empty());
    let segments_before = files_in(&h.data_dir().join("sessions"));
    assert_eq!(segments_before.len(), 4);

    // Confirmed: the device moves, the backlog stays, nothing is deleted.
    e.enroll(&second, "good-key-123", true).unwrap();
    let new_folder = h.dir.path().join("data-2");
    let s = e.settings();
    assert_eq!(s.server_url, second);
    assert_eq!(PathBuf::from(&s.data_dir), new_folder);
    assert_eq!(files_in(&h.data_dir().join("sessions")), segments_before);
    let core = e.inner.core.as_ref().unwrap();
    assert_eq!(core.reads.pending_uploads().unwrap().len(), 2);
    // No uploader for the new server runs on the old folder.
    let st = e.status();
    assert!(!st.enrolled);
    let notice = st.last_error.expect("a notice in status");
    assert!(
        notice.contains(&format!(
            "2 segments for {first} were left un-uploaded in {}",
            h.data_dir().display()
        )),
        "{notice}"
    );
    assert!(notice.contains("Nothing was deleted"), "{notice}");
    let events = abandon_events(&e, id);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["reason"], "server_changed");
    assert_eq!(events[0]["pending_segments"], 2);
    assert_eq!(events[0]["pending_bytes"], 2001);
    assert_eq!(events[0]["server"], first.as_str());
    assert_eq!(events[0]["new_server"], second.as_str());
    // Recording waits for the restart, like any folder change.
    match e.start_recording() {
        Err(EngineFailure::Busy(m)) => assert!(m.contains("Restart segcap"), "{m}"),
        other => panic!("expected the start to be refused, got {other:?}"),
    }
    e.shutdown();
    drop(e);

    // After the restart: the new server, the new folder, an empty backlog.
    wait_for("the lock to be released", || {
        InstanceLock::acquire(&h.data_dir()).is_ok()
    });
    let e = h.engine();
    let st = e.status();
    assert!(st.enrolled && st.last_error.is_none());
    assert_eq!(st.backlog_segments, 0);
    assert_eq!(e.inner.core.as_ref().unwrap().data_dir, new_folder);
    assert_eq!(files_in(&h.data_dir().join("sessions")), segments_before);
    e.start_recording().unwrap();
    e.stop_recording().unwrap();
    e.shutdown();
}

#[test]
fn a_different_server_is_refused_while_recording_and_allowed_when_clear() {
    let h = Harness::new();
    let first = fake_server("sct_first_server_token_0123456789");
    let second = fake_server("sct_second_server_token_012345678");
    let e = h.engine();
    e.enroll(&first, "good-key-123", false).unwrap();

    // Nothing recorded for the first server: moving needs no confirmation.
    // The folder still belongs to the first server (its session state and
    // journal events were kept there), so the second gets a fresh one.
    e.enroll(&second, "good-key-123", false).unwrap();
    let new_folder = h.dir.path().join("data-2");
    assert_eq!(e.settings().server_url, second);
    assert_eq!(PathBuf::from(e.settings().data_dir), new_folder);
    let st = e.status();
    assert!(st.last_error.is_none(), "{:?}", st.last_error);
    let restart = st.restart_required.expect("a restart is asked for");
    assert!(restart.contains(&second), "{restart}");
    assert!(
        restart.contains(&new_folder.display().to_string()),
        "{restart}"
    );
    // Nothing for the second server is uploaded from the first one's folder.
    assert!(!st.enrolled);
    assert_eq!(
        binding::read(&h.data_dir()).unwrap().as_deref(),
        Some(first.as_str())
    );
    assert_eq!(
        binding::read(&new_folder).unwrap().as_deref(),
        Some(second.as_str())
    );
    e.shutdown();
    drop(e);
    wait_for("the lock to be released", || {
        InstanceLock::acquire(&h.data_dir()).is_ok()
    });

    let e = h.engine();
    let st = e.status();
    assert!(st.enrolled && st.restart_required.is_none());
    e.start_recording().unwrap();
    assert!(matches!(
        e.enroll(&first, "good-key-123", false),
        Err(EngineFailure::Invalid(_))
    ));
    assert_eq!(e.settings().server_url, second);
    e.stop_recording().unwrap();
    e.shutdown();
}

#[test]
fn a_failed_enrollment_save_keeps_the_previous_server() {
    let h = Harness::new();
    let server = fake_server("sct_SECRET_TOKEN_VALUE_0123456789");
    let e = h.engine();
    // The enrollment record cannot be replaced: a directory is in its place.
    std::fs::create_dir_all(h.config_dir().join(store::ENROLLMENT_FILE)).unwrap();
    match e.enroll(&server, "good-key-123", false) {
        Err(EngineFailure::Internal(m)) => assert!(m.contains("could not be saved"), "{m}"),
        other => panic!("expected the save to fail, got {other:?}"),
    }
    assert_eq!(e.settings().server_url, "");
    assert!(!h.settings_file().contains(&server));
    assert!(!e.status().enrolled);
}

#[test]
fn concurrent_saves_keep_the_settings_file_whole() {
    let h = Harness::new();
    h.write_settings(|s| s.server_url = "https://capture.example.com".into());
    let e = Arc::new(h.engine());

    let workers: Vec<_> = (0..4u32)
        .map(|n| {
            let e = e.clone();
            thread::spawn(move || {
                for i in 0..25u32 {
                    if (n + i) % 2 == 0 {
                        let mut s = e.settings();
                        s.fps = [15, 24, 30, 60][((n + i) % 4) as usize];
                        // What a stale window would send.
                        s.server_url = String::new();
                        e.save_settings(s, false).unwrap();
                    } else {
                        e.set_input_logging(i % 3 == 0).unwrap();
                    }
                }
            })
        })
        .collect();
    for w in workers {
        w.join().unwrap();
    }

    // The file parses, kept the server and is the latest in-memory state.
    let on_disk: Settings = serde_json::from_str(&h.settings_file()).unwrap();
    assert_eq!(on_disk.server_url, "https://capture.example.com");
    assert_eq!(
        serde_json::to_value(&on_disk).unwrap(),
        serde_json::to_value(e.settings()).unwrap()
    );
    let leftovers: Vec<_> = std::fs::read_dir(h.config_dir())
        .unwrap()
        .map(|f| f.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".tmp"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

#[test]
fn saving_settings_during_enrollment_keeps_the_new_server() {
    let h = Harness::new();
    let server = fake_server("sct_SECRET_TOKEN_VALUE_0123456789");
    let e = Arc::new(h.engine());
    let done = Arc::new(AtomicBool::new(false));
    let saver = {
        let (e, done) = (e.clone(), done.clone());
        thread::spawn(move || {
            let mut i = 0usize;
            while !done.load(Ordering::SeqCst) {
                // Read, then save: the read can predate the enrollment.
                let mut s = e.settings();
                s.fps = [15, 24, 30, 60][i % 4];
                e.save_settings(s, false).unwrap();
                i += 1;
            }
        })
    };
    e.enroll(&server, "good-key-123", false).unwrap();
    thread::sleep(Duration::from_millis(50));
    done.store(true, Ordering::SeqCst);
    saver.join().unwrap();

    assert_eq!(e.settings().server_url, server);
    let on_disk: Settings = serde_json::from_str(&h.settings_file()).unwrap();
    assert_eq!(on_disk.server_url, server);
    e.shutdown();
}

#[test]
fn without_a_server_the_data_folder_changes_freely_when_idle() {
    let h = Harness::new();
    let e = h.engine();
    let elsewhere = h
        .dir
        .path()
        .join("elsewhere")
        .to_string_lossy()
        .into_owned();
    let moved = |e: &RealEngine| Settings {
        data_dir: elsewhere.clone(),
        ..e.settings()
    };

    // Never under a recording, confirmed or not.
    e.start_recording().unwrap();
    for confirm in [false, true] {
        match e.save_settings(moved(&e), confirm) {
            Err(EngineFailure::Invalid(m)) => assert!(m.contains("Stop the recording"), "{m}"),
            other => panic!("expected the change to be refused, got {other:?}"),
        }
    }
    assert_eq!(PathBuf::from(e.settings().data_dir), h.data_dir());
    e.stop_recording().unwrap();
    assert_eq!(e.status().backlog_segments, 1);

    // Idle and no server: the segments here wait for nothing, so the folder
    // may change without a confirmation. They stay where they are.
    let before = files_in(&h.data_dir().join("sessions"));
    assert_eq!(
        e.save_settings(moved(&e), false).unwrap().data_dir,
        elsewhere
    );
    assert!(h.settings_file().contains("elsewhere"));
    assert_eq!(files_in(&h.data_dir().join("sessions")), before);
    assert!(e.status().last_error.is_none());
    match e.start_recording() {
        Err(EngineFailure::Busy(m)) => assert!(m.contains("Restart segcap"), "{m}"),
        other => panic!("expected the start to be refused, got {other:?}"),
    }
}

#[test]
fn an_enrolled_data_folder_change_needs_confirmation() {
    let h = Harness::new();
    let server = fake_server("sct_SECRET_TOKEN_VALUE_0123456789");
    let e = h.engine();
    e.enroll(&server, "good-key-123", false).unwrap();
    let elsewhere = h
        .dir
        .path()
        .join("elsewhere")
        .to_string_lossy()
        .into_owned();
    let moved = |e: &RealEngine| Settings {
        data_dir: elsewhere.clone(),
        ..e.settings()
    };

    e.start_recording().unwrap();
    let id = h.session().id;
    h.session().seal();
    h.session().seal();
    // A recording in progress is refused even when confirmed.
    match e.save_settings(moved(&e), true) {
        Err(EngineFailure::Invalid(m)) => assert!(m.contains("Stop the recording"), "{m}"),
        other => panic!("expected the change to be refused, got {other:?}"),
    }
    e.stop_recording().unwrap();

    // Unconfirmed: a typed refusal that says what would be left behind.
    match e.save_settings(moved(&e), false) {
        Err(EngineFailure::NeedsConfirmation { message, backlog }) => {
            assert_eq!(
                backlog,
                BacklogAtRisk {
                    pending_segments: 3,
                    pending_bytes: 3003,
                    old_server: server.clone(),
                    folder: h.data_dir().display().to_string(),
                }
            );
            assert!(message.starts_with("3 segments in "), "{message}");
        }
        other => panic!("expected a confirmation to be asked for, got {other:?}"),
    }
    assert_eq!(PathBuf::from(e.settings().data_dir), h.data_dir());
    assert!(!h.settings_file().contains("elsewhere"));
    assert!(abandon_events(&e, id).is_empty());
    // Other settings still save while the folder stays.
    let mut s = e.settings();
    s.fps = 60;
    assert_eq!(e.save_settings(s, false).unwrap().fps, 60);

    // Confirmed: the setting changes, the old folder is left as it is.
    let before = files_in(&h.data_dir().join("sessions"));
    assert_eq!(before.len(), 6);
    assert_eq!(
        e.save_settings(moved(&e), true).unwrap().data_dir,
        elsewhere
    );
    assert!(h.settings_file().contains("elsewhere"));
    assert_eq!(files_in(&h.data_dir().join("sessions")), before);
    let core = e.inner.core.as_ref().unwrap();
    assert_eq!(core.reads.pending_uploads().unwrap().len(), 3);
    let events = abandon_events(&e, id);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["reason"], "data_folder_changed");
    assert_eq!(events[0]["pending_segments"], 3);
    assert_eq!(events[0]["pending_bytes"], 3003);
    assert_eq!(events[0]["server"], server.as_str());
    assert_eq!(events[0]["folder"], h.data_dir().display().to_string());
    assert_eq!(events[0]["new_folder"], elsewhere.as_str());
    let notice = e.status().last_error.expect("a notice in status");
    assert!(
        notice.contains(&format!(
            "3 segments for {server} were left un-uploaded in {}",
            h.data_dir().display()
        )),
        "{notice}"
    );
    // Saving again does not ask or record a second time.
    let mut s = e.settings();
    s.fps = 24;
    e.save_settings(s, false).unwrap();
    assert_eq!(abandon_events(&e, id).len(), 1);
    e.shutdown();
}

#[test]
fn a_changed_data_folder_needs_a_restart_before_recording() {
    let h = Harness::new();
    let e = h.engine();
    let elsewhere = h
        .dir
        .path()
        .join("elsewhere")
        .to_string_lossy()
        .into_owned();
    let here = e.settings().data_dir;

    // Nothing recorded, nothing waiting: the folder may change.
    let mut s = e.settings();
    s.data_dir = elsewhere.clone();
    assert_eq!(e.save_settings(s, false).unwrap().data_dir, elsewhere);
    // Recording into the old folder now would strand it at the next start.
    match e.start_recording() {
        Err(EngineFailure::Busy(m)) => assert!(m.contains("Restart segcap"), "{m}"),
        other => panic!("expected the start to be refused, got {other:?}"),
    }
    assert_eq!(h.fake.starts.load(Ordering::SeqCst), 0);
    assert_eq!(e.status().state, RecorderState::Idle);

    // Changing back to the open folder needs no restart.
    let mut s = e.settings();
    s.data_dir = here;
    e.save_settings(s, false).unwrap();
    e.start_recording().unwrap();
    e.stop_recording().unwrap();
}

#[test]
fn invalid_values_in_the_settings_file_are_reset_with_a_notice() {
    let h = Harness::new();
    h.write_settings(|s| {
        s.fps = 31;
        s.segment_seconds = 0;
        s.bitrate_kbps = Some(5);
        s.pause_hotkey = String::new();
        s.audio = false;
    });
    let e = h.engine();
    let s = e.settings();
    let d = Settings::default();
    assert_eq!(
        (s.fps, s.segment_seconds, s.bitrate_kbps, s.pause_hotkey),
        (d.fps, d.segment_seconds, d.bitrate_kbps, d.pause_hotkey)
    );
    // Valid values are kept, and the user is told what was reset.
    assert!(!s.audio);
    assert_eq!(PathBuf::from(&s.data_dir), h.data_dir());
    let notice = e.status().last_error.expect("a notice in status");
    for field in [
        "frame rate",
        "segment length",
        "video bitrate",
        "pause shortcut",
    ] {
        assert!(notice.contains(field), "{notice}");
    }
    // The recorder runs with the repaired values.
    e.start_recording().unwrap();
    let cfg = h.fake.config.lock().unwrap().clone().unwrap();
    assert_eq!((cfg.fps, cfg.segment_target), (30, 4 * HNS_PER_SEC));
    e.stop_recording().unwrap();
}

/* ------------------------------------------------------------------ */
/* A data folder belongs to one server                                 */
/* ------------------------------------------------------------------ */

impl Harness {
    /// Ends `e` and waits until its data folder is free again.
    fn close(&self, e: RealEngine) {
        let open = e.inner.core.as_ref().map(|core| core.data_dir.clone());
        e.shutdown();
        drop(e);
        if let Some(dir) = open {
            wait_for("the lock to be released", || {
                InstanceLock::acquire(&dir).is_ok()
            });
        }
    }

    fn sibling(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }
}

fn pending(e: &RealEngine) -> usize {
    let core = e.inner.core.as_ref().unwrap();
    core.reads.pending_uploads().unwrap().len()
}

/// Enrolled with `server`, with two sealed segments waiting for it.
fn engine_with_a_backlog(h: &Harness, server: &str) -> (RealEngine, SessionId) {
    let e = h.engine();
    e.enroll(server, "good-key-123", false).unwrap();
    e.start_recording().unwrap();
    let id = h.session().id;
    h.session().seal();
    e.stop_recording().unwrap();
    assert_eq!(pending(&e), 2);
    (e, id)
}

#[test]
fn the_folder_left_at_a_server_change_cannot_be_chosen_again() {
    let h = Harness::new();
    let first = fake_server("sct_first_server_token_0123456789");
    let second = fake_server("sct_second_server_token_012345678");
    let (e, _) = engine_with_a_backlog(&h, &first);
    e.enroll(&second, "good-key-123", true).unwrap();
    let new_folder = h.sibling("data-2");
    assert_eq!(PathBuf::from(e.settings().data_dir), new_folder);

    // Pointing the data folder back at the first server's recordings is
    // refused, confirmed or not: the second server's uploader would
    // otherwise find them after the restart.
    let back = |e: &RealEngine| Settings {
        data_dir: h.data_dir().to_string_lossy().into_owned(),
        ..e.settings()
    };
    let refused = |e: &RealEngine| {
        for confirm in [false, true] {
            match e.save_settings(back(e), confirm) {
                Err(EngineFailure::Invalid(m)) => {
                    assert!(m.contains(&format!("holds recordings for {first}")), "{m}");
                    assert!(m.contains(&second), "{m}");
                }
                other => panic!("expected the folder to be refused, got {other:?}"),
            }
        }
        assert_eq!(PathBuf::from(e.settings().data_dir), new_folder);
        assert!(!h.settings_file().contains(r#"data""#));
    };
    refused(&e);
    h.close(e);

    // The same after the restart, when that folder is no longer the open one.
    let e = h.engine();
    assert_eq!(e.inner.core.as_ref().unwrap().data_dir, new_folder);
    assert!(e.status().enrolled);
    refused(&e);
    // Other settings still save.
    let mut s = e.settings();
    s.fps = 60;
    assert_eq!(e.save_settings(s, false).unwrap().fps, 60);
    h.close(e);

    // Even a settings file edited by hand does not get the first server's
    // backlog uploaded to the second: no uploader runs on that folder and
    // nothing is recorded into it.
    h.write_settings(|s| s.server_url = second.clone());
    let e = h.engine();
    assert_eq!(e.inner.core.as_ref().unwrap().data_dir, h.data_dir());
    let st = e.status();
    assert!(!st.enrolled);
    let notice = st.last_error.expect("a notice in status");
    assert!(
        notice.contains(&format!("holds recordings for {first}")),
        "{notice}"
    );
    assert!(notice.contains("Uploads are off"), "{notice}");
    match e.start_recording() {
        Err(EngineFailure::Invalid(m)) => {
            assert!(m.contains(&format!("holds recordings for {first}")), "{m}")
        }
        other => panic!("expected the start to be refused, got {other:?}"),
    }
    assert_eq!(h.fake.starts.load(Ordering::SeqCst), 1);
    assert!(lock(&e.inner.uploader).is_none());
    assert_eq!(pending(&e), 2);
    // Enrolling with the second server from here gives it a fresh folder
    // again, and still asks about what stays.
    assert!(matches!(
        e.enroll(&second, "good-key-123", false),
        Err(EngineFailure::NeedsConfirmation { .. })
    ));
    h.close(e);
}

#[test]
fn a_lost_server_setting_does_not_free_the_backlog_for_another_server() {
    let h = Harness::new();
    let first = fake_server("sct_first_server_token_0123456789");
    let second = fake_server("sct_second_server_token_012345678");
    let (e, id) = engine_with_a_backlog(&h, &first);
    let segments_before = files_in(&h.data_dir().join("sessions"));
    h.close(e);

    // The settings file comes back with a server address that cannot be
    // used: it is reset, and the app no longer knows a server.
    h.write_settings(|s| s.server_url = "http://capture.example.com/x".into());
    let e = h.engine();
    assert_eq!(e.settings().server_url, "");
    let st = e.status();
    assert!(!st.enrolled);
    assert!(st.last_error.unwrap().contains("server address"));

    // The folder still knows whose recordings it holds.
    match e.enroll(&second, "good-key-123", false) {
        Err(EngineFailure::NeedsConfirmation { message, backlog }) => {
            assert_eq!(backlog.pending_segments, 2);
            assert_eq!(backlog.old_server, first);
            assert!(
                message.starts_with(&format!("2 segments recorded for {first}")),
                "{message}"
            );
        }
        other => panic!("expected a confirmation to be asked for, got {other:?}"),
    }
    assert_eq!(e.settings().server_url, "");
    assert!(lock(&e.inner.uploader).is_none());

    e.enroll(&second, "good-key-123", true).unwrap();
    let new_folder = h.sibling("data-2");
    assert_eq!(PathBuf::from(e.settings().data_dir), new_folder);
    assert!(lock(&e.inner.uploader).is_none());
    assert_eq!(pending(&e), 2);
    let events = abandon_events(&e, id);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["server"], first.as_str());
    assert_eq!(events[0]["new_server"], second.as_str());
    assert_eq!(
        events[0]["new_folder"],
        new_folder.display().to_string().as_str()
    );
    assert_eq!(events[0]["uploader_stopped"], true);
    let st = e.status();
    let notice = st.last_error.expect("a notice in status");
    assert!(
        notice.contains(&format!("2 segments for {first} were left un-uploaded")),
        "{notice}"
    );
    let restart = st.restart_required.expect("a restart is asked for");
    assert!(
        restart.contains(&second) && restart.contains("data-2"),
        "{restart}"
    );
    h.close(e);

    let e = h.engine();
    let st = e.status();
    assert!(st.enrolled && st.last_error.is_none());
    assert_eq!(e.inner.core.as_ref().unwrap().data_dir, new_folder);
    assert_eq!(pending(&e), 0);
    assert_eq!(files_in(&h.data_dir().join("sessions")), segments_before);
    h.close(e);
}

#[test]
fn a_recording_made_while_enrolling_never_goes_to_the_new_server() {
    let h = Harness::new();
    let first = fake_server("sct_first_server_token_0123456789");
    let (gate, slow) = Gate::new();
    let second = fake_server_with("sct_second_server_token_012345678", Arc::from(slow));
    let e = Arc::new(h.engine());
    e.enroll(&first, "good-key-123", false).unwrap();
    let enroll_second = |confirm: bool| {
        let (e, second) = (e.clone(), second.clone());
        thread::spawn(move || e.enroll(&second, "good-key-123", confirm))
    };
    let unchanged = || {
        assert_eq!(e.settings().server_url, first);
        assert_eq!(PathBuf::from(e.settings().data_dir), h.data_dir());
        assert!(!h.settings_file().contains(&second));
        assert!(!h.sibling("data-2").exists());
        // Still enrolled with the first server, token included.
        assert!(e.status().enrolled);
        assert!(FileTokenStore::new(&h.config_dir())
            .get(&first)
            .unwrap()
            .is_some());
        assert_eq!(
            binding::read(&h.data_dir()).unwrap().as_deref(),
            Some(first.as_str())
        );
    };

    // Idle and nothing waiting when the enrollment is asked for. The server
    // takes its time, and a recording starts before it answers.
    let enrolling = enroll_second(false);
    gate.wait_entered();
    e.start_recording().unwrap();
    h.session().seal();
    // A second enrollment cannot run next to the first.
    assert!(matches!(
        e.enroll(&second, "good-key-123", false),
        Err(EngineFailure::Busy(_))
    ));
    gate.open();
    match enrolling.join().unwrap() {
        Err(EngineFailure::Busy(m)) => {
            assert!(m.contains("started while this device was enrolling"), "{m}")
        }
        other => panic!("expected the enrollment to be refused, got {other:?}"),
    }
    unchanged();
    assert_eq!(e.status().state, RecorderState::Recording);

    // Once that recording has stopped, what it left is a backlog for the
    // first server: asking again needs the confirmation.
    e.stop_recording().unwrap();
    let enrolling = enroll_second(false);
    match enrolling.join().unwrap() {
        Err(EngineFailure::NeedsConfirmation { backlog, .. }) => {
            assert_eq!(backlog.pending_segments, 2);
            assert_eq!(backlog.old_server, first);
        }
        other => panic!("expected a confirmation to be asked for, got {other:?}"),
    }
    unchanged();

    // Confirmed for those two; two more are sealed while the server
    // answers. The count that is written down is the one that stays.
    let enrolling = enroll_second(true);
    wait_for("the confirmed enrollment to reach the server", || {
        gate.entered.load(Ordering::SeqCst) == 2
    });
    e.start_recording().unwrap();
    let id = h.session().id;
    h.session().seal();
    e.stop_recording().unwrap();
    gate.open();
    enrolling.join().unwrap().unwrap();
    assert_eq!(e.settings().server_url, second);
    assert_eq!(PathBuf::from(e.settings().data_dir), h.sibling("data-2"));
    assert!(lock(&e.inner.uploader).is_none());
    assert_eq!(pending(&e), 4);
    let events = abandon_events(&e, id);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["pending_segments"], 4);
    assert_eq!(events[0]["server"], first.as_str());
    // The old server's token is gone from the store.
    let tokens = FileTokenStore::new(&h.config_dir());
    assert!(tokens.get(&first).unwrap().is_none());
    assert!(tokens.get(&second).unwrap().is_some());
    // And nothing records into the old folder for the new server.
    assert!(matches!(e.start_recording(), Err(EngineFailure::Busy(_))));
    e.shutdown();
}

#[test]
fn an_enrollment_that_finds_a_backlog_only_afterwards_asks_first() {
    let h = Harness::new();
    let first = fake_server("sct_first_server_token_0123456789");
    let (gate, slow) = Gate::new();
    let second = fake_server_with("sct_second_server_token_012345678", Arc::from(slow));
    let e = Arc::new(h.engine());
    e.enroll(&first, "good-key-123", false).unwrap();

    let enrolling = {
        let (e, second) = (e.clone(), second.clone());
        thread::spawn(move || e.enroll(&second, "good-key-123", false))
    };
    gate.wait_entered();
    // A whole recording fits into the wait for the server.
    e.start_recording().unwrap();
    e.stop_recording().unwrap();
    gate.open();
    match enrolling.join().unwrap() {
        Err(EngineFailure::NeedsConfirmation { backlog, .. }) => {
            assert_eq!(backlog.pending_segments, 1);
            assert_eq!(backlog.old_server, first);
        }
        other => panic!("expected a confirmation to be asked for, got {other:?}"),
    }
    assert_eq!(e.settings().server_url, first);
    assert_eq!(PathBuf::from(e.settings().data_dir), h.data_dir());
    assert!(!h.sibling("data-2").exists());
    assert!(e.status().enrolled);
    e.shutdown();
}

#[test]
fn a_confirmed_folder_change_stops_uploads_and_coming_back_resumes_them() {
    let h = Harness::new();
    let server = fake_server("sct_SECRET_TOKEN_VALUE_0123456789");
    let (e, id) = engine_with_a_backlog(&h, &server);
    let elsewhere = h.sibling("elsewhere").to_string_lossy().into_owned();
    let here = e.settings().data_dir;
    let moved = |to: &str| Settings {
        data_dir: to.to_string(),
        ..e.settings()
    };

    // The confirmation says the segments will not be uploaded: from the
    // moment it is given, they are not.
    e.save_settings(moved(&elsewhere), true).unwrap();
    assert!(lock(&e.inner.uploader).is_none());
    let st = e.status();
    assert!(!st.enrolled);
    assert_eq!(st.backlog_segments, 2);
    assert!(st.last_error.unwrap().contains("were left un-uploaded"));
    let restart = st.restart_required.expect("a restart is asked for");
    assert!(restart.contains("elsewhere"), "{restart}");
    let events = abandon_events(&e, id);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["uploader_stopped"], true);

    // Back to the open folder before any restart: nothing is left behind
    // after all, uploads run again and the notice goes.
    e.save_settings(moved(&here), false).unwrap();
    let st = e.status();
    assert!(st.enrolled && st.restart_required.is_none());
    assert!(st.last_error.is_none(), "{:?}", st.last_error);
    let core = e.inner.core.as_ref().unwrap();
    let resumed = core
        .reads
        .events(id)
        .unwrap()
        .into_iter()
        .filter(|(_, kind, _)| kind == "backlog_resumed")
        .count();
    assert_eq!(resumed, 1);
    e.start_recording().unwrap();
    e.stop_recording().unwrap();

    // Leaving again asks again.
    assert!(matches!(
        e.save_settings(moved(&elsewhere), false),
        Err(EngineFailure::NeedsConfirmation { .. })
    ));
    e.shutdown();
}

/* ------------------------------------------------------------------ */
/* Smaller guarantees                                                  */
/* ------------------------------------------------------------------ */

#[test]
fn a_pause_during_start_is_seen_before_the_recorder_goes_live() {
    let h = Harness::new();
    let (gate, start) = Gate::new();
    let e = h.hooked_engine(Hooks {
        start,
        ..Hooks::default()
    });
    let starter = {
        let e = e.clone();
        thread::spawn(move || e.start_recording())
    };
    gate.wait_entered();
    e.set_input_logging(false).unwrap();
    gate.open();
    starter.join().unwrap().unwrap();
    // The recorder was configured as not paused, yet started paused: the
    // request reached it through the flag it shares with the engine.
    let cfg = h.fake.config.lock().unwrap().clone().unwrap();
    assert!(!cfg.input_logging_paused);
    assert_eq!(*h.fake.paused_when_live.lock().unwrap(), Some(true));
    e.stop_recording().unwrap();

    // A resume during the next start errs on the quiet side: the session
    // starts paused, as it was configured, and is resumed once it exists.
    let starter = {
        let e = e.clone();
        thread::spawn(move || e.start_recording())
    };
    wait_for("the second start to begin", || {
        gate.entered.load(Ordering::SeqCst) == 2
    });
    e.set_input_logging(true).unwrap();
    gate.open();
    starter.join().unwrap().unwrap();
    assert_eq!(*h.fake.paused_when_live.lock().unwrap(), Some(true));
    assert_eq!(*h.session().input_logging.lock().unwrap(), [true]);
    assert!(e.status().input_logging);
    e.stop_recording().unwrap();
}

#[test]
fn a_failed_settings_save_leaves_memory_and_recorder_as_they_were() {
    let h = Harness::new();
    let e = h.engine();
    e.start_recording().unwrap();
    // The settings file cannot be replaced: a directory is in its place.
    let file = h.config_dir().join(SETTINGS_FILE);
    std::fs::remove_file(&file).unwrap();
    std::fs::create_dir_all(&file).unwrap();

    let mut s = e.settings();
    assert!(s.input_logging);
    s.input_logging = false;
    s.fps = 60;
    match e.save_settings(s, false) {
        Err(EngineFailure::Internal(m)) => assert!(m.contains("could not be saved"), "{m}"),
        other => panic!("expected the save to fail, got {other:?}"),
    }
    let now = e.settings();
    assert!(now.input_logging);
    assert_eq!(now.fps, 30);
    assert!(e.status().input_logging);
    assert!(!e.inner.input_paused.load(Ordering::SeqCst));
    // The recorder was told the choice when it went live, then the new
    // one, then the old one again.
    assert_eq!(
        *h.session().input_logging.lock().unwrap(),
        [true, false, true]
    );

    // A pause is different: it holds even when it cannot be saved.
    assert!(matches!(
        e.set_input_logging(false),
        Err(EngineFailure::Internal(_))
    ));
    assert!(!e.settings().input_logging);
    assert!(e.inner.input_paused.load(Ordering::SeqCst));
    assert_eq!(
        h.session().input_logging.lock().unwrap().last(),
        Some(&false)
    );
    e.stop_recording().unwrap();
}

#[test]
fn toggling_input_logging_is_one_step() {
    let h = Harness::new();
    let e = Arc::new(h.engine());
    let before = e.settings().input_logging;
    assert_eq!(e.toggle_input_logging().unwrap(), !before);
    assert_eq!(e.toggle_input_logging().unwrap(), before);
    // An even number of presses from several threads ends where it began.
    let workers: Vec<_> = (0..4)
        .map(|_| {
            let e = e.clone();
            thread::spawn(move || {
                for _ in 0..10 {
                    e.toggle_input_logging().unwrap();
                }
            })
        })
        .collect();
    for w in workers {
        w.join().unwrap();
    }
    assert_eq!(e.settings().input_logging, before);
    assert!(h
        .settings_file()
        .contains(&format!(r#""input_logging": {before}"#)));
}

#[test]
fn the_monitor_survives_a_panicking_pass() {
    let h = Harness::new();
    let armed = Arc::new(AtomicBool::new(false));
    let e = h.hooked_engine(Hooks {
        stats: panics_while(&armed),
        ..Hooks::default()
    });
    e.start_recording().unwrap();
    // The recorder's counters panic for a few passes of the monitor.
    armed.store(true, Ordering::SeqCst);
    thread::sleep(TICK * 3);
    e.tick_now();
    armed.store(false, Ordering::SeqCst);
    assert_eq!(e.status().state, RecorderState::Recording);

    // The monitor thread is still there to notice a failed recorder.
    h.session().fail("encoder: device removed");
    wait_for("the monitor to stop the recording", || {
        e.status().state == RecorderState::Idle
    });
    // Events are emitted after the state lock is released, so the error
    // event can trail the idle state by a moment.
    wait_for("the error event", || !h.errors().is_empty());
    let errors = h.errors();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].code, "recorder_failed");
    assert_eq!(e.status().last_error.as_deref(), Some(&*errors[0].message));
}

#[test]
fn a_failure_is_reported_before_the_journal_is_read_again() {
    let h = Harness::new();
    // What the status said at the moment the error event arrived.
    type AtError = (RecorderState, Option<String>, u32);
    let seen: Arc<Mutex<Vec<AtError>>> = Arc::default();
    let engine: Arc<Mutex<Option<Arc<RealEngine>>>> = Arc::default();
    let (at_error, shared) = (seen.clone(), engine.clone());
    let e = Arc::new(RealEngine::with_parts(
        Arc::new(move |event| {
            let engine = shared.lock().unwrap().clone();
            if let (EngineEvent::Error(_), Some(e)) = (&event, engine) {
                let st = e.status();
                at_error
                    .lock()
                    .unwrap()
                    .push((st.state, st.last_error, st.backlog_segments));
            }
        }),
        EngineParts {
            config_dir: h.config_dir(),
            tokens: Box::new(FileTokenStore::new(&h.config_dir())),
            recorder: Box::new(FakeBackend(h.fake.clone())),
            restart: RestartPolicy::default(),
            gate: h.gate.clone(),
            host: h.host.clone(),
        },
    ));
    *engine.lock().unwrap() = Some(e.clone());
    e.start_recording().unwrap();
    assert_eq!(e.status().backlog_segments, 0);
    h.session().fail("encoder: device removed");
    wait_for("the error event", || !seen.lock().unwrap().is_empty());

    // The state was already settled when the event went out, and the
    // segment the stop sealed had not been counted yet: the event does not
    // wait for the journal reads that follow a stop.
    let (state, last_error, backlog) = seen.lock().unwrap()[0].clone();
    assert_eq!(state, RecorderState::Idle);
    assert!(last_error.is_some_and(|m| m.contains("encoder: device removed")));
    assert_eq!(backlog, 0);
    wait_for("the sealed segment to be counted", || {
        e.status().backlog_segments == 1
    });
    assert_eq!(seen.lock().unwrap().len(), 1);
    // The sink no longer keeps the engine alive.
    *engine.lock().unwrap() = None;
}

#[test]
fn the_instance_guard_is_free_as_soon_as_it_is_dropped() {
    let dir = tempfile::tempdir().unwrap();
    // No waiting between the two: dropping joins the thread that owns the
    // named mutex, so the next holder never finds it taken.
    for _ in 0..50 {
        let held = InstanceGuardThread::hold(dir.path()).unwrap();
        assert!(held.thread.is_some());
        drop(held);
    }
}

#[test]
fn a_fresh_sibling_is_reserved_by_creating_it() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("segcap");
    std::fs::create_dir(&base).unwrap();
    // A file with the next name is skipped too, not overwritten.
    std::fs::write(dir.path().join("segcap-2"), b"x").unwrap();
    let a = fresh_sibling(&base).unwrap();
    let b = fresh_sibling(&base).unwrap();
    assert_eq!(a, dir.path().join("segcap-3"));
    assert_eq!(b, dir.path().join("segcap-4"));
    assert!(a.is_dir() && b.is_dir());
    assert_eq!(std::fs::read(dir.path().join("segcap-2")).unwrap(), b"x");
}

#[test]
fn a_success_body_is_never_repeated_in_an_enrollment_error() {
    const TOKEN: &str = "sct_SECRET_TOKEN_VALUE_0123456789";
    // A server that answers 200 instead of 201, token included.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let server = format!("http://{}", listener.local_addr().unwrap());
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let body = format!(r#"{{"device_id":"dev-1","token":"{TOKEN}"}}"#);
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    let h = Harness::new();
    let e = h.engine();
    match e.enroll(&server, "good-key-123", false) {
        Err(EngineFailure::Network(m)) => {
            assert!(!m.contains(TOKEN) && !m.contains("sct_"), "{m}");
            assert!(m.contains("did not answer like a segcap server"), "{m}");
        }
        other => panic!("expected the answer to be refused, got {other:?}"),
    }
    assert!(!e.status().enrolled);
    // And the layer below: a 2xx answer is never turned into a server
    // error that carries its body.
    let failure = enroll_failure(
        &server,
        ApiError::Server {
            status: 200,
            code: "http".into(),
            message: format!("token={TOKEN}"),
        },
    );
    assert!(!failure.to_string().contains(TOKEN));
}

/* ------------------------------------------------------------------ */
/* Interruptions and automatic restarts                                */
/* ------------------------------------------------------------------ */

fn wait_state(e: &RealEngine, state: RecorderState) {
    wait_for(&format!("the engine to be {state:?}"), || {
        e.status().state == state
    });
}

fn link_events(e: &RealEngine, id: SessionId) -> Vec<serde_json::Value> {
    let core = e.inner.core.as_ref().unwrap();
    core.reads
        .events(id)
        .unwrap()
        .into_iter()
        .filter(|(_, kind, _)| kind == "session_continues")
        .map(|(_, _, detail)| detail)
        .collect()
}

#[test]
fn a_suspend_ends_the_session_quietly_and_a_new_one_starts_after_resume() {
    let h = Harness::new();
    let e = h.engine();
    e.start_recording().unwrap();
    let first = h.session().id;
    h.session().seal();
    h.session()
        .fail_with(StopReason::Suspend, "the system is suspending");

    // Sealed and stopped, but not an error and not idle.
    wait_state(&e, RecorderState::Resuming);
    let st = e.status();
    assert_eq!(st.resuming.as_deref(), Some("Resuming after sleep"));
    assert!(st.last_error.is_none(), "{:?}", st.last_error);
    assert!(h.errors().is_empty());
    assert_eq!(e.recent_sessions()[0].state, SessionState::Stopped);
    assert_eq!(st.recent_segments.len(), 2);
    // A start by hand is refused while the restart is pending.
    assert!(matches!(e.start_recording(), Err(EngineFailure::Busy(_))));

    // The machine is still on its way to sleep: nothing starts.
    h.fake.awake_for(2);
    e.tick_now();
    assert_eq!(h.fake.starts(), 1);
    // It slept for an hour and has just come back: devices are settling.
    h.fake.asleep_for(3600);
    h.fake.awake_for(1);
    e.tick_now();
    assert_eq!(h.fake.starts(), 1);
    assert_eq!(e.status().state, RecorderState::Resuming);
    // Settled: a new session records.
    h.fake.awake_for(3);
    wait_state(&e, RecorderState::Recording);
    assert_eq!(h.fake.starts(), 2);
    let second = h.session().id;
    assert_ne!(second, first);

    // The new session says which one it continues, and why.
    let links = link_events(&e, second);
    assert_eq!(links.len(), 1, "{links:?}");
    assert_eq!(links[0]["previous_session_id"], first.to_string());
    assert_eq!(links[0]["reason"], "suspend");
    assert!(link_events(&e, first).is_empty());
    let st = e.status();
    assert_eq!(st.session_id, Some(second.to_string()));
    assert!(st.resuming.is_none() && st.last_error.is_none());
    assert_eq!(
        st.notices,
        ["Recording continued in a new session after the computer went to sleep."]
    );
    assert!(h.errors().is_empty());

    e.stop_recording().unwrap();
    let st = e.status();
    assert_eq!(st.state, RecorderState::Idle);
    assert!(st.notices.is_empty() && st.last_error.is_none());
    // Nothing restarts after a stop by the user.
    h.fake.awake_for(600);
    e.tick_now();
    assert_eq!(h.fake.starts(), 2);
}

#[test]
fn the_sixth_interruption_in_ten_minutes_stops_with_a_message() {
    let h = Harness::new();
    let e = h.engine();
    e.start_recording().unwrap();
    for restart in 1..=5u32 {
        h.session()
            .fail_with(StopReason::DisplayLost, "the monitor is gone");
        wait_state(&e, RecorderState::Resuming);
        assert_eq!(
            e.status().resuming.as_deref(),
            Some("Waiting for the display to come back")
        );
        h.fake.awake_for(2);
        wait_state(&e, RecorderState::Recording);
        assert_eq!(h.fake.starts(), 1 + restart);
    }
    assert!(h.errors().is_empty());

    h.session()
        .fail_with(StopReason::DisplayLost, "the monitor is gone");
    wait_state(&e, RecorderState::Idle);
    wait_for("the error event", || !h.errors().is_empty());
    let st = e.status();
    let shown = st.last_error.expect("the reason in status");
    assert!(
        shown.contains("interrupted more than 5 times in 10 minutes"),
        "{shown}"
    );
    assert!(
        shown.contains("the recorded display was disconnected"),
        "{shown}"
    );
    assert!(shown.contains("Press Record"), "{shown}");
    assert!(st.resuming.is_none());
    let errors = h.errors();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].code, "restart_budget_exhausted");
    assert_eq!(errors[0].message, shown);
    // And it stays stopped.
    h.fake.awake_for(120);
    e.tick_now();
    assert_eq!(h.fake.starts(), 6);
    assert_eq!(e.status().state, RecorderState::Idle);

    // The user can always start again; that clears the message.
    e.start_recording().unwrap();
    assert!(e.status().last_error.is_none());
    e.stop_recording().unwrap();
}

#[test]
fn a_stop_by_the_user_cancels_a_pending_restart() {
    let h = Harness::new();
    let e = h.engine();
    e.start_recording().unwrap();
    h.session()
        .fail_with(StopReason::Suspend, "the system is suspending");
    wait_state(&e, RecorderState::Resuming);

    e.stop_recording().unwrap();
    let st = e.status();
    assert_eq!(st.state, RecorderState::Idle);
    assert!(st.resuming.is_none() && st.last_error.is_none());
    // The machine sleeps and wakes: nothing starts.
    h.fake.asleep_for(3600);
    h.fake.awake_for(60);
    e.tick_now();
    assert_eq!(h.fake.starts(), 1);
    assert_eq!(e.status().state, RecorderState::Idle);
    assert!(h.errors().is_empty());
    // Stopping again is refused like any stop while idle.
    assert!(matches!(e.stop_recording(), Err(EngineFailure::Busy(_))));
}

#[test]
fn a_stop_by_the_user_wins_over_a_restart_that_is_already_starting() {
    let h = Harness::new();
    let (gate, start) = Gate::new();
    let e = h.hooked_engine(Hooks {
        start,
        ..Hooks::default()
    });
    let starter = {
        let e = e.clone();
        thread::spawn(move || e.start_recording())
    };
    gate.wait_entered();
    gate.open();
    starter.join().unwrap().unwrap();
    let first = h.session().id;

    h.session()
        .fail_with(StopReason::DeviceLost, "the graphics device was reset");
    wait_state(&e, RecorderState::Resuming);
    h.fake.awake_for(2);
    // The monitor is inside the recorder's start now.
    wait_for("the restart to begin", || {
        gate.entered.load(Ordering::SeqCst) == 2
    });
    e.stop_recording().unwrap();
    assert_eq!(e.status().state, RecorderState::Stopping);
    assert!(matches!(e.start_recording(), Err(EngineFailure::Busy(_))));
    gate.open();

    // What the restart started is sealed at once; nothing records.
    wait_state(&e, RecorderState::Idle);
    assert_eq!(h.fake.starts(), 2);
    let second = h.session().id;
    assert_ne!(second, first);
    let sessions = e.recent_sessions();
    assert_eq!(sessions[0].session_id, second.to_string());
    assert_eq!(sessions[0].state, SessionState::Stopped);
    let st = e.status();
    assert!(st.last_error.is_none(), "{:?}", st.last_error);
    assert!(h.errors().is_empty());
    assert!(lock(&e.inner.rec).active.is_none());
    h.fake.awake_for(600);
    thread::sleep(TICK * 3);
    assert_eq!(h.fake.starts(), 2);
    assert_eq!(e.status().state, RecorderState::Idle);
}

#[test]
fn a_stop_by_the_user_wins_while_the_monitor_is_sealing_an_interruption() {
    let h = Harness::new();
    let (gate, stop) = Gate::new();
    let e = h.hooked_engine(Hooks {
        stop,
        ..Hooks::default()
    });
    e.start_recording().unwrap();
    h.session()
        .fail_with(StopReason::Suspend, "the system is suspending");
    // The monitor is inside the recorder's stop, sealing.
    gate.wait_entered();
    assert_eq!(e.status().state, RecorderState::Stopping);
    // The user's stop is accepted, not refused as busy.
    e.stop_recording().unwrap();
    gate.open();
    wait_state(&e, RecorderState::Idle);
    let st = e.status();
    assert!(st.resuming.is_none() && st.last_error.is_none(), "{st:?}");
    assert_eq!(e.recent_sessions()[0].state, SessionState::Stopped);
    // The machine sleeps and wakes: nothing restarts.
    h.fake.asleep_for(3600);
    h.fake.awake_for(60);
    e.tick_now();
    assert_eq!(h.fake.starts(), 1);
    assert_eq!(e.status().state, RecorderState::Idle);
    assert!(h.errors().is_empty());

    // The remembered stop does not leak into the next recording: an
    // interruption there restarts as usual. The stop hook lets it through.
    gate.open();
    e.start_recording().unwrap();
    h.session()
        .fail_with(StopReason::DeviceLost, "the graphics device was reset");
    wait_state(&e, RecorderState::Resuming);
    h.fake.awake_for(2);
    wait_state(&e, RecorderState::Recording);
    gate.open();
    e.stop_recording().unwrap();

    // A second stop while the user's own stop is sealing is still busy.
    e.start_recording().unwrap();
    let stopper = {
        let e = e.clone();
        thread::spawn(move || e.stop_recording())
    };
    wait_state(&e, RecorderState::Stopping);
    assert!(matches!(e.stop_recording(), Err(EngineFailure::Busy(_))));
    gate.open();
    stopper.join().unwrap().unwrap();
}

#[test]
fn a_tray_stop_wins_while_the_monitor_is_sealing_an_interruption() {
    let h = Harness::new();
    let (gate, stop) = Gate::new();
    let e = h.hooked_engine(Hooks {
        stop,
        ..Hooks::default()
    });
    e.start_recording().unwrap();
    h.session()
        .fail_with(StopReason::DisplayLost, "the monitor is gone");
    // The monitor is inside the recorder's stop, sealing. The tray still
    // offered "Stop recording" when it was clicked.
    gate.wait_entered();
    assert_eq!(e.status().state, RecorderState::Stopping);
    tray_click(&*e, &h.gate, TrayMenu::Stop).unwrap();
    gate.open();
    wait_state(&e, RecorderState::Idle);
    let st = e.status();
    assert!(st.resuming.is_none() && st.last_error.is_none(), "{st:?}");
    // Nothing restarts, however long it is given.
    h.fake.awake_for(60);
    e.tick_now();
    thread::sleep(TICK * 3);
    assert_eq!(h.fake.starts(), 1);
    assert_eq!(e.status().state, RecorderState::Idle);
    assert!(h.errors().is_empty());

    // A click while the user's own stop is being saved is no error, and
    // starts nothing.
    e.start_recording().unwrap();
    let stopper = {
        let e = e.clone();
        thread::spawn(move || e.stop_recording())
    };
    wait_state(&e, RecorderState::Stopping);
    tray_click(&*e, &h.gate, TrayMenu::Stop).unwrap();
    assert_eq!(e.status().state, RecorderState::Stopping);
    gate.open();
    stopper.join().unwrap().unwrap();
    assert_eq!(e.status().state, RecorderState::Idle);
    assert_eq!(h.fake.starts(), 2);
    assert!(h.errors().is_empty());
}

#[test]
fn sleeping_and_resuming_never_uses_up_the_restart_budget() {
    let h = Harness::new();
    let e = h.engine();
    e.start_recording().unwrap();
    // The lid is closed and opened eight times in a few minutes.
    for restart in 1..=8u32 {
        h.session()
            .fail_with(StopReason::Suspend, "the system is suspending");
        wait_state(&e, RecorderState::Resuming);
        h.fake.asleep_for(20);
        h.fake.awake_for(1);
        e.tick_now();
        h.fake.awake_for(3);
        wait_state(&e, RecorderState::Recording);
        assert_eq!(h.fake.starts(), 1 + restart);
    }
    assert!(h.errors().is_empty());
    // The budget is untouched: five failures of another kind still
    // restart, the sixth does not.
    for _ in 0..5 {
        h.session()
            .fail_with(StopReason::DeviceLost, "the graphics device was reset");
        wait_state(&e, RecorderState::Resuming);
        h.fake.awake_for(2);
        wait_state(&e, RecorderState::Recording);
    }
    h.session()
        .fail_with(StopReason::DeviceLost, "the graphics device was reset");
    wait_state(&e, RecorderState::Idle);
    wait_for("the error event", || !h.errors().is_empty());
    assert_eq!(h.errors()[0].code, "restart_budget_exhausted");

    // A day asleep does not hand the budget back: it counts awake time.
    e.start_recording().unwrap();
    h.fake.asleep_for(86_400);
    h.fake.awake_for(5);
    h.session()
        .fail_with(StopReason::DeviceLost, "the graphics device was reset");
    wait_state(&e, RecorderState::Idle);
    wait_for("the second error event", || h.errors().len() == 2);
    // Ten minutes awake do.
    e.start_recording().unwrap();
    h.fake.awake_for(600);
    h.session()
        .fail_with(StopReason::DeviceLost, "the graphics device was reset");
    wait_state(&e, RecorderState::Resuming);
    e.stop_recording().unwrap();
}

#[test]
fn a_sleep_noticed_after_resume_restarts_soon_and_is_not_charged() {
    let h = Harness::new();
    let e = h.engine();
    e.start_recording().unwrap();
    // The lid is closed and opened eight times in a few awake minutes.
    // Each time the recorder only finds out after the machine is back:
    // by then the clocks run together again and show no sleep.
    for restart in 1..=8u32 {
        h.fake.asleep_for(600);
        h.session().fail_after_sleeping(600);
        wait_state(&e, RecorderState::Resuming);
        // Still settling: nothing starts in the first seconds.
        h.fake.awake_for(2);
        e.tick_now();
        thread::sleep(TICK * 2);
        assert_eq!(h.fake.starts(), restart);
        // Back for three seconds: the new session starts. It does not
        // wait the twenty seconds of a suspend that never happened.
        h.fake.awake_for(1);
        wait_state(&e, RecorderState::Recording);
        assert_eq!(h.fake.starts(), 1 + restart);
    }
    assert!(h.errors().is_empty());
    // The budget is untouched: five failures of another kind still
    // restart.
    for _ in 0..5 {
        h.session()
            .fail_with(StopReason::DeviceLost, "the graphics device was reset");
        wait_state(&e, RecorderState::Resuming);
        h.fake.awake_for(2);
        wait_state(&e, RecorderState::Recording);
    }
    assert!(h.errors().is_empty());
    e.stop_recording().unwrap();
}

#[test]
fn a_machine_that_sleeps_during_the_seal_is_seen_to_have_slept() {
    let h = Harness::new();
    // The suspend is announced, the monitor begins to seal, and the
    // machine is asleep before the seal returns: the recorder's stop
    // comes back an hour later, after the resume.
    let fake = h.fake.clone();
    let e = h.hooked_engine(Hooks {
        stop: Box::new(move || {
            fake.asleep_for(3600);
            fake.awake_for(1);
        }),
        ..Hooks::default()
    });
    e.start_recording().unwrap();
    for restart in 1..=8u32 {
        h.session()
            .fail_with(StopReason::Suspend, "the system is suspending");
        wait_state(&e, RecorderState::Resuming);
        // No sleep from here on: only the reading from before the seal
        // can show it.
        h.fake.awake_for(1);
        e.tick_now();
        h.fake.awake_for(3);
        wait_state(&e, RecorderState::Recording);
        assert_eq!(h.fake.starts(), 1 + restart);
    }
    assert!(h.errors().is_empty());
    assert_eq!(lock(&e.inner.rec).budget.used(), 0);
    e.stop_recording().unwrap();
}

#[test]
fn a_suspend_notice_without_sleep_counts_against_the_budget() {
    let h = Harness::new();
    let e = h.engine();
    e.start_recording().unwrap();
    // The system keeps announcing a suspend that never happens.
    for restart in 1..=5u32 {
        h.session()
            .fail_with(StopReason::Suspend, "the system is suspending");
        wait_state(&e, RecorderState::Resuming);
        h.fake.awake_for(20);
        wait_state(&e, RecorderState::Recording);
        assert_eq!(h.fake.starts(), 1 + restart);
    }
    h.session()
        .fail_with(StopReason::Suspend, "the system is suspending");
    wait_state(&e, RecorderState::Resuming);
    h.fake.awake_for(20);
    wait_state(&e, RecorderState::Idle);
    wait_for("the error event", || !h.errors().is_empty());
    assert_eq!(h.fake.starts(), 6);
    let errors = h.errors();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].code, "restart_budget_exhausted");
    let st = e.status();
    assert_eq!(st.last_error.as_deref(), Some(errors[0].message.as_str()));
    assert!(st.resuming.is_none());
}

/* ------------------------------------------------------------------ */
/* Automatic restarts and the exit gate                                */
/* ------------------------------------------------------------------ */

#[test]
fn a_recording_sealed_for_an_install_goes_on_when_the_install_is_given_up() {
    let h = Harness::new();
    let e = Arc::new(h.engine());
    let seal = |e: &Arc<RealEngine>| seal_before_install(e, Duration::from_secs(20));
    let recording = Sealed {
        idle: true,
        ended_recording: true,
    };

    // A recording got in between the installer's check and the gate
    // closing. The seal ends it.
    e.start_recording().unwrap();
    let first = h.session().id;
    h.gate.begin_install().unwrap();
    assert!(h.gate.wait_for_starts(Duration::from_secs(5)));
    let sealed = seal(&e);
    assert_eq!(sealed, recording);
    assert_eq!(e.status().state, RecorderState::Idle);
    // While the install is under way nothing starts, also not this.
    assert!(matches!(
        resume_after_install(&*e, &h.gate, sealed),
        Ok(false)
    ));
    assert_eq!(h.fake.starts(), 1);
    // The channel withdraws the update: the install is given up, and the
    // recording goes on in a new session.
    h.gate.end_install();
    assert!(matches!(
        resume_after_install(&*e, &h.gate, sealed),
        Ok(true)
    ));
    assert_eq!(e.status().state, RecorderState::Recording);
    assert_eq!(h.fake.starts(), 2);
    assert_ne!(h.session().id, first);
    assert!(h.gate.wait_for_starts(Duration::ZERO));

    // The same for a restart that was pending and held at the gate: the
    // seal cancels it, the give-up starts a recording in its place.
    h.session()
        .fail_with(StopReason::DisplayLost, "the monitor is gone");
    wait_state(&e, RecorderState::Resuming);
    h.gate.begin_install().unwrap();
    h.fake.awake_for(60);
    e.tick_now();
    thread::sleep(TICK * 3);
    assert_eq!(h.fake.starts(), 2, "held while the update is installed");
    let sealed = seal(&e);
    assert_eq!(sealed, recording);
    assert!(lock(&e.inner.rec).pending.is_none());
    h.gate.end_install();
    assert!(matches!(
        resume_after_install(&*e, &h.gate, sealed),
        Ok(true)
    ));
    assert_eq!(e.status().state, RecorderState::Recording);
    assert_eq!(h.fake.starts(), 3);
    e.stop_recording().unwrap();

    // Nothing was recording: giving up starts nothing.
    h.gate.begin_install().unwrap();
    let sealed = seal(&e);
    assert_eq!(
        sealed,
        Sealed {
            idle: true,
            ended_recording: false
        }
    );
    h.gate.end_install();
    assert!(matches!(
        resume_after_install(&*e, &h.gate, sealed),
        Ok(false)
    ));
    assert_eq!(e.status().state, RecorderState::Idle);

    // Quit was clicked while the install ran: the recording stays ended.
    e.start_recording().unwrap();
    h.gate.begin_install().unwrap();
    let sealed = seal(&e);
    assert_eq!(sealed, recording);
    assert!(h.gate.begin_quit());
    h.gate.end_install();
    assert!(matches!(
        resume_after_install(&*e, &h.gate, sealed),
        Ok(false)
    ));
    assert_eq!(e.status().state, RecorderState::Idle);
    assert_eq!(h.fake.starts(), 4);
    assert!(h.errors().is_empty());
}

#[test]
fn a_given_up_install_does_not_resume_a_recording_the_user_stopped() {
    let h = Harness::new();
    let (gate, stop) = Gate::new();
    let e = h.hooked_engine(Hooks {
        stop,
        ..Hooks::default()
    });
    e.start_recording().unwrap();
    // The user stops; the last segment is still being saved when the
    // install begins to seal.
    let stopper = {
        let e = e.clone();
        thread::spawn(move || e.stop_recording())
    };
    wait_state(&e, RecorderState::Stopping);
    h.gate.begin_install().unwrap();
    let sealer = {
        let e = e.clone();
        thread::spawn(move || seal_before_install(&e, Duration::from_secs(20)))
    };
    thread::sleep(Duration::from_millis(150));
    gate.open();
    stopper.join().unwrap().unwrap();
    let sealed = sealer.join().unwrap();
    assert_eq!(
        sealed,
        Sealed {
            idle: true,
            ended_recording: false
        }
    );
    // The install is given up: what the user stopped stays stopped.
    h.gate.end_install();
    assert!(matches!(
        resume_after_install(&*e, &h.gate, sealed),
        Ok(false)
    ));
    assert_eq!(e.status().state, RecorderState::Idle);
    assert_eq!(h.fake.starts(), 1);
    assert!(h.errors().is_empty());
}

#[test]
fn a_resume_that_is_refused_with_nothing_recording_is_reported() {
    let h = Harness::new();
    let e = h.engine();
    let sealed = Sealed {
        idle: true,
        ended_recording: true,
    };
    // While the install ran, the data folder was changed: recording waits
    // for a restart of the app. The engine refuses the start as busy, and
    // nothing records.
    let mut s = e.settings();
    s.data_dir = h.sibling("elsewhere").to_string_lossy().into_owned();
    e.save_settings(s, false).unwrap();
    match resume_after_install(&e, &h.gate, sealed) {
        Err(EngineFailure::Busy(m)) => assert!(m.contains("Restart segcap"), "{m}"),
        other => panic!("expected the refusal to be reported, got {other:?}"),
    }
    assert_eq!(e.status().state, RecorderState::Idle);
    assert_eq!(h.fake.starts(), 0);
    assert!(h.gate.wait_for_starts(Duration::ZERO));
}

#[test]
fn a_pending_restart_does_not_start_once_the_gate_is_closed() {
    let h = Harness::new();
    let e = h.engine();
    e.start_recording().unwrap();
    h.session()
        .fail_with(StopReason::Suspend, "the system is suspending");
    wait_state(&e, RecorderState::Resuming);

    // An update is being installed when the machine comes back: the
    // restart is held, however long its moment has passed.
    h.gate.begin_install().unwrap();
    h.fake.asleep_for(3600);
    h.fake.awake_for(1);
    e.tick_now();
    h.fake.awake_for(60);
    e.tick_now();
    thread::sleep(TICK * 3);
    assert_eq!(h.fake.starts(), 1);
    let st = e.status();
    assert_eq!(st.state, RecorderState::Resuming);
    assert!(st.last_error.is_none() && h.errors().is_empty());
    // The install is given up before its seal (nothing was ready to
    // install after all): the restart goes ahead.
    h.gate.end_install();
    wait_state(&e, RecorderState::Recording);
    assert_eq!(h.fake.starts(), 2);

    // The app quits while the next restart is pending: it is cancelled
    // and nothing starts, without an error.
    h.session()
        .fail_with(StopReason::DisplayLost, "the monitor is gone");
    wait_state(&e, RecorderState::Resuming);
    assert!(h.gate.begin_quit());
    h.fake.awake_for(60);
    wait_state(&e, RecorderState::Idle);
    thread::sleep(TICK * 3);
    assert_eq!(h.fake.starts(), 2);
    let st = e.status();
    assert!(st.resuming.is_none() && st.last_error.is_none(), "{st:?}");
    assert!(h.errors().is_empty());
    assert!(lock(&e.inner.rec).pending.is_none());
    assert!(h.gate.wait_for_starts(Duration::ZERO));
    assert_eq!(e.recent_sessions()[0].state, SessionState::Stopped);
}

#[test]
fn an_interruption_while_quitting_leaves_nothing_pending() {
    let h = Harness::new();
    let e = h.engine();
    e.start_recording().unwrap();
    assert!(h.gate.begin_quit());
    h.session()
        .fail_with(StopReason::Suspend, "the system is suspending");
    wait_state(&e, RecorderState::Idle);
    assert!(lock(&e.inner.rec).pending.is_none());
    h.fake.asleep_for(3600);
    h.fake.awake_for(60);
    e.tick_now();
    assert_eq!(h.fake.starts(), 1);
    assert!(e.status().last_error.is_none() && h.errors().is_empty());
    assert_eq!(e.recent_sessions()[0].state, SessionState::Stopped);
}

#[test]
fn quitting_during_a_pending_restart_seals_and_exits() {
    let h = Harness::new();
    let e = Arc::new(h.engine());
    e.start_recording().unwrap();
    h.session().seal();
    h.session()
        .fail_with(StopReason::Suspend, "the system is suspending");
    wait_state(&e, RecorderState::Resuming);
    // What the app does on Quit.
    assert!(h.gate.begin_quit());
    assert!(h.gate.wait_for_starts(Duration::from_secs(20)));
    assert!(seal_before_quit(&e, Duration::from_secs(20)));
    assert_eq!(e.status().state, RecorderState::Idle);
    h.fake.asleep_for(3600);
    h.fake.awake_for(60);
    e.tick_now();
    assert_eq!(h.fake.starts(), 1);
    let sessions = e.recent_sessions();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].state, SessionState::Stopped);
    assert_eq!(sessions[0].segments, 2);
    assert!(h.errors().is_empty());
}

#[test]
fn the_gate_closing_while_a_restart_is_starting_seals_what_it_started() {
    for install in [false, true] {
        let h = Harness::new();
        let (gate, start) = Gate::new();
        let e = h.hooked_engine(Hooks {
            start,
            ..Hooks::default()
        });
        gate.open();
        e.start_recording().unwrap();
        let first = h.session().id;
        h.session()
            .fail_with(StopReason::DeviceLost, "the graphics device was reset");
        wait_state(&e, RecorderState::Resuming);
        h.fake.awake_for(2);
        // The monitor is inside the recorder's start now.
        wait_for("the restart to begin", || {
            gate.entered.load(Ordering::SeqCst) == 2
        });
        // Quit, or "Install and restart": the gate closes, and whoever
        // closed it waits for the start inside before sealing.
        if install {
            h.gate.begin_install().unwrap();
        } else {
            assert!(h.gate.begin_quit());
        }
        assert!(!h.gate.wait_for_starts(Duration::from_millis(100)));
        let closer = {
            let e = e.clone();
            let exit = h.gate.clone();
            thread::spawn(move || {
                exit.wait_for_starts(Duration::from_secs(20))
                    && seal_before_quit(&e, Duration::from_secs(20))
            })
        };
        thread::sleep(Duration::from_millis(150));
        assert!(!closer.is_finished());
        gate.open();
        assert!(closer.join().unwrap(), "install: {install}");

        // The session the restart started exists, is sealed, and nothing
        // records.
        assert_eq!(e.status().state, RecorderState::Idle);
        assert_eq!(h.fake.starts(), 2);
        let second = h.session().id;
        assert_ne!(second, first);
        let sessions = e.recent_sessions();
        assert_eq!(sessions.len(), 2);
        assert!(sessions.iter().all(|s| s.state == SessionState::Stopped));
        assert!(lock(&e.inner.rec).active.is_none());
        assert!(lock(&e.inner.rec).pending.is_none());
        let st = e.status();
        assert!(st.last_error.is_none(), "{:?}", st.last_error);
        assert!(h.errors().is_empty());
        // And nothing starts afterwards while the gate stays closed.
        h.fake.awake_for(600);
        thread::sleep(TICK * 3);
        assert_eq!(h.fake.starts(), 2);
        assert_eq!(e.status().state, RecorderState::Idle);
    }
}

#[test]
fn an_update_is_not_installed_while_a_restart_is_pending_or_starting() {
    use crate::update::install_blocker;
    let h = Harness::new();
    let (gate, start) = Gate::new();
    let e = h.hooked_engine(Hooks {
        start,
        ..Hooks::default()
    });
    assert_eq!(install_blocker(e.status().state), None);
    gate.open();
    e.start_recording().unwrap();
    assert!(install_blocker(e.status().state).is_some());
    h.session()
        .fail_with(StopReason::Suspend, "the system is suspending");
    wait_state(&e, RecorderState::Resuming);
    // Pending: the install is deferred, and says what to do.
    let why = install_blocker(e.status().state).expect("deferred while resuming");
    assert!(why.contains("about to restart"), "{why}");
    assert!(why.contains("Stop recording"), "{why}");
    // Starting: still deferred.
    h.fake.asleep_for(600);
    h.fake.awake_for(1);
    e.tick_now();
    h.fake.awake_for(3);
    wait_for("the restart to begin", || {
        gate.entered.load(Ordering::SeqCst) == 2
    });
    assert_eq!(e.status().state, RecorderState::Resuming);
    assert!(install_blocker(e.status().state).is_some());
    gate.open();
    wait_state(&e, RecorderState::Recording);
    assert!(install_blocker(e.status().state).is_some());
    // Only once the user has stopped is the update installable.
    e.stop_recording().unwrap();
    assert_eq!(install_blocker(e.status().state), None);
}

#[test]
fn a_failure_that_a_restart_would_repeat_is_an_error_and_nothing_restarts() {
    let h = Harness::new();
    let e = h.engine();
    for (reason, text) in [
        (StopReason::Error, "encoder: device removed"),
        (StopReason::WriteError, "the disk is full"),
        (
            StopReason::SegmenterStall,
            "the disk accepted nothing for 30 s",
        ),
    ] {
        e.start_recording().unwrap();
        let starts = h.fake.starts();
        h.session().fail_with(reason, text);
        wait_state(&e, RecorderState::Idle);
        let st = e.status();
        let shown = st.last_error.expect("the failure in status");
        assert!(shown.contains(text), "{shown}");
        assert!(shown.starts_with("Recording stopped because of an error"));
        assert!(st.resuming.is_none());
        h.fake.awake_for(700);
        e.tick_now();
        assert_eq!(h.fake.starts(), starts, "{reason}");
        assert_eq!(e.status().state, RecorderState::Idle);
    }
    wait_for("the error events", || h.errors().len() == 3);
    assert!(h.errors().iter().all(|e| e.code == "recorder_failed"));
}

#[test]
fn a_restart_that_cannot_start_is_retried_with_a_pause_then_given_up() {
    let h = Harness::new();
    let e = h.engine();
    e.start_recording().unwrap();
    h.session()
        .fail_with(StopReason::DisplayLost, "the monitor is gone");
    wait_state(&e, RecorderState::Resuming);

    // The display is not back yet: the attempt fails, the restart stays.
    *h.fake.refuse.lock().unwrap() = Some("no monitor is attached".into());
    h.fake.awake_for(2);
    wait_for("the first attempt", || h.fake.starts() == 2);
    e.tick_now();
    let st = e.status();
    assert_eq!(st.state, RecorderState::Resuming);
    assert!(st.last_error.is_none() && h.errors().is_empty());
    // Not hammered: the next attempt comes two seconds later.
    h.fake.awake_for(1);
    e.tick_now();
    assert_eq!(h.fake.starts(), 2);
    h.fake.awake_for(1);
    wait_for("the second attempt", || h.fake.starts() == 3);
    // The display comes back.
    *h.fake.refuse.lock().unwrap() = None;
    h.fake.awake_for(4);
    wait_state(&e, RecorderState::Recording);
    assert_eq!(h.fake.starts(), 4);

    // Next time it never comes back: after ten minutes of trying the
    // engine says so and stops trying.
    h.session()
        .fail_with(StopReason::DisplayLost, "the monitor is gone");
    wait_state(&e, RecorderState::Resuming);
    *h.fake.refuse.lock().unwrap() = Some("no monitor is attached".into());
    h.fake.awake_for(2);
    wait_for("an attempt", || h.fake.starts() == 5);
    h.fake.awake_for(600);
    wait_state(&e, RecorderState::Idle);
    wait_for("the error event", || !h.errors().is_empty());
    let shown = e.status().last_error.expect("the reason in status");
    assert!(
        shown.starts_with("Recording could not resume after the recorded display was disconnected"),
        "{shown}"
    );
    assert!(shown.contains("no monitor is attached"), "{shown}");
    assert_eq!(h.errors()[0].code, "restart_failed");
    let starts = h.fake.starts();
    h.fake.awake_for(600);
    e.tick_now();
    assert_eq!(h.fake.starts(), starts);
}

#[test]
fn status_shows_the_frame_rate_in_effect_and_the_recorder_notices() {
    let h = Harness::new();
    let e = h.engine();
    assert_eq!(e.status().fps, 30);
    // The software encoder limit halves the rate for this session.
    *h.fake.effective_fps.lock().unwrap() = Some(15);
    e.start_recording().unwrap();
    assert_eq!(e.settings().fps, 30);
    assert_eq!(e.status().fps, 15);
    assert!(e.status().notices.is_empty());
    let notice = "software encoder: recording at 15 fps instead of 30";
    h.session().notices.lock().unwrap().push(notice.into());
    e.tick_now();
    assert_eq!(e.status().notices, [notice]);
    assert!(e.status().last_error.is_none());
    e.stop_recording().unwrap();
    let st = e.status();
    assert!(st.notices.is_empty());
    assert_eq!(st.fps, 30);
}

#[test]
fn a_pause_during_start_followed_by_a_resume_ends_with_logging_on() {
    let h = Harness::new();
    let (before, start) = Gate::new();
    let (after, live) = Gate::new();
    *h.fake.after_live.lock().unwrap() = Some(live);
    let e = h.hooked_engine(Hooks {
        start,
        ..Hooks::default()
    });
    let starter = {
        let e = e.clone();
        thread::spawn(move || e.start_recording())
    };
    // Paused while the recorder is starting: the pipeline goes live paused.
    before.wait_entered();
    e.set_input_logging(false).unwrap();
    before.open();
    after.wait_entered();
    assert_eq!(*h.fake.paused_when_live.lock().unwrap(), Some(true));
    // Resumed before the engine has the recorder: there is nobody to tell
    // yet, and the choice is back to what the recorder was configured with.
    e.set_input_logging(true).unwrap();
    after.open();
    starter.join().unwrap().unwrap();

    // The recorder was told the choice in force when it went live.
    assert!(e.status().input_logging);
    assert_eq!(
        h.session().input_logging.lock().unwrap().last(),
        Some(&true)
    );
    e.stop_recording().unwrap();
}

#[test]
fn enrolling_with_the_first_server_again_before_the_restart_goes_back_to_its_folder() {
    let h = Harness::new();
    let first = fake_server("sct_first_server_token_0123456789");
    let second = fake_server("sct_second_server_token_012345678");
    let (e, id) = engine_with_a_backlog(&h, &first);
    e.enroll(&second, "good-key-123", true).unwrap();
    assert_eq!(PathBuf::from(e.settings().data_dir), h.sibling("data-2"));
    assert!(e.status().restart_required.is_some());
    assert!(lock(&e.inner.pending_leave).is_some());
    assert_eq!(abandon_events(&e, id).len(), 1);

    // A change of mind before restarting: no confirmation is needed, since
    // nothing is left behind any more, and no third folder appears.
    e.enroll(&first, "good-key-123", false).unwrap();
    let s = e.settings();
    assert_eq!(s.server_url, first);
    assert_eq!(PathBuf::from(&s.data_dir), h.data_dir());
    assert!(!h.sibling("data-3").exists());
    assert!(lock(&e.inner.pending_leave).is_none());
    let st = e.status();
    assert!(st.restart_required.is_none(), "{:?}", st.restart_required);
    assert!(st.last_error.is_none(), "{:?}", st.last_error);
    // The backlog uploads again, to the server it was recorded for.
    assert!(st.enrolled);
    assert_eq!(lock(&e.inner.uploader).as_ref().unwrap().server, first);
    assert_eq!(pending(&e), 2);
    let core = e.inner.core.as_ref().unwrap();
    let resumed = core
        .reads
        .events(id)
        .unwrap()
        .into_iter()
        .filter(|(_, kind, _)| kind == "backlog_resumed")
        .count();
    assert_eq!(resumed, 1);
    // Recording continues in the same folder without a restart.
    e.start_recording().unwrap();
    e.stop_recording().unwrap();
    h.close(e);

    // And the restart finds everything in place.
    let e = h.engine();
    assert_eq!(e.inner.core.as_ref().unwrap().data_dir, h.data_dir());
    let st = e.status();
    assert!(st.enrolled && st.last_error.is_none());
    h.close(e);
}

/* ------------------------------------------------------------------ */
/* Priority of the upload threads                                      */
/* ------------------------------------------------------------------ */

/// Records which threads were lowered and raised again.
#[derive(Default)]
struct PriorityHost {
    lowered: Mutex<Vec<std::thread::ThreadId>>,
}

impl Host for PriorityHost {
    fn free_space(&self, _dir: &Path) -> Option<u64> {
        None
    }
    fn set_autostart(&self, _wanted: bool) -> Result<(), String> {
        Ok(())
    }
    fn background_thread(&self) {
        self.lowered
            .lock()
            .unwrap()
            .push(std::thread::current().id());
    }
}

#[test]
fn upload_workers_run_low_and_the_threads_that_call_the_journal_do_not() {
    let host = Arc::new(PriorityHost::default());
    let runtime = upload_runtime(host.clone()).unwrap();
    // A worker, the kind of thread that sends HTTP requests.
    let worker = runtime.block_on(async {
        tokio::spawn(async { std::thread::current().id() })
            .await
            .unwrap()
    });
    // A blocking thread, the kind the uploader runs journal calls on.
    let blocking = runtime.block_on(async {
        tokio::task::spawn_blocking(|| std::thread::current().id())
            .await
            .unwrap()
    });
    // A worker is lowered the first time it goes idle, which it does
    // after the task above if not before.
    let deadline = Instant::now() + Duration::from_secs(10);
    while !host.lowered.lock().unwrap().contains(&worker) {
        assert!(Instant::now() < deadline, "the worker was never lowered");
        thread::sleep(Duration::from_millis(5));
    }
    // Many parks, one lowering each.
    for _ in 0..20 {
        runtime.block_on(async { tokio::spawn(async {}).await.unwrap() });
    }
    thread::sleep(Duration::from_millis(50));
    let lowered = host.lowered.lock().unwrap().clone();
    assert!(
        !lowered.contains(&blocking),
        "a blocking thread was lowered"
    );
    let mut distinct = lowered.clone();
    distinct.sort_by_key(|id| format!("{id:?}"));
    distinct.dedup();
    assert_eq!(distinct.len(), lowered.len(), "lowered twice: {lowered:?}");
    assert!(lowered.len() <= 2, "only the two workers: {lowered:?}");
}
