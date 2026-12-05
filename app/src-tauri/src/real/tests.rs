//! RealEngine tests that run on any platform: the recorder is a fake that
//! writes real journal rows and segment files, everything else is the real
//! thing (settings and enrollment files, token store, recovery, uploader).

use super::*;
use crate::store::{FileTokenStore, SETTINGS_FILE};
use segcap_core::fsutil::sha256_file;
use segcap_core::model::{
    events_file_name, segment_file_name, SegmentInfo, SessionMeta, SessionState, VideoCodec,
};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::AtomicU32;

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
    input_logging: Mutex<Vec<bool>>,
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
        *self.error.lock().unwrap() = Some(error.into());
        self.failed.store(true, Ordering::SeqCst);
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
            ..RecorderStats::default()
        }
    }
    fn is_failed(&self) -> bool {
        self.0.failed.load(Ordering::SeqCst)
    }
    fn set_input_logging(&self, enabled: bool) {
        self.0.input_logging.lock().unwrap().push(enabled);
    }
    fn stop(self: Box<Self>) -> anyhow::Result<Option<String>> {
        let s = &self.0;
        let last = *s.next.lock().unwrap();
        let sealed = s.write_and_seal(last);
        s.journal
            .set_session_state(s.id, SessionState::Stopped)
            .unwrap();
        if let Some(cb) = s.on_sealed.lock().unwrap().as_ref() {
            cb(sealed);
        }
        Ok(s.error.lock().unwrap().clone())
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
}

#[derive(Default)]
struct FakeState {
    starts: AtomicU32,
    refuse: Mutex<Option<String>>,
    session: Mutex<Option<Arc<FakeSession>>>,
    config: Mutex<Option<SeenConfig>>,
}

struct FakeBackend(Arc<FakeState>);

impl RecorderBackend for FakeBackend {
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
        });
        let id = SessionId::new();
        let dir = cfg.data_dir.join("sessions").join(id.to_string());
        std::fs::create_dir_all(&dir)?;
        cfg.journal.create_session(&meta(id, cfg.fps), &dir)?;
        let session = Arc::new(FakeSession {
            journal: cfg.journal,
            id,
            dir,
            next: Mutex::new(0),
            on_sealed: Mutex::new(cfg.on_sealed),
            failed: AtomicBool::new(false),
            error: Mutex::new(None),
            input_logging: Mutex::new(Vec::new()),
        });
        session.begin(0);
        *self.0.session.lock().unwrap() = Some(session.clone());
        Ok(Box::new(FakeRecorder(session)))
    }
}

/* ------------------------------------------------------------------ */
/* Harness                                                             */
/* ------------------------------------------------------------------ */

struct Harness {
    dir: tempfile::TempDir,
    fake: Arc<FakeState>,
    events: Arc<Mutex<Vec<EngineEvent>>>,
}

impl Harness {
    fn new() -> Self {
        let h = Self {
            dir: tempfile::tempdir().unwrap(),
            fake: Arc::new(FakeState::default()),
            events: Arc::new(Mutex::new(Vec::new())),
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
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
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
            input_logging: Mutex::new(Vec::new()),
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
    let saved = e.save_settings(s).unwrap();
    assert_eq!(saved.server_url, "");
    assert_eq!((saved.fps, saved.segment_seconds), (24, 6));

    let mut bad = e.settings();
    bad.fps = 31;
    assert!(matches!(
        e.save_settings(bad),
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
    e.save_settings(s).unwrap();
    assert_eq!(
        *h.session().input_logging.lock().unwrap(),
        [true, false, true]
    );
    e.stop_recording().unwrap();

    // With nothing recording the choice is still stored.
    e.set_input_logging(false).unwrap();
    assert!(!e.settings().input_logging);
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
                e.enroll(bad, "good-key-123"),
                Err(EngineFailure::Invalid(_))
            ),
            "{bad} should be refused"
        );
    }
    assert!(matches!(
        e.enroll(&server, "  "),
        Err(EngineFailure::Invalid(_))
    ));
    // A wrong key is the user's to fix; nothing is stored.
    match e.enroll(&server, "wrong-key-123") {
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
        e.enroll(&dead, "good-key-123"),
        Err(EngineFailure::Network(_))
    ));

    let enrolled = e.enroll(&format!(" {server}/ "), "good-key-123").unwrap();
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
    assert_eq!(e.save_settings(s).unwrap().fps, 60);
}
