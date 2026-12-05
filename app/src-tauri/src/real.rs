//! The production engine: records with `segcap-capture`, keeps the journal
//! and crash recovery of `segcap-core`, uploads with `segcap-uploader`.
//!
//! Life cycle:
//!
//! 1. [`RealEngine::new`] loads settings, takes the data directory's
//!    instance locks for as long as the app runs, opens the journal, runs
//!    crash recovery and, when the device is enrolled, starts the uploader
//!    on a tokio runtime the engine owns. None of this panics: if the data
//!    directory cannot be used, every recording action fails with the reason
//!    and `Status::last_error` shows it.
//! 2. A recording is one [`ActiveRecorder`]. Starting and stopping block the
//!    calling thread (the app layer calls them from its blocking pool, never
//!    from the main thread) while `Status::state` reads `starting` or
//!    `stopping`.
//! 3. A background thread ticks twice a second: it notices a recorder that
//!    failed on its own, seals what was recorded and returns to idle; it
//!    refreshes the segment strip from the journal and passes host metrics
//!    to the uploader.
//!
//! The recorder sits behind [`RecorderBackend`] so the engine's logic is
//! tested on any platform with a fake that seals real journal rows.

use crate::engine::{
    normalize_server_url, now_rfc3339, repair_settings, validate_settings, BacklogAtRisk,
    CaptureMethod, EncoderPreference, Engine, EngineError, EngineEvent, EngineFailure,
    EngineResult, Enrollment, EventSink, RecentSession, RecorderState, RecoveryReport,
    SegmentSealed, SegmentTile, Settings, Status,
};
use crate::store::{self, TokenStore};
use segcap_capture::{Recorder, RecorderConfig, RecorderHandle, RecorderStats};
use segcap_core::instance::{InstanceLock, InstanceLockError};
use segcap_core::journal::{Journal, SegmentRow, JOURNAL_FILE_NAME};
use segcap_core::model::{SegmentIndex, SegmentState, SessionId, HNS_PER_SEC};
use segcap_core::segmenter::SealedSegment;
use segcap_uploader::{
    ApiError, CancellationToken, HostMetrics, Uploader, UploaderConfig, UploaderHandle,
};
use std::collections::BTreeSet;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, MutexGuard, Weak};
use std::thread;
use std::time::{Duration, Instant};

/// Tiles in the segment strip.
const STRIP: u32 = 12;
const TICK: Duration = Duration::from_millis(500);
/// How long quitting or re-enrolling waits for the uploader to wind down.
const UPLOADER_STOP_TIMEOUT: Duration = Duration::from_secs(5);
/// Ticks between recounts of the segments kept on this PC (no server).
const LOCAL_BACKLOG_EVERY: u32 = 20;

/* ------------------------------------------------------------------ */
/* Recorder boundary                                                   */
/* ------------------------------------------------------------------ */

/// A running recording.
pub trait ActiveRecorder: Send {
    fn session_id(&self) -> SessionId;
    /// Live counters. Samples process CPU since the previous call, so the
    /// engine calls it from one place only (its tick).
    fn stats(&self) -> RecorderStats;
    /// True once the pipeline hit an unrecoverable error.
    fn is_failed(&self) -> bool;
    fn set_input_logging(&self, enabled: bool);
    /// Seal the last segment and mark the session stopped. `Ok(Some(..))`
    /// carries the pipeline error that ended the recording early.
    fn stop(self: Box<Self>) -> anyhow::Result<Option<String>>;
}

/// Starts recordings. The production one is [`CaptureBackend`].
pub trait RecorderBackend: Send + Sync + 'static {
    fn start(&self, cfg: RecorderConfig) -> anyhow::Result<Box<dyn ActiveRecorder>>;
}

/// `segcap-capture`. On platforms other than Windows `start` fails with the
/// capture crate's "unsupported platform" error.
pub struct CaptureBackend;

impl RecorderBackend for CaptureBackend {
    fn start(&self, cfg: RecorderConfig) -> anyhow::Result<Box<dyn ActiveRecorder>> {
        Ok(Box::new(Recorder::start(cfg)?))
    }
}

impl ActiveRecorder for RecorderHandle {
    fn session_id(&self) -> SessionId {
        RecorderHandle::session_id(self)
    }
    fn stats(&self) -> RecorderStats {
        RecorderHandle::stats(self)
    }
    fn is_failed(&self) -> bool {
        RecorderHandle::is_failed(self)
    }
    fn set_input_logging(&self, enabled: bool) {
        RecorderHandle::set_input_logging(self, enabled)
    }
    fn stop(self: Box<Self>) -> anyhow::Result<Option<String>> {
        Ok(RecorderHandle::stop(*self)?.error)
    }
}

/// What a [`RealEngine`] is built from. Tests swap the pieces.
pub struct EngineParts {
    /// Holds `settings.json` and `enrollment.json`.
    pub config_dir: PathBuf,
    pub tokens: Box<dyn TokenStore>,
    pub recorder: Box<dyn RecorderBackend>,
}

impl EngineParts {
    /// The real thing: the user's config directory, the OS credential
    /// store and the capture pipeline.
    pub fn production() -> Self {
        let config_dir = store::default_config_dir();
        Self {
            tokens: store::default_token_store(&config_dir),
            config_dir,
            recorder: Box::new(CaptureBackend),
        }
    }
}

/* ------------------------------------------------------------------ */
/* State                                                               */
/* ------------------------------------------------------------------ */

/// The data directory, locked and open.
struct Core {
    data_dir: PathBuf,
    /// Handle given to the recorder and (as a template) to the uploader.
    journal: Journal,
    /// The engine's own connection, so status reads never wait on a write
    /// of the recorder.
    reads: Journal,
    _lock: InstanceLock,
    /// Keeps the thread that owns the capture crate's named mutex parked.
    _guard: mpsc::Sender<()>,
}

/// The session the strip shows: the one recording, or the last one.
struct SessionView {
    id: SessionId,
    started: Instant,
    fps: u32,
    /// Highest segment index known to exist.
    current: SegmentIndex,
    tiles: Vec<SegmentTile>,
    stats: RecorderStats,
    /// False once the recording stopped; the tiles still follow uploads.
    live: bool,
    /// Elapsed time frozen at stop.
    stopped_after: Option<Duration>,
}

struct Rec {
    state: RecorderState,
    active: Option<Box<dyn ActiveRecorder>>,
    view: Option<SessionView>,
    last_error: Option<String>,
}

struct UploaderRun {
    handle: UploaderHandle,
    cancel: CancellationToken,
    /// Resolves when the uploader task has ended.
    done: mpsc::Receiver<()>,
    /// Set if the upload loop itself gave up (it normally never returns).
    failed: Arc<Mutex<Option<String>>>,
}

struct Inner {
    sink: EventSink,
    config_dir: PathBuf,
    tokens: Box<dyn TokenStore>,
    backend: Box<dyn RecorderBackend>,
    settings: Mutex<Settings>,
    /// Serializes every "change the settings in memory, then write the
    /// file": two saves never interleave and the file always holds the
    /// latest in-memory settings. Taken before `settings` and `rec`, never
    /// while holding either.
    settings_io: Mutex<()>,
    enrollment: Mutex<Option<Enrollment>>,
    core: Option<Core>,
    /// Problems found at startup that the user should see.
    notice: Mutex<Option<String>>,
    rec: Mutex<Rec>,
    recovery: Mutex<Option<RecoveryReport>>,
    /// `None` only if the runtime could not be built, or after drop.
    runtime: Option<tokio::runtime::Runtime>,
    uploader: Mutex<Option<UploaderRun>>,
    /// Held while one uploader is replaced by another, so two enrollments
    /// never start two. `uploader` itself is only ever locked briefly.
    uploader_swap: Mutex<()>,
    /// Segments and bytes waiting on this PC, counted from the journal when
    /// no uploader runs.
    local_backlog: Mutex<(u32, u64)>,
    local_backlog_dirty: AtomicBool,
    shutdown: AtomicBool,
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(run) = lock(&self.uploader).take() {
            run.cancel.cancel();
        }
        // Never blocks and is safe on any thread, unlike dropping a runtime.
        if let Some(rt) = self.runtime.take() {
            rt.shutdown_background();
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

fn terminal(state: SegmentState) -> bool {
    matches!(state, SegmentState::Verified | SegmentState::Lost)
}

/// What a caught panic carried, for the error shown to the user.
fn panic_reason(payload: Box<dyn std::any::Any + Send>) -> String {
    let detail = payload
        .downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned());
    match detail {
        Some(d) if !d.is_empty() => format!("internal error ({d})"),
        _ => "internal error".into(),
    }
}

/// Keeps the recorder state from sticking at `starting` or `stopping`. Armed
/// right after the state is set; unless disarmed (the transition finished
/// and set the next state itself) dropping it returns to idle with
/// `message` as the last error. It covers every way out, an unwinding panic
/// included.
struct TransitionGuard<'a> {
    inner: &'a Inner,
    message: &'static str,
    armed: bool,
}

impl<'a> TransitionGuard<'a> {
    fn arm(inner: &'a Inner, message: &'static str) -> Self {
        Self {
            inner,
            message,
            armed: true,
        }
    }

    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for TransitionGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let leftover = {
            let mut rec = lock(&self.inner.rec);
            rec.state = RecorderState::Idle;
            rec.last_error = Some(self.message.to_string());
            if let Some(v) = rec.view.as_mut() {
                v.live = false;
                v.stopped_after.get_or_insert_with(|| v.started.elapsed());
            }
            rec.active.take()
        };
        // Outside the lock: dropping a recorder shuts its pipeline down.
        drop(leftover);
        self.inner.emit(EngineEvent::StateChanged);
    }
}

const START_INTERNAL_ERROR: &str = "Recording could not start: internal error";
const STOP_INTERNAL_ERROR: &str =
    "The recording could not be saved: internal error. Anything left unsealed is repaired the next time segcap starts.";

fn tile(row: &SegmentRow) -> SegmentTile {
    SegmentTile {
        index: row.index,
        state: row.state,
        recovered: row.info.as_ref().is_some_and(|i| i.recovered),
        duration_hns: row.info.as_ref().map_or(0, |i| i.duration_hns),
        size_bytes: row.info.as_ref().map_or(0, |i| i.size_bytes),
    }
}

/// The capture crate also guards a data directory with a named mutex
/// (`segcap-rec` takes it). Its guard is tied to the thread that created it,
/// so a parked thread owns it; dropping the returned sender releases it.
fn hold_instance_guard(data_dir: &Path) -> anyhow::Result<mpsc::Sender<()>> {
    let (ready_tx, ready_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let dir = data_dir.to_path_buf();
    thread::Builder::new()
        .name("segcap-instance".into())
        .spawn(move || {
            match segcap_capture::instance::InstanceGuard::acquire(&dir) {
                Ok(guard) => {
                    let _ = ready_tx.send(Ok(()));
                    // Returns when the engine drops its sender.
                    let _ = release_rx.recv();
                    drop(guard);
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                }
            }
        })?;
    ready_rx
        .recv()
        .map_err(|_| anyhow::anyhow!("the instance guard thread ended early"))??;
    Ok(release_tx)
}

/// The folder a `data_dir` setting names.
fn data_dir_of(raw: &str) -> PathBuf {
    let raw = raw.trim();
    if raw.is_empty() {
        crate::engine::default_data_dir()
    } else {
        PathBuf::from(raw)
    }
}

/// A backlog the user confirmed leaving behind.
struct Abandoned {
    backlog: BacklogAtRisk,
    /// The newest session with a segment in it; carries the journal event.
    session: SessionId,
    reason: &'static str,
    /// Where recording continues after the restart.
    new_folder: PathBuf,
}

fn segments(n: u32) -> String {
    if n == 1 {
        "1 segment".into()
    } else {
        format!("{n} segments")
    }
}

/// A folder next to `dir` that does not exist yet: `segcap-2`, `segcap-3`...
fn fresh_sibling(dir: &Path) -> PathBuf {
    let name = dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "segcap".into());
    (2u32..)
        .map(|n| dir.with_file_name(format!("{name}-{n}")))
        .find(|candidate| !candidate.exists())
        .unwrap_or_else(|| dir.with_file_name(format!("{name}-new")))
}

fn open_core(settings: &Settings) -> Result<Core, String> {
    let data_dir = data_dir_of(&settings.data_dir);
    let shown = data_dir.display().to_string();
    // Exclusive before recovery: two processes must never repair or write
    // the same journal.
    let lock = InstanceLock::acquire(&data_dir).map_err(|e| match e {
        InstanceLockError::Busy { .. } => format!(
            "Another segcap process is using the data folder {shown}. Close it, then start segcap again."
        ),
        InstanceLockError::Io(e) => format!("The data folder {shown} cannot be used: {e:#}."),
    })?;
    let guard = hold_instance_guard(&data_dir)
        .map_err(|e| format!("The data folder {shown} cannot be used: {e:#}."))?;
    let journal_path = data_dir.join(JOURNAL_FILE_NAME);
    let open = |r: anyhow::Result<Journal>| {
        r.map_err(|e| {
            format!(
                "The journal {} could not be opened: {e:#}.",
                journal_path.display()
            )
        })
    };
    let journal = open(Journal::open(&journal_path))?;
    let reads = open(journal.open_additional())?;
    Ok(Core {
        data_dir,
        journal,
        reads,
        _lock: lock,
        _guard: guard,
    })
}

/// Turns the core recovery report into what the banner shows, plus a
/// sentence about anything recovery could not finish.
fn summarize_recovery(
    reads: &Journal,
    report: &segcap_core::recovery::RecoveryReport,
) -> (Option<RecoveryReport>, Option<String>) {
    let mut sessions: BTreeSet<SessionId> = report.sessions_interrupted.iter().copied().collect();
    sessions.extend(report.segments_salvaged.iter().map(|s| s.0));
    sessions.extend(report.segments_lost.iter().map(|s| s.0));
    // Session ids are time-ordered: the banner links to the latest one.
    let banner = sessions.iter().next_back().map(|latest| {
        let kept = sessions
            .iter()
            .filter_map(|id| reads.segments(*id).ok())
            .flatten()
            .filter(|s| {
                s.state != SegmentState::Lost && !s.info.as_ref().is_some_and(|i| i.recovered)
            })
            .count();
        RecoveryReport {
            session_id: latest.to_string(),
            kept_segments: kept as u32,
            repaired_segments: report.segments_salvaged.len() as u32,
            lost_segments: report.segments_lost.len() as u32,
            recovered_at: now_rfc3339(),
        }
    });
    let unfinished = report.errors.len() + report.sessions_skipped.len();
    let notice = report
        .errors
        .first()
        .cloned()
        .or_else(|| {
            report
                .sessions_skipped
                .first()
                .map(|(id, why)| format!("session {id}: {why}"))
        })
        .map(|first| {
            format!(
                "Crash recovery could not finish {unfinished} item(s) and will retry at the next start. First: {first}."
            )
        });
    (banner, notice)
}

fn device_name() -> String {
    ["COMPUTERNAME", "HOSTNAME"]
        .iter()
        .find_map(|k| std::env::var(k).ok())
        .or_else(|| std::fs::read_to_string("/etc/hostname").ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".into())
}

fn enroll_failure(server_url: &str, e: ApiError) -> EngineFailure {
    match e {
        ApiError::Server {
            status: 401 | 403, ..
        } => EngineFailure::Invalid(
            "The server did not accept the enrollment key. Copy SEGCAP_ENROLL_KEY from the server's environment.".into(),
        ),
        ApiError::Server {
            status, message, ..
        } => EngineFailure::Network(format!(
            "The server at {server_url} refused the enrollment ({status}): {message}"
        )),
        ApiError::Transport(e) => EngineFailure::Network(format!(
            "Could not reach {server_url} ({e}). Check the address and the network connection."
        )),
        other => EngineFailure::Network(format!(
            "{server_url} did not answer like a segcap server ({other})."
        )),
    }
}

/// Recorder configuration for a session with these settings.
pub fn recorder_config(data_dir: &Path, journal: Journal, s: &Settings) -> RecorderConfig {
    let mut cfg = RecorderConfig::new(data_dir, journal);
    cfg.fps = s.fps;
    cfg.bitrate = s.bitrate_kbps.map(|k| k.saturating_mul(1000));
    cfg.segment_target = i64::from(s.segment_seconds) * HNS_PER_SEC;
    cfg.encoder_pref = match s.encoder {
        EncoderPreference::Auto => segcap_capture::EncoderPreference::Auto,
        EncoderPreference::Hardware => segcap_capture::EncoderPreference::Hardware,
        EncoderPreference::Software => segcap_capture::EncoderPreference::Software,
    };
    cfg.capture_method = match s.capture_method {
        CaptureMethod::Auto => segcap_capture::CaptureMethod::Auto,
        CaptureMethod::GraphicsCapture => segcap_capture::CaptureMethod::Wgc,
        CaptureMethod::DesktopDuplication => segcap_capture::CaptureMethod::DxgiDuplication,
    };
    cfg.audio = s.audio;
    // The hooks are always installed so logging can be resumed mid-session;
    // a paused start records nothing until then.
    cfg.input_events = true;
    cfg.input_logging_paused = !s.input_logging;
    cfg.capture_window_titles = s.record_window_titles;
    cfg
}

/* ------------------------------------------------------------------ */
/* Engine                                                              */
/* ------------------------------------------------------------------ */

pub struct RealEngine {
    inner: Arc<Inner>,
}

impl RealEngine {
    pub fn new(sink: EventSink) -> Self {
        Self::with_parts(sink, EngineParts::production())
    }

    pub fn with_parts(sink: EventSink, parts: EngineParts) -> Self {
        let (mut settings, settings_warning) = store::load_settings(&parts.config_dir);
        let mut notices: Vec<String> = settings_warning.into_iter().collect();
        // The file can be edited by hand: nothing invalid gets past here.
        let repaired = repair_settings(&mut settings);
        if !repaired.is_empty() {
            notices.push(format!(
                "The settings file had values that cannot be used ({}); defaults are used for them until the settings are saved again.",
                repaired.join(", ")
            ));
        }

        let mut core = match open_core(&settings) {
            Ok(core) => Some(core),
            Err(e) => {
                notices.push(e);
                None
            }
        };

        // Before the uploader starts: recovery decides which files exist.
        let mut recovery = None;
        let recovered = core
            .as_ref()
            .map(|core| segcap_core::recovery::recover(&core.journal));
        match (recovered, &core) {
            (Some(Ok(report)), Some(open)) => {
                let (banner, notice) = summarize_recovery(&open.reads, &report);
                recovery = banner;
                notices.extend(notice);
            }
            (Some(Err(e)), Some(open)) => {
                // A journal that cannot be recovered is not safe to record
                // into or upload from: treat the folder as unusable.
                notices.push(format!(
                    "The data folder {} cannot be used: crash recovery could not run ({e:#}).",
                    open.data_dir.display()
                ));
                core = None;
            }
            _ => {}
        }

        let runtime = match tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("segcap-upload")
            .enable_all()
            .build()
        {
            Ok(rt) => Some(rt),
            Err(e) => {
                notices.push(format!("Uploads are unavailable: {e}."));
                None
            }
        };

        // Enrolled means: a server address, the record of who we are there,
        // and the token for that server in the credential store.
        let mut enrollment = store::load_enrollment(&parts.config_dir)
            .filter(|e| !settings.server_url.is_empty() && e.server_url == settings.server_url);
        let mut token = None;
        if let Some(e) = &enrollment {
            match parts.tokens.get(&e.server_url) {
                Ok(Some(t)) => token = Some(t),
                Ok(None) => {
                    notices.push(
                        "The device token for the server is missing from the credential store. Enroll again in Settings.".into(),
                    );
                    enrollment = None;
                }
                Err(err) => {
                    notices.push(format!(
                        "The device token could not be read ({err:#}). Enroll again in Settings."
                    ));
                    enrollment = None;
                }
            }
        }

        let inner = Arc::new(Inner {
            sink,
            config_dir: parts.config_dir,
            tokens: parts.tokens,
            backend: parts.recorder,
            settings: Mutex::new(settings),
            settings_io: Mutex::new(()),
            enrollment: Mutex::new(enrollment.clone()),
            core,
            notice: Mutex::new(None),
            rec: Mutex::new(Rec {
                state: RecorderState::Idle,
                active: None,
                view: None,
                last_error: None,
            }),
            recovery: Mutex::new(recovery.clone()),
            runtime,
            uploader: Mutex::new(None),
            uploader_swap: Mutex::new(()),
            local_backlog: Mutex::new((0, 0)),
            local_backlog_dirty: AtomicBool::new(true),
            shutdown: AtomicBool::new(false),
        });

        if let (Some(e), Some(token)) = (&enrollment, token) {
            if let Err(err) = inner.start_uploader(&e.server_url, &token) {
                notices.push(format!("Uploads could not start: {err:#}."));
            }
        }
        if !notices.is_empty() {
            *lock(&inner.notice) = Some(notices.join(" "));
        }
        inner.refresh_local_backlog();
        if let Some(r) = recovery {
            (inner.sink)(EngineEvent::RecoveryReport(r));
        }

        let weak = Arc::downgrade(&inner);
        let spawned = thread::Builder::new()
            .name("segcap-engine".into())
            .spawn(move || {
                let mut n = 0u32;
                loop {
                    thread::sleep(TICK);
                    let Some(inner) = weak.upgrade() else { break };
                    if inner.shutdown.load(Ordering::Acquire) {
                        break;
                    }
                    n = n.wrapping_add(1);
                    inner.tick(n);
                }
            });
        if let Err(e) = spawned {
            let mut notice = lock(&inner.notice);
            let msg = format!("The recorder monitor could not start: {e}.");
            *notice = Some(match notice.take() {
                Some(n) => format!("{n} {msg}"),
                None => msg,
            });
        }
        Self { inner }
    }

    /// One monitor pass, as the background thread does twice a second.
    #[cfg(test)]
    fn tick_now(&self) {
        self.inner.tick(LOCAL_BACKLOG_EVERY);
    }
}

impl Inner {
    fn core(&self) -> EngineResult<&Core> {
        self.core.as_ref().ok_or_else(|| {
            EngineFailure::Internal(
                lock(&self.notice)
                    .clone()
                    .unwrap_or_else(|| "The data folder is not available.".into()),
            )
        })
    }

    fn emit(&self, e: EngineEvent) {
        (self.sink)(e);
    }

    fn notify_uploader(&self) {
        if let Some(run) = lock(&self.uploader).as_ref() {
            run.handle.notify();
        }
    }

    /// Starts the uploader for the app's lifetime, replacing a running one
    /// (enrolling again). The token only ever travels into the uploader.
    fn start_uploader(&self, server_url: &str, token: &str) -> anyhow::Result<()> {
        let core = self
            .core
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("the data folder is not available"))?;
        let rt = self
            .runtime
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("the upload runtime is not available"))?;
        // One uploader per journal: wind the old one down first, and never
        // start a second one next to an old one that is still running.
        let _swap = lock(&self.uploader_swap);
        if !self.stop_uploader() {
            anyhow::bail!(
                "the previous uploader did not stop within {} s",
                UPLOADER_STOP_TIMEOUT.as_secs()
            );
        }
        let uploader = {
            let _in_runtime = rt.enter();
            Uploader::new(UploaderConfig::new(server_url, token, core.journal.clone()))?
        };
        let handle = uploader.handle();
        let cancel = CancellationToken::new();
        let failed = Arc::new(Mutex::new(None));
        let (done_tx, done) = mpsc::channel();
        let (task_cancel, task_failed) = (cancel.clone(), failed.clone());
        rt.spawn(async move {
            if let Err(e) = uploader.run(task_cancel).await {
                *lock(&task_failed) = Some(format!("Uploads stopped: {e:#}. Restart segcap."));
            }
            let _ = done_tx.send(());
        });
        *lock(&self.uploader) = Some(UploaderRun {
            handle,
            cancel,
            done,
            failed,
        });
        Ok(())
    }

    fn refresh_local_backlog(&self) {
        let Some(core) = &self.core else { return };
        self.local_backlog_dirty.store(false, Ordering::Release);
        if let Ok(rows) = core.reads.pending_uploads() {
            let bytes = rows
                .iter()
                .filter_map(|r| r.info.as_ref())
                .map(|i| i.size_bytes)
                .sum();
            *lock(&self.local_backlog) = (rows.len() as u32, bytes);
        }
    }

    /// Rebuilds the strip (the last twelve segments of the shown session)
    /// from the journal. No lock is held while the journal is read.
    fn refresh_tiles(&self) {
        let Some(core) = &self.core else { return };
        let Some((id, current, live)) = lock(&self.rec)
            .view
            .as_ref()
            .map(|v| (v.id, v.current, v.live))
        else {
            return;
        };
        let first = current.saturating_sub(STRIP - 1);
        let mut tiles = Vec::with_capacity(STRIP as usize);
        for index in first..=current {
            match core.reads.segment(id, index) {
                Ok(Some(row)) => tiles.push(tile(&row)),
                // The recorder is about to begin this one.
                Ok(None) if live && index == current => tiles.push(SegmentTile {
                    index,
                    state: SegmentState::Recording,
                    recovered: false,
                    duration_hns: 0,
                    size_bytes: 0,
                }),
                _ => {}
            }
        }
        if let Some(v) = lock(&self.rec).view.as_mut().filter(|v| v.id == id) {
            v.tiles = tiles;
        }
    }

    /// Runs on the segmenter thread each time a segment is sealed.
    fn on_sealed(&self, sealed: &SealedSegment) {
        self.notify_uploader();
        self.local_backlog_dirty.store(true, Ordering::Release);
        let id = {
            let mut rec = lock(&self.rec);
            let recording = rec.state == RecorderState::Recording;
            let Some(v) = rec.view.as_mut() else { return };
            // The next segment exists (or will in a moment) while recording;
            // the one sealed by a stop is the last.
            let next = sealed.index + u32::from(recording);
            v.current = v.current.max(next);
            v.id
        };
        self.refresh_tiles();
        let Some(core) = &self.core else { return };
        if let Ok(Some(row)) = core.reads.segment(id, sealed.index) {
            let t = tile(&row);
            self.emit(EngineEvent::SegmentSealed(SegmentSealed {
                index: t.index,
                duration_hns: t.duration_hns,
                size_bytes: t.size_bytes,
                recovered: t.recovered,
            }));
        }
    }

    /// Seals and closes a recorder that is already out of `rec.active`
    /// (state `Stopping`), then returns to idle. Blocks until the last
    /// segment is on disk. Returns the error that ended the recording, if
    /// one did.
    fn finish_stop(&self, active: Box<dyn ActiveRecorder>) -> Option<String> {
        let guard = TransitionGuard::arm(self, STOP_INTERNAL_ERROR);
        let error = match catch_unwind(AssertUnwindSafe(|| active.stop())) {
            Ok(Ok(error)) => error,
            Ok(Err(e)) => Some(format!("{e:#}")),
            Err(payload) => Some(format!(
                "{}; anything left unsealed is repaired the next time segcap starts",
                panic_reason(payload)
            )),
        };
        {
            let mut rec = lock(&self.rec);
            rec.state = RecorderState::Idle;
            rec.last_error = error.clone();
            if let Some(v) = rec.view.as_mut() {
                v.live = false;
                v.stopped_after = Some(v.started.elapsed());
            }
        }
        guard.disarm();
        self.refresh_tiles();
        self.refresh_local_backlog();
        // The session changed state: let the server know soon.
        self.notify_uploader();
        error
    }

    fn tick(&self, n: u32) {
        // 1. A recorder that failed on its own: seal what it has, go idle.
        let failed = {
            let mut rec = lock(&self.rec);
            let failed = rec.state == RecorderState::Recording
                && rec.active.as_ref().is_some_and(|a| a.is_failed());
            if failed {
                rec.state = RecorderState::Stopping;
                rec.active.take()
            } else {
                None
            }
        };
        if let Some(active) = failed {
            self.emit(EngineEvent::StateChanged);
            let reason = self
                .finish_stop(active)
                .unwrap_or_else(|| "the capture pipeline stopped unexpectedly".into());
            let message = format!(
                "Recording stopped because of an error: {reason}. Everything recorded before it was kept."
            );
            lock(&self.rec).last_error = Some(message.clone());
            self.emit(EngineEvent::Error(EngineError {
                code: "recorder_failed".into(),
                message,
            }));
            self.emit(EngineEvent::StateChanged);
        }

        // 2. Live counters (this is the only caller of `stats`).
        let mut metrics = HostMetrics::default();
        let follow = {
            let mut guard = lock(&self.rec);
            let rec = &mut *guard;
            if let (Some(active), Some(v)) = (rec.active.as_ref(), rec.view.as_mut()) {
                let stats = active.stats();
                v.current = v.current.max(stats.current_segment);
                metrics.cpu_percent = stats.process_cpu_percent;
                metrics.encoder = stats.encoder_name.clone();
                v.stats = stats;
            }
            rec.view
                .as_ref()
                .is_some_and(|v| v.live || v.tiles.iter().any(|t| !terminal(t.state)))
        };

        // 3. The strip follows the journal while anything can still change.
        if follow {
            self.refresh_tiles();
        }

        // 4. Uploader: host facts for its heartbeat, or the local count.
        let uploading = match lock(&self.uploader).as_ref() {
            Some(run) => {
                run.handle.set_host_metrics(metrics);
                true
            }
            None => false,
        };
        if !uploading
            && (self.local_backlog_dirty.load(Ordering::Acquire)
                || n.is_multiple_of(LOCAL_BACKLOG_EVERY))
        {
            self.refresh_local_backlog();
        }
    }

    /// Cancels the running uploader and waits for it to end. False if it
    /// was still running after [`UPLOADER_STOP_TIMEOUT`]. The `uploader`
    /// lock is not held during the wait, so status reads are never blocked.
    fn stop_uploader(&self) -> bool {
        let old = lock(&self.uploader).take();
        let Some(run) = old else { return true };
        run.cancel.cancel();
        // A closed channel also means the task is gone.
        !matches!(
            run.done.recv_timeout(UPLOADER_STOP_TIMEOUT),
            Err(mpsc::RecvTimeoutError::Timeout)
        )
    }

    /// Changes the settings in memory, applies a changed input logging
    /// choice to the live recorder, then writes the file, all under
    /// `settings_io`. `change` may refuse; nothing is touched then. With
    /// `keep_on_write_error` the change stays in effect when the file cannot
    /// be written; otherwise it is undone.
    fn update_settings(
        &self,
        keep_on_write_error: bool,
        change: impl FnOnce(&Settings) -> EngineResult<Settings>,
    ) -> EngineResult<Result<Settings, anyhow::Error>> {
        let _io = lock(&self.settings_io);
        let previous = lock(&self.settings).clone();
        let next = change(&previous)?;
        *lock(&self.settings) = next.clone();
        self.apply_input_logging(next.input_logging);
        match store::save_settings(&self.config_dir, &next) {
            Ok(()) => Ok(Ok(next)),
            Err(e) => {
                if !keep_on_write_error {
                    self.apply_input_logging(previous.input_logging);
                    *lock(&self.settings) = previous;
                }
                Ok(Err(e))
            }
        }
    }

    /// Segments in the open data folder that wait for `server`, as the
    /// confirmation step shows them. `None` when nothing waits.
    fn backlog_at_risk(&self, server: &str) -> Option<(BacklogAtRisk, SessionId)> {
        let core = self.core.as_ref()?;
        let rows = core.reads.pending_uploads().ok()?;
        // Oldest first: the event goes to the newest session affected.
        let newest = rows.last()?.session_id;
        let backlog = BacklogAtRisk {
            pending_segments: rows.len().min(u32::MAX as usize) as u32,
            pending_bytes: rows
                .iter()
                .filter_map(|r| r.info.as_ref())
                .map(|i| i.size_bytes)
                .sum(),
            old_server: server.to_string(),
            folder: core.data_dir.display().to_string(),
        };
        Some((backlog, newest))
    }

    /// Segments are only ever uploaded from the open data folder, so a
    /// change that would pull the folder from under a recording is refused,
    /// and one that would leave segments waiting for the server behind
    /// needs the user's confirmation. Returns what a confirmed change
    /// leaves behind.
    fn check_data_dir_change(
        &self,
        current: &Settings,
        wanted: &Settings,
        confirmed: bool,
    ) -> EngineResult<Option<Abandoned>> {
        // With no usable folder there is nothing to strand, and choosing
        // another one is the way out.
        let Some(core) = &self.core else {
            return Ok(None);
        };
        let target = data_dir_of(&wanted.data_dir);
        if target == data_dir_of(&current.data_dir) || target == core.data_dir {
            return Ok(None);
        }
        let folder = core.data_dir.display();
        if lock(&self.rec).state != RecorderState::Idle {
            return Err(EngineFailure::Invalid(format!(
                "Stop the recording before changing the data folder. It is being written to {folder}."
            )));
        }
        // No server: nothing here is waiting to go anywhere.
        if lock(&self.enrollment).is_none() {
            return Ok(None);
        }
        // The open folder is already being left (an earlier change waits
        // for the restart); nothing has been recorded into it since.
        if data_dir_of(&current.data_dir) != core.data_dir {
            return Ok(None);
        }
        let Some((backlog, session)) = self.backlog_at_risk(&current.server_url) else {
            return Ok(None);
        };
        if !confirmed {
            return Err(EngineFailure::NeedsConfirmation {
                message: format!(
                    "{} in {folder} have not been uploaded to {} yet. Let them finish, or confirm leaving them there, before changing the data folder.",
                    segments(backlog.pending_segments),
                    backlog.old_server
                ),
                backlog,
            });
        }
        Ok(Some(Abandoned {
            backlog,
            session,
            reason: "data_folder_changed",
            new_folder: target,
        }))
    }

    /// A device token is for one server, and so is everything recorded while
    /// enrolled there: a backlog is never sent to a different server. With
    /// the user's confirmation the backlog stays where it is and the new
    /// server gets a fresh data folder; that is what is returned.
    fn check_server_change(&self, url: &str, confirmed: bool) -> EngineResult<Option<Abandoned>> {
        let current = lock(&self.settings).clone();
        let previous = &current.server_url;
        if previous.is_empty() || previous == url {
            return Ok(None);
        }
        if lock(&self.rec).state != RecorderState::Idle {
            return Err(EngineFailure::Invalid(format!(
                "A recording for {previous} is in progress. Stop it before connecting to a different server."
            )));
        }
        let (Some(core), Some((backlog, session))) = (&self.core, self.backlog_at_risk(previous))
        else {
            return Ok(None);
        };
        if !confirmed {
            return Err(EngineFailure::NeedsConfirmation {
                message: format!(
                    "{} recorded for {previous} are still waiting to upload. Let them finish, or confirm leaving them in {}, before connecting to a different server.",
                    segments(backlog.pending_segments),
                    backlog.folder
                ),
                backlog,
            });
        }
        // A folder change that already waits for the restart is kept.
        let pending_move = data_dir_of(&current.data_dir);
        let new_folder = if pending_move != core.data_dir {
            pending_move
        } else {
            fresh_sibling(&core.data_dir)
        };
        Ok(Some(Abandoned {
            backlog,
            session,
            reason: "server_changed",
            new_folder,
        }))
    }

    /// Writes down that a backlog was knowingly left behind: an event in
    /// the journal of the folder it stays in, and a notice in status.
    /// Nothing is deleted or changed in that folder otherwise.
    fn record_abandoned(&self, left: &Abandoned, new_server: Option<&str>) {
        let b = &left.backlog;
        if let Some(core) = &self.core {
            let _ = core.journal.log_event(
                left.session,
                "backlog_abandoned",
                &serde_json::json!({
                    "reason": left.reason,
                    "pending_segments": b.pending_segments,
                    "pending_bytes": b.pending_bytes,
                    "server": b.old_server,
                    "folder": b.folder,
                    "new_folder": left.new_folder.display().to_string(),
                    "new_server": new_server,
                    "at": now_rfc3339(),
                }),
            );
        }
        let next = match new_server {
            Some(server) => format!(
                "Restart segcap to record into {} for {server}.",
                left.new_folder.display()
            ),
            None => format!(
                "Restart segcap to record into {}.",
                left.new_folder.display()
            ),
        };
        let message = format!(
            "{} for {} were left un-uploaded in {}. Nothing was deleted. {next}",
            segments(b.pending_segments),
            b.old_server,
            b.folder
        );
        let mut notice = lock(&self.notice);
        *notice = Some(match notice.take() {
            Some(n) => format!("{n} {message}"),
            None => message,
        });
    }

    /// Tells the live recorder, if there is one. A recorder that is still
    /// starting picks the choice up from the settings once it is stored.
    fn apply_input_logging(&self, enabled: bool) {
        if let Some(active) = lock(&self.rec).active.as_ref() {
            active.set_input_logging(enabled);
        }
    }
}

impl Engine for RealEngine {
    fn status(&self) -> Status {
        let inner = &self.inner;
        let settings = lock(&inner.settings).clone();
        let mut st = Status::idle(&settings);
        {
            let rec = lock(&inner.rec);
            st.state = rec.state;
            st.last_error = rec.last_error.clone();
            if let Some(v) = &rec.view {
                st.recent_segments = v.tiles.clone();
                st.encoder_name = v.stats.encoder_name.clone().unwrap_or_default();
                st.hardware_encoder = v.stats.hardware_encoder.unwrap_or(false);
                if rec.state != RecorderState::Idle {
                    st.session_id = Some(v.id.to_string());
                    st.fps = v.fps;
                    let elapsed = v.stopped_after.unwrap_or_else(|| v.started.elapsed());
                    st.elapsed_hns = (elapsed.as_nanos() / 100) as i64;
                    st.cpu_percent = v.stats.process_cpu_percent.unwrap_or(0.0) as f32;
                }
                if rec.state == RecorderState::Recording {
                    st.current_segment = Some(v.current);
                }
            }
        }
        if st.last_error.is_none() {
            st.last_error = lock(&inner.notice).clone();
        }
        if let Some(e) = lock(&inner.enrollment).as_ref() {
            st.device_name = e.device_name.clone();
        }
        match lock(&inner.uploader).as_ref() {
            Some(run) => {
                let up = run.handle.stats().borrow().clone();
                st.enrolled = true;
                st.backlog_segments = up.backlog_segments.min(u64::from(u32::MAX)) as u32;
                st.backlog_bytes = up.backlog_bytes;
                // Bytes per second, like the rest of the UI's rates.
                st.upload_rate_bps = up.rate_bytes_per_sec.max(0.0) as u64;
                st.uploaded_bytes = up.bytes_uploaded;
                st.verified_segments = up.verified_segments;
                st.upload_error = lock(&run.failed).clone().or(up.last_error);
            }
            None => {
                // Not connected: these segments stay on this PC.
                let (segments, bytes) = *lock(&inner.local_backlog);
                st.backlog_segments = segments;
                st.backlog_bytes = bytes;
            }
        }
        st.recovery = lock(&inner.recovery).clone();
        st
    }

    fn start_recording(&self) -> EngineResult<()> {
        let inner = &self.inner;
        let core = inner.core()?;
        let settings = lock(&inner.settings).clone();
        if data_dir_of(&settings.data_dir) != core.data_dir {
            // Recording into the old folder now would leave those segments
            // behind at the next start.
            return Err(EngineFailure::Busy(
                "The data folder was changed. Restart segcap to record into the new folder.".into(),
            ));
        }
        {
            let mut rec = lock(&inner.rec);
            match rec.state {
                RecorderState::Idle => {}
                RecorderState::Recording => {
                    return Err(EngineFailure::Busy("Already recording.".into()))
                }
                RecorderState::Starting => {
                    return Err(EngineFailure::Busy("Recording is already starting.".into()))
                }
                RecorderState::Stopping => {
                    return Err(EngineFailure::Busy(
                        "The previous recording is still being saved. Try again in a moment."
                            .into(),
                    ))
                }
            }
            rec.state = RecorderState::Starting;
            rec.last_error = None;
            // The strip belongs to the session that is about to exist.
            rec.view = None;
        }
        let guard = TransitionGuard::arm(inner, START_INTERNAL_ERROR);
        inner.emit(EngineEvent::StateChanged);

        let mut cfg = recorder_config(&core.data_dir, core.journal.clone(), &settings);
        let weak: Weak<Inner> = Arc::downgrade(inner);
        cfg.on_sealed = Some(Box::new(move |sealed| {
            if let Some(inner) = weak.upgrade() {
                inner.on_sealed(&sealed);
            }
        }));

        let started = catch_unwind(AssertUnwindSafe(|| inner.backend.start(cfg)))
            .unwrap_or_else(|payload| Err(anyhow::anyhow!(panic_reason(payload))));
        match started {
            Ok(active) => {
                let stats = active.stats();
                let view = SessionView {
                    id: active.session_id(),
                    started: Instant::now(),
                    fps: settings.fps,
                    current: stats.current_segment,
                    tiles: Vec::new(),
                    stats,
                    live: true,
                    stopped_after: None,
                };
                {
                    let mut rec = lock(&inner.rec);
                    // The recorder was configured from a snapshot taken
                    // before a start that can take seconds. A pause or
                    // resume made meanwhile only reached the settings: apply
                    // it here, under the lock a later toggle also takes.
                    let wanted = lock(&inner.settings).input_logging;
                    if wanted != settings.input_logging {
                        active.set_input_logging(wanted);
                    }
                    rec.view = Some(view);
                    rec.active = Some(active);
                    rec.state = RecorderState::Recording;
                }
                guard.disarm();
                inner.refresh_tiles();
                // A new session to register with the server.
                inner.notify_uploader();
                Ok(())
            }
            Err(e) => {
                let message = format!("Recording could not start: {e:#}");
                {
                    let mut rec = lock(&inner.rec);
                    rec.state = RecorderState::Idle;
                    rec.last_error = Some(message.clone());
                }
                guard.disarm();
                Err(EngineFailure::Internal(message))
            }
        }
    }

    fn stop_recording(&self) -> EngineResult<()> {
        let inner = &self.inner;
        let active = {
            let mut rec = lock(&inner.rec);
            match rec.state {
                RecorderState::Recording => {}
                RecorderState::Idle => return Err(EngineFailure::Busy("Not recording.".into())),
                RecorderState::Starting => {
                    return Err(EngineFailure::Busy(
                        "Recording is still starting. Try again in a moment.".into(),
                    ))
                }
                RecorderState::Stopping => {
                    return Err(EngineFailure::Busy(
                        "The recording is already being saved.".into(),
                    ))
                }
            }
            let Some(active) = rec.active.take() else {
                rec.state = RecorderState::Idle;
                return Err(EngineFailure::Busy("Not recording.".into()));
            };
            rec.state = RecorderState::Stopping;
            active
        };
        inner.emit(EngineEvent::StateChanged);
        match inner.finish_stop(active) {
            None => Ok(()),
            Some(reason) => {
                let message = format!(
                    "The recording ended with an error: {reason}. Everything recorded before it was kept."
                );
                lock(&inner.rec).last_error = Some(message.clone());
                Err(EngineFailure::Internal(message))
            }
        }
    }

    fn set_input_logging(&self, enabled: bool) -> EngineResult<()> {
        // Memory first, then the live recorder, the file last: a pause takes
        // effect even if the settings file cannot be written, and a
        // recording that is still starting reads it from memory.
        let saved = self.inner.update_settings(true, |current| {
            Ok(Settings {
                input_logging: enabled,
                ..current.clone()
            })
        })?;
        saved.map(|_| ()).map_err(|e| {
            EngineFailure::Internal(format!(
                "Input logging is now {}, but the choice could not be saved: {e:#}",
                if enabled { "on" } else { "paused" }
            ))
        })
    }

    fn settings(&self) -> Settings {
        lock(&self.inner.settings).clone()
    }

    fn save_settings(
        &self,
        mut settings: Settings,
        confirm_abandon_backlog: bool,
    ) -> EngineResult<Settings> {
        let inner = &self.inner;
        settings.data_dir = settings.data_dir.trim().to_string();
        // Input logging applies to a running session now. Frame rate,
        // bitrate, encoder, capture method, audio and window titles apply
        // from the next session; the data folder from the next start.
        let mut left_behind = None;
        let saved = inner.update_settings(false, |current| {
            // Only `enroll` changes the server.
            settings.server_url = current.server_url.clone();
            validate_settings(&settings)?;
            left_behind =
                inner.check_data_dir_change(current, &settings, confirm_abandon_backlog)?;
            Ok(settings)
        })?;
        let saved = saved.map_err(|e| {
            EngineFailure::Internal(format!("The settings could not be saved: {e:#}"))
        })?;
        if let Some(left) = left_behind {
            inner.record_abandoned(&left, None);
        }
        Ok(saved)
    }

    fn enroll(
        &self,
        server_url: &str,
        enroll_key: &str,
        confirm_abandon_backlog: bool,
    ) -> EngineResult<Enrollment> {
        let inner = &self.inner;
        let url = normalize_server_url(server_url)?;
        let key = enroll_key.trim().to_string();
        if key.is_empty() {
            return Err(EngineFailure::Invalid(
                "Enter the enrollment key. It is SEGCAP_ENROLL_KEY in the server's environment."
                    .into(),
            ));
        }
        let left_behind = inner.check_server_change(&url, confirm_abandon_backlog)?;
        let rt = inner.runtime.as_ref().ok_or_else(|| {
            EngineFailure::Internal("Uploads are unavailable in this session.".into())
        })?;
        let name = device_name();
        let os_version = format!("{} {}", std::env::consts::OS, std::env::consts::ARCH);

        // Run on the engine's runtime and wait here: this thread may itself
        // belong to another runtime, where blocking on a future is refused.
        let (tx, rx) = mpsc::channel();
        {
            let (url, name) = (url.clone(), name.clone());
            rt.spawn(async move {
                let _ = tx.send(segcap_uploader::enroll(&url, &key, &name, &os_version).await);
            });
        }
        let issued = rx
            .recv()
            .map_err(|_| EngineFailure::Internal("The enrollment request was interrupted.".into()))?
            .map_err(|e| enroll_failure(&url, e))?;

        // The token goes to the credential store and nowhere else.
        inner.tokens.set(&url, &issued.token).map_err(|e| {
            EngineFailure::Internal(format!(
                "The server enrolled this device, but its token could not be stored: {e:#}"
            ))
        })?;
        let enrollment = Enrollment {
            device_id: issued.device_id,
            device_name: name,
            server_url: url.clone(),
        };
        {
            let _io = lock(&inner.settings_io);
            let previous = lock(&inner.settings).clone();
            let mut next = Settings {
                server_url: url.clone(),
                ..previous.clone()
            };
            if let Some(left) = &left_behind {
                // The new server starts in a folder of its own.
                next.data_dir = left.new_folder.to_string_lossy().into_owned();
            }
            *lock(&inner.settings) = next.clone();
            let saved = store::save_settings(&inner.config_dir, &next)
                .and_then(|()| store::save_enrollment(&inner.config_dir, &enrollment));
            if let Err(e) = saved {
                // Not enrolled after all: the app keeps talking to the
                // server it was on, in memory and (best effort) on disk.
                *lock(&inner.settings) = previous.clone();
                let _ = store::save_settings(&inner.config_dir, &previous);
                return Err(EngineFailure::Internal(format!(
                    "The enrollment could not be saved: {e:#}"
                )));
            }
        }
        *lock(&inner.enrollment) = Some(enrollment.clone());
        if let Some(left) = left_behind {
            // The open folder holds what was recorded for the old server:
            // no uploader for the new one may run on it. Uploads to the new
            // server start with the new folder, after the restart.
            {
                let _swap = lock(&inner.uploader_swap);
                inner.stop_uploader();
            }
            inner.record_abandoned(&left, Some(&url));
            inner.refresh_local_backlog();
            inner.emit(EngineEvent::StateChanged);
            return Ok(enrollment);
        }
        inner.start_uploader(&url, &issued.token).map_err(|e| {
            EngineFailure::Internal(format!(
                "Enrolled, but uploads could not start: {e:#}. Restart segcap."
            ))
        })?;
        inner.emit(EngineEvent::StateChanged);
        Ok(enrollment)
    }

    fn recent_sessions(&self) -> Vec<RecentSession> {
        let inner = &self.inner;
        let Some(core) = &inner.core else {
            return Vec::new();
        };
        let live = {
            let rec = lock(&inner.rec);
            rec.view
                .as_ref()
                .filter(|v| v.live)
                .map(|v| (v.id, v.started.elapsed()))
        };
        // Oldest first in the journal; newest first in the window.
        let sessions = core.reads.sessions().unwrap_or_default();
        sessions
            .iter()
            .rev()
            .take(5)
            .map(|s| {
                let id = s.meta.session_id;
                let segments = core.reads.segments(id).unwrap_or_default();
                let count = |state| segments.iter().filter(|g| g.state == state).count() as u32;
                let recorded = segments
                    .iter()
                    .filter_map(|g| g.info.as_ref())
                    .map(|i| i.start_hns + i.duration_hns)
                    .max()
                    .unwrap_or(0);
                let duration_hns = match live {
                    Some((live_id, elapsed)) if live_id == id => (elapsed.as_nanos() / 100) as i64,
                    _ => recorded,
                };
                RecentSession {
                    session_id: id.to_string(),
                    started_at: s.meta.started_at.clone(),
                    duration_hns,
                    state: s.state,
                    segments: segments.len() as u32,
                    verified_segments: count(SegmentState::Verified),
                    lost_segments: count(SegmentState::Lost),
                }
            })
            .collect()
    }

    fn dismiss_recovery(&self) {
        *lock(&self.inner.recovery) = None;
    }

    fn shutdown(&self) {
        self.inner.shutdown.store(true, Ordering::Release);
        let _swap = lock(&self.inner.uploader_swap);
        self.inner.stop_uploader();
    }
}

#[cfg(test)]
mod tests;
