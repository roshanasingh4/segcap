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
//!    ended on its own and seals what was recorded. What ended it decides
//!    what comes next: an interruption that a new session recovers from
//!    (the machine slept, the display went away; see [`crate::restart`])
//!    leaves the state at `resuming` and the same thread starts a new
//!    session when the moment is right; anything else returns to idle with
//!    the error. It also refreshes the segment strip from the journal and
//!    passes host metrics to the uploader.
//! 4. Every data folder belongs to one server (see [`crate::binding`]). An
//!    uploader only ever runs on a folder bound to its server, a recording
//!    is only ever made into a folder that is unbound or bound to the
//!    enrolled server, and a change of server always continues in a fresh
//!    folder. Nothing recorded for one server can reach another, whatever
//!    happens to the settings file.
//!
//! The recorder sits behind [`RecorderBackend`] so the engine's logic is
//! tested on any platform with a fake that seals real journal rows.

use crate::binding;
use crate::disk::{self, BacklogWait, DiskBlock, DiskFacts, StorageStatus};
use crate::engine::{
    normalize_server_url, now_rfc3339, repair_redaction, repair_settings, validate_settings,
    BacklogAtRisk, CaptureMethod, EncoderPreference, Engine, EngineError, EngineEvent,
    EngineFailure, EngineResult, Enrollment, EventSink, RecentSession, RecorderState,
    RecoveryReport, SegmentSealed, SegmentTile, Settings, Status,
};
use crate::host::{Host, SystemHost};
use crate::intent::{self, Intent, LaunchDecision, NoResume};
use crate::restart::{self, Clocks, PendingRestart, RestartBudget, RestartPolicy};
use crate::shell::{ExitGate, Leaving, StartPermit};
use crate::store::{self, TokenStore};
use crate::uploads::{self, UploadFacts, UploadWait, UploadsStatus};
use segcap_capture::{Recorder, RecorderConfig, RecorderHandle, RecorderStats, StopReason};
use segcap_core::instance::{InstanceLock, InstanceLockError};
use segcap_core::journal::{Journal, SegmentRow, JOURNAL_FILE_NAME};
use segcap_core::model::{SegmentIndex, SegmentState, SessionId, HNS_PER_SEC};
use segcap_core::redaction::RedactionRules;
use segcap_core::segmenter::SealedSegment;
use segcap_uploader::{
    ApiError, CancellationToken, HostMetrics, UploadLimits, Uploader, UploaderConfig,
    UploaderHandle, UploaderStats,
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
/// Ticks between looks at the disk (free space and backlog): 2 seconds.
/// At 4K60 that is a few tens of megabytes of recording.
const DISK_EVERY: u32 = 4;
/// Ticks between looks at the network cost and the power source: 5
/// seconds.
const CONDITIONS_EVERY: u32 = 10;
/// Every this many ticks the system's proxy settings are read again.
const PROXY_EVERY: u32 = 120;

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
    /// Replace the rules for what is never recorded; they apply to
    /// whatever is in front right now.
    fn set_redaction_rules(&self, _rules: &RedactionRules) {}
    /// Seal the last segment and mark the session stopped.
    fn stop(self: Box<Self>) -> anyhow::Result<StopOutcome>;
    /// [`Self::stop`], saying why: `Requested` for the user's own stop,
    /// `SessionEnd` or `AppUpdate` for a stop made on their behalf. The
    /// recorder records it as the session's stop reason, unless it had
    /// stopped on its own first.
    fn stop_because(self: Box<Self>, reason: StopReason) -> anyhow::Result<StopOutcome> {
        let mut outcome = self.stop()?;
        if outcome.reason == StopReason::Requested {
            outcome.reason = reason;
        }
        Ok(outcome)
    }
}

/// How a recording ended.
#[derive(Debug, Clone)]
pub struct StopOutcome {
    /// `Requested` for a stop of a healthy pipeline, otherwise what ended
    /// it. [`StopReason::restartable`] says whether a new session is the
    /// answer.
    pub reason: StopReason,
    /// The pipeline's own words for what ended the recording early.
    pub error: Option<String>,
    /// How long the recorder knows the machine to have slept around the
    /// end of the recording (zero: no sleep seen). The engine cannot see
    /// that sleep on its own clocks when it only gets to look after the
    /// machine is back.
    pub slept: Duration,
}

/// Starts recordings. The production one is [`CaptureBackend`].
pub trait RecorderBackend: Send + Sync + 'static {
    fn start(&self, cfg: RecorderConfig) -> anyhow::Result<Box<dyn ActiveRecorder>>;

    /// The two clocks automatic restarts go by. Tests move them by hand.
    fn clocks(&self) -> Clocks {
        restart::system_clocks()
    }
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
    fn set_redaction_rules(&self, rules: &RedactionRules) {
        // Only rules that do not validate are refused, and the engine
        // validated these before it stored them.
        let _ = RecorderHandle::set_redaction_rules(self, rules.clone());
    }
    fn stop(self: Box<Self>) -> anyhow::Result<StopOutcome> {
        self.stop_because(StopReason::Requested)
    }
    fn stop_because(self: Box<Self>, reason: StopReason) -> anyhow::Result<StopOutcome> {
        let summary = RecorderHandle::stop_because(*self, reason)?;
        Ok(StopOutcome {
            reason: summary.stop_reason,
            error: summary.error,
            slept: Duration::try_from_secs_f64(summary.slept_secs).unwrap_or_default(),
        })
    }
}

/// What a [`RealEngine`] is built from. Tests swap the pieces.
pub struct EngineParts {
    /// Holds `settings.json` and `enrollment.json`.
    pub config_dir: PathBuf,
    pub tokens: Box<dyn TokenStore>,
    pub recorder: Box<dyn RecorderBackend>,
    /// When an interrupted recording starts again, and how often.
    pub restart: RestartPolicy,
    /// The app's exit gate. An automatic restart asks it like a start by
    /// the user does: none begins while the app quits or installs an
    /// update.
    pub gate: Arc<ExitGate>,
    /// The machine: free disk space and the like.
    pub host: Arc<dyn Host>,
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
            restart: RestartPolicy::default(),
            gate: Arc::new(ExitGate::default()),
            host: Arc::new(SystemHost),
        }
    }

    /// The real thing, behind the app's exit gate.
    pub fn production_with_gate(gate: Arc<ExitGate>) -> Self {
        Self {
            gate,
            ..Self::production()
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
    /// The capture crate's named mutex. Declared before the file lock so it
    /// is released first; both are free once a `Core` has been dropped.
    _guard: InstanceGuardThread,
    _lock: InstanceLock,
}

/// The session the strip shows: the one recording, or the last one.
struct SessionView {
    id: SessionId,
    started: Instant,
    /// What the recorder runs at: the session's own figure, which a limit
    /// can make lower than the setting.
    fps: u32,
    /// Said while this session is live: that it continues an earlier one.
    continued: Option<String>,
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
    /// Set exactly while `state` is `Resuming`: the restart that waits for
    /// its moment or is being attempted. A user stop takes it away, which
    /// is how an attempt under way learns it was cancelled.
    pending: Option<PendingRestart>,
    budget: RestartBudget,
    /// The monitor is sealing a recorder that ended on its own (state
    /// `Stopping`); what follows is not decided yet.
    monitor_sealing: bool,
    /// The user asked to stop while the monitor was sealing: whatever
    /// ended the recorder, nothing restarts.
    stop_requested: bool,
    /// Set while the disk holds the recording back (state `Resuming`,
    /// with no restart pending): it starts again when there is room. A
    /// user stop takes it away, like a pending restart.
    disk_hold: Option<DiskHold>,
    /// A hold by the disk that a seal for an install or the end of the
    /// session took away: put back if the app stays after all
    /// ([`Engine::resume_after_seal`]), since a plain start would be
    /// refused for lack of room. The user's stop drops it. (A restart
    /// that was pending for another reason is not kept: a start in its
    /// place is what it was waiting to do.)
    set_aside: Option<DiskHold>,
    /// The user pressed Stop after a seal for an install or the end of
    /// the session ended the recording: nothing comes back when the app
    /// stays after all.
    stopped_after_seal: bool,
    /// Who cancelled the restart that is being attempted right now: the
    /// attempt seals what it started as stopped by them.
    cancelled_by: Option<StoppedBy>,
}

/// A recording the disk stopped or would not let start again.
#[derive(Debug, Clone, Copy)]
struct DiskHold {
    block: DiskBlock,
    /// The session that was held back; the new one names it.
    previous: Option<SessionId>,
    /// The start that ends the hold is running right now.
    in_flight: bool,
}

struct UploaderRun {
    /// The server it uploads to.
    server: String,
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
    restart_policy: RestartPolicy,
    gate: Arc<ExitGate>,
    host: Arc<dyn Host>,
    /// Whether a recording is meant to be running, kept across launches.
    intent: Intent,
    /// The last look at the disk (see [`Inner::read_disk`]).
    disk: Mutex<DiskFacts>,
    /// The last look at the network and the power: (metered, on battery).
    conditions: Mutex<(bool, bool)>,
    settings: Mutex<Settings>,
    /// Serializes every "change the settings in memory, then write the
    /// file": two saves never interleave and the file always holds the
    /// latest in-memory settings. Taken before `settings` and `rec`, never
    /// while holding either.
    settings_io: Mutex<()>,
    /// Mirrors `!settings.input_logging`. Every recorder is given this flag,
    /// so a pause made while one is still starting is seen before its input
    /// thread goes live.
    input_paused: Arc<AtomicBool>,
    enrollment: Mutex<Option<Enrollment>>,
    /// Held for the whole of an enrollment, the network call included: one
    /// at a time.
    enrolling: Mutex<()>,
    core: Option<Core>,
    /// Problems found at startup that the user should see.
    notice: Mutex<Option<String>>,
    /// A backlog the user confirmed leaving in the open folder. Set and
    /// cleared under `settings_io`, together with the settings change it
    /// belongs to.
    pending_leave: Mutex<Option<Abandoned>>,
    /// The session whose journal carries the `backlog_abandoned` event,
    /// once it has been written. Only touched under `uploader_swap`.
    recorded_leave: Mutex<Option<SessionId>>,
    /// What was left behind, for the status line.
    change_notice: Mutex<Option<String>>,
    rec: Mutex<Rec>,
    recovery: Mutex<Option<RecoveryReport>>,
    /// `None` only if the runtime could not be built, or after drop.
    runtime: Option<tokio::runtime::Runtime>,
    uploader: Mutex<Option<UploaderRun>>,
    /// An uploader that was cancelled but had not ended within
    /// [`UPLOADER_STOP_TIMEOUT`]. No other is started until it has.
    winding_down: Mutex<Option<mpsc::Receiver<()>>>,
    /// Held while the uploader is stopped, started or replaced, so there is
    /// never more than one. `uploader` itself is only ever locked briefly.
    /// Taken after `settings_io` when both are needed, never before.
    uploader_swap: Mutex<()>,
    /// Segments and bytes waiting on this PC, counted from the journal when
    /// no uploader runs.
    local_backlog: Mutex<(u32, u64)>,
    local_backlog_dirty: AtomicBool,
    /// There is an enrollment for the server in the settings, but its
    /// token is not in the credential store: nothing can be uploaded
    /// until the device is enrolled again.
    token_missing: AtomicBool,
    /// The user has been told that the device needs to be enrolled
    /// again; said once per time it becomes true.
    told_needs_enrollment: AtomicBool,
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

/// Keeps the recorder state from sticking at `starting`, `stopping` or (for
/// a restart attempt) `resuming`. Armed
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
            rec.pending = None;
            rec.disk_hold = None;
            rec.monitor_sealing = false;
            rec.stop_requested = false;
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

/// What [`Inner::finish_stop`] found.
struct Finished {
    /// The sentence that became `last_error`, if there is one.
    message: Option<String>,
}

impl StoppedBy {
    /// Who stopped a seal made for `leaving` ([`Engine::stop_for`]), or
    /// the user when nothing is leaving.
    fn of(leaving: Option<Leaving>) -> Self {
        match leaving {
            Some(Leaving::SessionEnding) => Self::System(StopReason::SessionEnd),
            Some(Leaving::Installing) => Self::System(StopReason::AppUpdate),
            Some(Leaving::Quitting) | None => Self::User,
        }
    }

    /// The reason the recorder is asked to record for the stop.
    fn asked_reason(self) -> StopReason {
        match self {
            Self::System(reason) => reason,
            Self::User | Self::Monitor | Self::Disk(_) => StopReason::Requested,
        }
    }

    /// For the log line.
    fn name(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::System(StopReason::AppUpdate) => "update",
            Self::System(_) => "system",
            Self::Monitor => "recorder",
            Self::Disk(_) => "disk",
        }
    }
}

/// Who ended a recording.
#[derive(Clone, Copy)]
enum StoppedBy {
    /// `stop_recording`.
    User,
    /// A seal on the user's behalf ([`Engine::stop_for`]): Windows ends
    /// the session (`SessionEnd`), or an update is installed
    /// (`AppUpdate`). Treated like the user's stop, except in what the
    /// recording says about its end.
    System(StopReason),
    /// The monitor, because the pipeline failed on its own.
    Monitor,
    /// The monitor, because the disk is under its floor or the backlog
    /// over its quota. The pipeline was healthy.
    Disk(DiskBlock),
}

/// A start made by the launch ([`Engine::resume_on_launch`]).
struct Resumed {
    /// What the session says about it.
    notice: &'static str,
    /// The session the app was recording when it last ended, and the
    /// reason that one ended, when the intent names it.
    continues: Option<(SessionId, String)>,
}

/// Said by a session that the launch started.
const RESUMED_ON_LAUNCH: &str =
    "Recording resumed when segcap started: it was running when segcap last ended.";

/// The runtime the uploader runs on. Its worker threads (HTTP, TLS) run
/// at low CPU priority, lowered once each, the first time it goes idle:
/// the workers never call the journal. Its blocking threads are left at
/// normal priority: they run the journal calls, and one that held the
/// journal's lock at low priority while the CPU is busy would keep the
/// recorder waiting on the journal. Hashing on those threads lowers the
/// priority for its own duration only (`segcap_uploader::BulkWorkHook`).
///
/// The park callback is only called by worker threads; the blocking
/// pool's threads never park through the scheduler.
fn upload_runtime(host: Arc<dyn Host>) -> std::io::Result<tokio::runtime::Runtime> {
    thread_local! {
        static LOWERED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("segcap-upload")
        .on_thread_park(move || {
            if !LOWERED.with(|l| l.replace(true)) {
                host.background_thread();
            }
        })
        .enable_all()
        .build()
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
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
/// so a parked thread owns it. Dropping this releases the mutex and waits
/// for the thread to end: once the drop returns the mutex is free, and an
/// engine started right after never finds it still held.
struct InstanceGuardThread {
    release: Option<mpsc::Sender<()>>,
    thread: Option<thread::JoinHandle<()>>,
}

impl InstanceGuardThread {
    fn hold(data_dir: &Path) -> anyhow::Result<Self> {
        let (ready_tx, ready_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let dir = data_dir.to_path_buf();
        let thread = thread::Builder::new()
            .name("segcap-instance".into())
            .spawn(move || {
                match segcap_capture::instance::InstanceGuard::acquire(&dir) {
                    Ok(guard) => {
                        let _ = ready_tx.send(Ok(()));
                        // Returns when the owner drops its sender.
                        let _ = release_rx.recv();
                        drop(guard);
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                    }
                }
            })?;
        let held = Self {
            release: Some(release_tx),
            thread: Some(thread),
        };
        // On failure `held` is dropped here, which joins the thread.
        ready_rx
            .recv()
            .map_err(|_| anyhow::anyhow!("the instance guard thread ended early"))??;
        Ok(held)
    }
}

impl Drop for InstanceGuardThread {
    fn drop(&mut self) {
        drop(self.release.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The folder a `data_dir` setting names.
pub fn data_dir_of(raw: &str) -> PathBuf {
    let raw = raw.trim();
    if raw.is_empty() {
        crate::engine::default_data_dir()
    } else {
        PathBuf::from(raw)
    }
}

/// A backlog the user confirmed leaving behind.
#[derive(Clone)]
struct Abandoned {
    /// The server the segments were recorded for.
    old_server: String,
    reason: &'static str,
    /// Where recording continues after the restart.
    new_folder: PathBuf,
    /// The server recording continues for, when that changed.
    new_server: Option<String>,
}

/// The server the recordings in a data folder belong to.
#[derive(Clone)]
enum Owner {
    /// Not bound: the folder goes to the first server enrolled with it.
    Nobody,
    Server(String),
    /// There is a marker but it cannot be read; the reason is kept.
    Unknown(String),
}

impl Owner {
    fn of(data_dir: &Path) -> Self {
        match binding::read(data_dir) {
            Ok(None) => Self::Nobody,
            Ok(Some(server)) => Self::Server(server),
            Err(why) => Self::Unknown(why),
        }
    }

    /// Whether the folder must not be used with `server`.
    fn conflicts_with(&self, server: &str) -> bool {
        match self {
            Self::Nobody => false,
            Self::Server(bound) => bound != server,
            Self::Unknown(_) => true,
        }
    }

    /// For messages: the server's origin, or words for one that is unknown.
    fn name(&self) -> String {
        match self {
            Self::Server(server) => server.clone(),
            Self::Nobody | Self::Unknown(_) => "another server".into(),
        }
    }
}

/// What enrolling with a server does to the data folder.
struct ServerPlan {
    /// The configured folder belongs to another server: the new one gets a
    /// fresh folder next to this one.
    fresh_next_to: Option<PathBuf>,
    /// A backlog in the open folder that stays behind, already confirmed.
    leaves: Option<Abandoned>,
    /// The open folder may be bound to the new server and uploaded from.
    upload_here: bool,
    /// A move to another folder was waiting for the restart, and the open
    /// folder already belongs to the server being enrolled with: the data
    /// folder setting returns to it and nothing is left behind after all.
    back_to_open: Option<PathBuf>,
}

/// Whether [`Inner::settle_uploader`] may start an uploader.
#[derive(Clone, Copy)]
enum StartUploader<'a> {
    /// Only stop one that should not run. An uploader that could not start
    /// earlier (and said so then) is not retried on every settings save.
    No,
    /// The data folder setting came back to the open folder: uploads that
    /// were stopped for the change resume, with the stored token.
    IfStopped,
    /// An enrollment has just completed: its token replaces a running
    /// uploader's.
    WithToken(&'a str),
}

/// What a settings save does to the data folder.
enum FolderChange {
    /// The folder setting is not changing, or nothing follows from it.
    Nothing,
    /// The setting returns to the open folder: no restart is pending.
    Back,
    /// A backlog stays behind in the open folder, already confirmed.
    Leaves(Abandoned),
}

fn segments(n: u32) -> String {
    if n == 1 {
        "1 segment".into()
    } else {
        format!("{n} segments")
    }
}

/// Creates a folder next to `dir` and returns it: `segcap-2`, `segcap-3`...
/// The name is reserved by creating the folder, so two callers never get
/// the same one and an existing folder is never reused.
fn fresh_sibling(dir: &Path) -> std::io::Result<PathBuf> {
    let name = dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "segcap".into());
    for n in 2u32..=9999 {
        let candidate = dir.with_file_name(format!("{name}-{n}"));
        match std::fs::create_dir(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::other(format!(
        "every folder name from {name}-2 to {name}-9999 is taken"
    )))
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
    let guard = InstanceGuardThread::hold(&data_dir)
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
        _guard: guard,
        _lock: lock,
    })
}

/// Where the video file of a segment that survived a crash is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileAfterCrash {
    /// There, or no longer needed on this PC (the server has it).
    Kept,
    /// Certainly not there: its folder is there without it. The
    /// uploader waits for it and then gives the segment up.
    Missing,
    /// Not to be seen, and neither is its folder: the storage may only
    /// be away. Never given up for that.
    Unreachable,
}

fn file_after_crash(journal: &Journal, s: &SegmentRow) -> FileAfterCrash {
    let needed = matches!(s.state, SegmentState::Sealed | SegmentState::Uploading);
    let not_found =
        || matches!(std::fs::metadata(&s.path), Err(e) if e.kind() == std::io::ErrorKind::NotFound);
    if !needed || !not_found() {
        return FileAfterCrash::Kept;
    }
    match journal.classify_absence(&s.path) {
        segcap_core::fsutil::Absence::Gone => FileAfterCrash::Missing,
        segcap_core::fsutil::Absence::Unsure => FileAfterCrash::Unreachable,
    }
}

/// What the uploader says about segments whose files are not where
/// they were sealed, as the status shows it.
fn apply_file_stats(st: &mut Status, up: &UploaderStats) {
    let count = |n: usize| n.min(u32::MAX as usize) as u32;
    st.waiting_for_files_segments = up.waiting_for_files_segments.min(u64::from(u32::MAX)) as u32;
    st.events_lost_segments = count(up.events_lost_segments.len());
    st.events_files_returned = count(
        up.events_lost_segments
            .iter()
            .filter(|e| e.file_returned)
            .count(),
    );
    st.lost_files_kept = count(up.lost_files_kept.len());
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
        // Recovery leaves a sealed segment whose file is not there to
        // the uploader, which waits for the file before it gives the
        // segment up. Such a segment was not kept, and is not lost yet.
        let files: Vec<FileAfterCrash> = sessions
            .iter()
            .filter_map(|id| reads.segments(*id).ok())
            .flatten()
            .filter(|s| {
                s.state != SegmentState::Lost && !s.info.as_ref().is_some_and(|i| i.recovered)
            })
            .map(|s| file_after_crash(reads, &s))
            .collect();
        let count = |what| files.iter().filter(|f| **f == what).count() as u32;
        RecoveryReport {
            session_id: latest.to_string(),
            kept_segments: count(FileAfterCrash::Kept),
            missing_segments: count(FileAfterCrash::Missing),
            unreachable_segments: count(FileAfterCrash::Unreachable),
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
        // The body of a success answer can hold a device token: it is never
        // repeated, whatever the layer below put in the error.
        ApiError::Server { status, .. } if (200..300).contains(&status) => {
            EngineFailure::Network(format!(
                "{server_url} did not answer like a segcap server (unexpected status {status})."
            ))
        }
        ApiError::Server {
            status, message, ..
        } => EngineFailure::Network(format!(
            "The server at {server_url} refused the enrollment ({status}): {message}"
        )),
        e @ ApiError::Transport(_) => EngineFailure::Network(match e.problem() {
            // A cause the user can act on: say that, not "check the
            // address".
            Some(problem) => format!("Could not reach {server_url}. {}", problem.message()),
            None => format!(
                "Could not reach {server_url} ({e}). Check the address and the network connection."
            ),
        }),
        _ => EngineFailure::Network(format!(
            "{server_url} did not answer like a segcap server."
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
    cfg.redaction = s.redaction.clone();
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

    /// The production engine behind the app's exit gate: automatic
    /// restarts respect it (see [`ExitGate`]).
    pub fn with_gate(sink: EventSink, gate: Arc<ExitGate>) -> Self {
        Self::with_parts(sink, EngineParts::production_with_gate(gate))
    }

    pub fn with_parts(sink: EventSink, parts: EngineParts) -> Self {
        let (mut settings, settings_warning) = store::load_settings(&parts.config_dir);
        let mut notices: Vec<String> = settings_warning.into_iter().collect();
        // The file can be edited by hand: nothing invalid gets past here.
        notices.extend(repair_redaction(&mut settings));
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

        // Uploading and hashing run below the edit (`Host::background_*`):
        // see `upload_runtime`. Segment files are read at low disk
        // priority.
        let (work_host, file_host) = (parts.host.clone(), parts.host.clone());
        segcap_uploader::set_bulk_read_hook(Arc::new(move |file| file_host.background_file(file)));
        segcap_uploader::set_bulk_work_hook(Arc::new(move |bulk| {
            if bulk {
                work_host.background_thread();
            } else {
                work_host.foreground_thread();
            }
        }));
        let runtime = match upload_runtime(parts.host.clone()) {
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

        // The folder belongs to the server this device is enrolled with, or
        // nothing is uploaded from it. Bound here, before the token is even
        // looked at, so the folder stays that server's if the token or the
        // settings file is lost later.
        let mut uploads_allowed = true;
        if let (Some(e), Some(open)) = (&enrollment, &core) {
            let folder = open.data_dir.display();
            let server = &e.server_url;
            let refused = match Owner::of(&open.data_dir) {
                Owner::Nobody => binding::bind(&open.data_dir, server).err(),
                Owner::Server(bound) if bound == *server => None,
                Owner::Server(bound) => Some(format!(
                    "The data folder {folder} holds recordings for {bound}, but this device is enrolled with {server}."
                )),
                Owner::Unknown(why) => Some(why),
            };
            if let Some(why) = refused {
                notices.push(format!(
                    "Uploads are off and recording is refused: {why} Choose a different data folder in Settings."
                ));
                uploads_allowed = false;
            }
        }

        let mut token = None;
        let mut token_missing = false;
        if let Some(e) = &enrollment {
            match parts.tokens.get(&e.server_url) {
                Ok(Some(t)) => token = Some(t),
                Ok(None) => {
                    token_missing = true;
                    notices.push(
                        "The device token for the server is missing from the credential store. Enroll again in Settings.".into(),
                    );
                    enrollment = None;
                }
                Err(err) => {
                    token_missing = true;
                    notices.push(format!(
                        "The device token could not be read ({err:#}). Enroll again in Settings."
                    ));
                    enrollment = None;
                }
            }
        }

        let autostart = settings.startup.autostart;
        let inner = Arc::new(Inner {
            sink,
            intent: Intent::load(&parts.config_dir),
            config_dir: parts.config_dir,
            tokens: parts.tokens,
            backend: parts.recorder,
            restart_policy: parts.restart,
            gate: parts.gate,
            disk: Mutex::new(DiskFacts::default()),
            conditions: Mutex::new((parts.host.metered(), parts.host.on_battery())),
            host: parts.host,
            input_paused: Arc::new(AtomicBool::new(!settings.input_logging)),
            settings: Mutex::new(settings),
            settings_io: Mutex::new(()),
            enrollment: Mutex::new(enrollment.clone()),
            enrolling: Mutex::new(()),
            core,
            notice: Mutex::new(None),
            pending_leave: Mutex::new(None),
            recorded_leave: Mutex::new(None),
            change_notice: Mutex::new(None),
            rec: Mutex::new(Rec {
                state: RecorderState::Idle,
                active: None,
                view: None,
                last_error: None,
                pending: None,
                budget: RestartBudget::default(),
                monitor_sealing: false,
                stop_requested: false,
                disk_hold: None,
                set_aside: None,
                stopped_after_seal: false,
                cancelled_by: None,
            }),
            recovery: Mutex::new(recovery.clone()),
            runtime,
            uploader: Mutex::new(None),
            winding_down: Mutex::new(None),
            uploader_swap: Mutex::new(()),
            local_backlog: Mutex::new((0, 0)),
            local_backlog_dirty: AtomicBool::new(true),
            token_missing: AtomicBool::new(token_missing),
            told_needs_enrollment: AtomicBool::new(false),
            shutdown: AtomicBool::new(false),
        });

        if let (Some(e), Some(token), true) = (&enrollment, token, uploads_allowed) {
            let _swap = lock(&inner.uploader_swap);
            if let Err(err) = inner.start_uploader(&e.server_url, &token) {
                notices.push(format!("Uploads could not start: {err:#}."));
            }
        }
        // Before the first request: which proxy requests go through.
        notices.extend(inner.refresh_proxy(true));
        // The Run value follows the setting: an app that was moved or
        // reinstalled elsewhere is found again at the next sign-in.
        if let Err(why) = inner.host.set_autostart(autostart) {
            if autostart {
                notices.push(why);
            }
        }
        if !notices.is_empty() {
            *lock(&inner.notice) = Some(notices.join(" "));
        }
        // Also counts the backlog, which the status shows from the start.
        inner.read_disk();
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
        if let EngineEvent::Error(err) = &e {
            // `error`, not `message`: a field of that name would be taken
            // for the event's own message. Written through the log's path
            // rewriting, like every error text.
            tracing::warn!(code = %err.code, error = %err.message, "error reported to the user");
        }
        (self.sink)(e);
    }

    fn notify_uploader(&self) {
        if let Some(run) = lock(&self.uploader).as_ref() {
            run.handle.notify();
        }
    }

    fn add_notice(&self, message: String) {
        let mut notice = lock(&self.notice);
        *notice = Some(match notice.take() {
            Some(n) => format!("{n} {message}"),
            None => message,
        });
    }

    /// Stores settings in memory, with everything that mirrors them.
    fn store_settings(&self, next: Settings) {
        self.input_paused
            .store(!next.input_logging, Ordering::Release);
        *lock(&self.settings) = next;
    }

    /// Starts the uploader for `server_url` on the open folder, replacing a
    /// running one (enrolling again). The caller holds `uploader_swap`. The
    /// folder is bound to the server first, and a folder bound to a
    /// different server is refused: this is the one place uploads start, so
    /// nothing recorded for one server is ever sent to another. The token
    /// only ever travels into the uploader.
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
        if !self.stop_uploader() {
            anyhow::bail!(
                "the previous uploader did not stop within {} s",
                UPLOADER_STOP_TIMEOUT.as_secs()
            );
        }
        binding::bind(&core.data_dir, server_url).map_err(|why| anyhow::anyhow!(why))?;
        let uploader = {
            let _in_runtime = rt.enter();
            let mut cfg = UploaderConfig::new(server_url, token, core.journal.clone());
            // As the settings and the machine say right now; kept current
            // by `apply_upload_plan`.
            let plan = self.upload_plan(false);
            cfg.start_paused = plan.hold;
            cfg.bandwidth_limit_bytes_per_sec = Some(plan.bytes_per_sec);
            Uploader::new(cfg)?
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
            server: server_url.to_string(),
            handle,
            cancel,
            done,
            failed,
        });
        Ok(())
    }

    /// Makes the uploader match the settings as they are now: running on
    /// the open folder when the device is enrolled, the folder is (or can
    /// be) bound to that server and no backlog was knowingly left in it;
    /// stopped otherwise. Called after every change of server or data
    /// folder, outside `settings_io`; it reads the state under
    /// `uploader_swap`, so whatever order calls arrive in, the last one to
    /// run leaves the uploader as the latest settings want it.
    ///
    /// Stopping always happens. Starting only for a reason: `start` says
    /// which.
    fn settle_uploader(&self, start: StartUploader<'_>) -> Result<(), String> {
        let _swap = lock(&self.uploader_swap);
        let Some(core) = &self.core else {
            return Ok(());
        };
        let settings = lock(&self.settings).clone();
        let server = lock(&self.enrollment)
            .as_ref()
            .filter(|e| e.server_url == settings.server_url)
            .map(|e| e.server_url.clone());
        let left = lock(&self.pending_leave).clone();
        let wanted = server
            .filter(|server| left.is_none() && !Owner::of(&core.data_dir).conflicts_with(server));
        let Some(server) = wanted else {
            let stopped = self.stop_uploader();
            if let Some(left) = left {
                if lock(&self.recorded_leave).is_none() {
                    // Counted after the uploader stopped: what is written
                    // down is what really stays.
                    self.record_abandoned(core, &left, stopped);
                }
            }
            self.refresh_local_backlog();
            return Ok(());
        };
        // Back in a folder whose backlog was written off: say so in the
        // same journal, and stop saying it was left.
        if let Some(session) = lock(&self.recorded_leave).take() {
            let _ = core.journal.log_event(
                session,
                "backlog_resumed",
                &serde_json::json!({ "server": server, "at": now_rfc3339() }),
            );
            *lock(&self.change_notice) = None;
        }
        let running = lock(&self.uploader)
            .as_ref()
            .is_some_and(|run| run.server == server);
        let token = match start {
            StartUploader::No => return Ok(()),
            StartUploader::IfStopped if running => return Ok(()),
            StartUploader::WithToken(token) => token.to_string(),
            StartUploader::IfStopped => match self.tokens.get(&server) {
                Ok(Some(token)) => token,
                Ok(None) => {
                    return Err(
                        "the device token is missing from the credential store; enroll again in Settings".into(),
                    )
                }
                Err(e) => return Err(format!("the device token could not be read ({e:#})")),
            },
        };
        self.start_uploader(&server, &token)
            .map_err(|e| format!("{e:#}"))
    }

    fn refresh_local_backlog(&self) {
        let Some(core) = &self.core else { return };
        self.local_backlog_dirty.store(false, Ordering::Release);
        // Counted by the database: this runs with every look at the
        // disk, and a backlog can be tens of thousands of rows.
        if let Ok((segments, bytes)) = core.reads.pending_upload_totals() {
            *lock(&self.local_backlog) = (segments.min(u64::from(u32::MAX)) as u32, bytes);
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
    /// (state `Stopping`), then sets the state that follows. `guard` was
    /// armed when the state was set. Blocks until the last segment is on
    /// disk.
    ///
    /// What follows is idle, with one exception: the monitor found the
    /// recorder ended by an interruption a new session recovers from, and
    /// the restart budget allows another one. Then the state is `Resuming`
    /// with the restart pending, and there is no error to show.
    ///
    /// Nothing is left pending when the user asked to stop while the
    /// monitor was sealing, or when the app is quitting: the interruption
    /// then ends the recording quietly, as a stop would have.
    ///
    /// A suspend does not use the restart budget here: going to sleep and
    /// coming back is expected, however often it happens. It is charged
    /// later, and only if the machine turns out not to have slept (see
    /// `tick_pass`). Whether it slept is taken from two places, because
    /// the interruption is often only dealt with after the resume: the
    /// recorder's own account of the sleep it saw (`StopOutcome::slept`),
    /// and the clocks from before the seal onwards.
    ///
    /// Returns the sentence about what ended the recording, if there is
    /// one; it becomes `last_error` in the same step that sets the next
    /// state, so it can never replace what a start made right afterwards
    /// has cleared.
    fn finish_stop(
        &self,
        active: Box<dyn ActiveRecorder>,
        guard: TransitionGuard<'_>,
        by: StoppedBy,
    ) -> Finished {
        let previous = active.session_id();
        // Read before the seal, which can take seconds: a suspend is
        // announced a moment before the machine sleeps, so it may sleep
        // while the last segment is being written. A reading taken after
        // the seal would then be from after the resume, and a pending
        // restart measuring from it would never see that sleep.
        //
        // Everything a pending restart times is counted from here, so
        // also the pause before the first attempt (`first_delay`, and the
        // 20 s of a suspend with no sleep): from when the interruption
        // was noticed, not from the end of the seal. A seal that takes
        // longer than the pause is followed by the attempt at once; if
        // the display is not back by then, the attempt fails and is
        // repeated like any other.
        let now = self.backend.clocks();
        let asked = by.asked_reason();
        let outcome = match catch_unwind(AssertUnwindSafe(|| active.stop_because(asked))) {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(e)) => StopOutcome {
                reason: StopReason::Error,
                error: Some(format!("{e:#}")),
                slept: Duration::ZERO,
            },
            Err(payload) => StopOutcome {
                reason: StopReason::Error,
                error: Some(format!(
                    "{}; anything left unsealed is repaired the next time segcap starts",
                    panic_reason(payload)
                )),
                slept: Duration::ZERO,
            },
        };
        let reason = outcome.reason;
        // What a launch that resumes would say this session ended for.
        self.intent.session_ended(previous, reason.as_str());
        tracing::info!(
            session = %previous,
            reason = %reason,
            by = by.name(),
            error = outcome.error.as_deref().unwrap_or(""),
            slept_ms = outcome.slept.as_millis() as u64,
            "recording stopped"
        );
        let interrupted = reason.restartable();
        // Sleep the recorder saw before this point (it noticed the
        // interruption only after the machine was back).
        let slept = outcome.slept;
        let policy = &self.restart_policy;
        let mut code = "recorder_failed";
        let message;
        // What a hold by the disk tells the user. Worked out before the
        // state lock is taken; it is not an error of the recording and
        // does not become `last_error`.
        let mut held = match by {
            StoppedBy::Disk(block) => Some(self.disk_message(block)),
            _ => None,
        };
        {
            let mut rec = lock(&self.rec);
            let mut next = RecorderState::Idle;
            // A stop the user asked for while the monitor was sealing.
            let stop_requested = std::mem::take(&mut rec.stop_requested);
            rec.monitor_sealing = false;
            message = match (by, outcome.error) {
                // The user stopped it. That the machine was about to sleep
                // (or the display had just gone) is nothing to report, and
                // nothing restarts against the user's stop.
                (StoppedBy::User | StoppedBy::System(_), _) if interrupted => None,
                (StoppedBy::User | StoppedBy::System(_), None) => None,
                (StoppedBy::User | StoppedBy::System(_), Some(error)) => Some(format!(
                    "The recording ended with an error: {error}. Everything recorded before it was kept."
                )),
                // The user's stop arrived while this was sealing, or the
                // app is quitting: the recording is over, quietly.
                (StoppedBy::Monitor, _)
                    if interrupted && (stop_requested || self.gate.quitting()) =>
                {
                    None
                }
                (StoppedBy::Monitor, _) if interrupted => {
                    let free = reason == StopReason::Suspend;
                    if free || rec.budget.try_take(now.awake, policy) {
                        rec.pending = Some(
                            PendingRestart::new(reason, previous, now, policy, !free)
                                .slept_before(slept),
                        );
                        next = RecorderState::Resuming;
                        None
                    } else {
                        code = "restart_budget_exhausted";
                        Some(restart::budget_message(reason, policy))
                    }
                }
                (StoppedBy::Monitor, error) => Some(format!(
                    "Recording stopped because of an error: {}. Everything recorded before it was kept.",
                    error.unwrap_or_else(|| "the capture pipeline stopped unexpectedly".into())
                )),
                // The user's stop arrived while this was sealing, or the
                // app is quitting: over, quietly, and nothing is held.
                (StoppedBy::Disk(_), _) if stop_requested || self.gate.quitting() => {
                    held = None;
                    None
                }
                // Sealed like a stop by the user, and held: it starts
                // again when there is room (`disk_pass`).
                (StoppedBy::Disk(block), _) => {
                    rec.disk_hold = Some(DiskHold {
                        block,
                        previous: Some(previous),
                        in_flight: false,
                    });
                    next = RecorderState::Resuming;
                    code = block.code();
                    None
                }
            };
            rec.state = next;
            rec.last_error = message.clone();
            if let Some(v) = rec.view.as_mut() {
                v.live = false;
                v.stopped_after = Some(v.started.elapsed());
            }
        }
        guard.disarm();
        // The state is settled and no lock is held: say so now. The journal
        // reads below can be slow, and nothing in them may delay or lose
        // the error. A user's stop returns its error instead.
        if let (StoppedBy::Monitor, Some(message)) = (by, &message) {
            self.emit(EngineEvent::Error(EngineError {
                code: code.into(),
                message: message.clone(),
            }));
        }
        if let Some(message) = held {
            self.emit(EngineEvent::Error(EngineError {
                code: code.into(),
                message,
            }));
        }
        self.emit(EngineEvent::StateChanged);
        self.refresh_tiles();
        self.refresh_local_backlog();
        // The session changed state: let the server know soon.
        self.notify_uploader();
        Finished { message }
    }

    /// What must hold before a recording may begin, checked under
    /// `settings_io`: a change of server or data folder is committed under
    /// the same lock after checking that nothing records (and `resuming`
    /// counts as recording there), so a recording can never begin in the
    /// middle of one. An automatic restart passes the same checks as a
    /// start by the user.
    fn start_gates(&self, core: &Core, settings: &Settings) -> EngineResult<()> {
        self.folder_gates(core, settings)?;
        // Looked at now, not taken from the last pass of the monitor.
        let facts = self.read_disk();
        let limits = settings.storage.limits();
        if let Some(block) = limits.verdict(facts) {
            return Err(EngineFailure::Storage(disk::refusal(
                block,
                limits,
                facts,
                self.backlog_wait(),
            )));
        }
        Ok(())
    }

    /// The part of [`Self::start_gates`] that is about the data folder
    /// and the server, and not about how full the disk is.
    fn folder_gates(&self, core: &Core, settings: &Settings) -> EngineResult<()> {
        if let Some(restart) = self.restart_required(settings) {
            // Recording into the old folder now would leave those
            // segments behind at the next start.
            return Err(EngineFailure::Busy(format!(
                "The data folder or server was changed. {restart}"
            )));
        }
        // What is recorded here is uploaded to the server the folder
        // belongs to: never record for one server into another's.
        if !settings.server_url.is_empty() {
            let server = &settings.server_url;
            let folder = core.data_dir.display();
            match Owner::of(&core.data_dir) {
                Owner::Server(bound) if bound != *server => {
                    return Err(EngineFailure::Invalid(format!(
                        "The data folder {folder} holds recordings for {bound}, but this device is enrolled with {server}. Choose a different data folder in Settings, then restart segcap."
                    )))
                }
                Owner::Unknown(why) => {
                    return Err(EngineFailure::Invalid(format!(
                        "{why} Choose a different data folder in Settings, then restart segcap."
                    )))
                }
                Owner::Nobody | Owner::Server(_) => {}
            }
        }
        Ok(())
    }

    /// Starts a recorder with `settings` and describes its session. Can
    /// take seconds. No lock is held.
    fn launch(
        self: &Arc<Self>,
        core: &Core,
        settings: &Settings,
    ) -> anyhow::Result<(Box<dyn ActiveRecorder>, SessionView)> {
        let mut cfg = recorder_config(&core.data_dir, core.journal.clone(), settings);
        // A pause made from here on is seen when the pipeline goes live,
        // before the recorder's input thread exists.
        cfg.input_logging_pause_request = Some(self.input_paused.clone());
        let weak: Weak<Inner> = Arc::downgrade(self);
        cfg.on_sealed = Some(Box::new(move |sealed| {
            if let Some(inner) = weak.upgrade() {
                inner.on_sealed(&sealed);
            }
        }));
        let active = catch_unwind(AssertUnwindSafe(|| self.backend.start(cfg)))
            .unwrap_or_else(|payload| Err(anyhow::anyhow!(panic_reason(payload))))
            .inspect_err(
                |e| tracing::error!(error = %format!("{e:#}"), "recording could not start"),
            )?;
        let stats = active.stats();
        let id = active.session_id();
        // The session's own frame rate: a software encoder limit can make
        // it lower than the setting.
        let fps = core
            .reads
            .session(id)
            .ok()
            .flatten()
            .map(|row| row.meta.fps)
            .filter(|fps| *fps > 0)
            .unwrap_or(settings.fps);
        tracing::info!(
            session = %id,
            fps,
            input_logging = settings.input_logging,
            blocklist_rules = settings.redaction.blocklist.len(),
            allow_only = settings.redaction.allow_only,
            data_dir = %core.data_dir.display(),
            "recording started"
        );
        let view = SessionView {
            id,
            started: Instant::now(),
            fps,
            continued: None,
            current: stats.current_segment,
            tiles: Vec::new(),
            stats,
            live: true,
            stopped_after: None,
        };
        Ok((active, view))
    }

    /// Makes a recorder that has just started the live one. The caller
    /// holds the `rec` lock, which a later input logging toggle also takes.
    ///
    /// The recorder was configured from a snapshot taken before a start
    /// that can take seconds. A pause made meanwhile was seen through the
    /// shared flag when the pipeline went live, but a resume was not, and
    /// neither was a pause followed by a resume (the snapshot and the
    /// current choice agree, the recorder is paused). So the recorder is
    /// always told the current choice.
    fn go_live(&self, rec: &mut Rec, active: Box<dyn ActiveRecorder>, view: SessionView) {
        // The same goes for the programs that are never recorded: the
        // list may have changed while the recorder was starting.
        let (logging, rules) = {
            let settings = lock(&self.settings);
            (settings.input_logging, settings.redaction.clone())
        };
        active.set_redaction_rules(&rules);
        active.set_input_logging(logging);
        // The session a launch would continue if this process ended now.
        self.session_live(view.id);
        rec.view = Some(view);
        rec.active = Some(active);
        rec.state = RecorderState::Recording;
    }

    /// Session `id` records: what a launch that resumes continues
    /// (`intent`).
    fn session_live(&self, id: SessionId) {
        if let Some(core) = self.core.as_ref() {
            self.intent.session_live(id, &core.data_dir);
        }
    }

    /// A start by the user.
    fn start_by_user(self: &Arc<Self>) -> EngineResult<()> {
        self.start_idle(None)
    }

    /// Starts a recording from idle. `resumed` is set when it is the
    /// launch that starts it ([`Engine::resume_on_launch`]): the sentence
    /// the session shows about it, and the session it continues.
    fn start_idle(self: &Arc<Self>, resumed: Option<Resumed>) -> EngineResult<()> {
        let core = self.core()?;
        let settings;
        {
            let _io = lock(&self.settings_io);
            settings = lock(&self.settings).clone();
            self.start_gates(core, &settings)?;
            let mut rec = lock(&self.rec);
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
                RecorderState::Resuming => {
                    return Err(EngineFailure::Busy(
                        "The recording is about to restart on its own. Stop it first to start one by hand."
                            .into(),
                    ))
                }
            }
            rec.state = RecorderState::Starting;
            rec.last_error = None;
            // A start replaces whatever was waiting to start.
            rec.set_aside = None;
            // The strip belongs to the session that is about to exist.
            rec.view = None;
        }
        let guard = TransitionGuard::arm(self, START_INTERNAL_ERROR);
        self.emit(EngineEvent::StateChanged);
        match self.launch(core, &settings) {
            Ok((active, mut view)) => {
                // Named before the journal says what it continues: a
                // process killed in between must not leave the next
                // launch continuing the older session as well.
                self.session_live(view.id);
                if let Some(resumed) = resumed {
                    view.continued = Some(resumed.notice.into());
                    let at = now_rfc3339();
                    // The link to the session the app was recording when
                    // it last ended, as an automatic restart writes it.
                    if let Some((previous, reason)) = resumed.continues {
                        let _ = core.journal.log_event(
                            view.id,
                            "session_continues",
                            &serde_json::json!({
                                "previous_session_id": previous.to_string(),
                                "reason": reason,
                                "at": at,
                            }),
                        );
                    }
                    let _ = core.journal.log_event(
                        view.id,
                        "resumed_on_launch",
                        &serde_json::json!({ "at": at }),
                    );
                }
                self.go_live(&mut lock(&self.rec), active, view);
                guard.disarm();
                // From here on the recording is meant to run until the
                // user stops it.
                self.intent.started(unix_now());
                self.refresh_tiles();
                // A new session to register with the server.
                self.notify_uploader();
                Ok(())
            }
            Err(e) => {
                let message = format!("Recording could not start: {e:#}");
                {
                    let mut rec = lock(&self.rec);
                    rec.state = RecorderState::Idle;
                    rec.last_error = Some(message.clone());
                }
                guard.disarm();
                Err(EngineFailure::Internal(message))
            }
        }
    }

    /// One attempt at the pending restart, on the monitor thread. The
    /// state is `Resuming` with the restart marked in flight, and stays so
    /// for the attempt. Every way out leaves a definite state:
    ///
    /// - the new session records (`Recording`), and its journal names the
    ///   session it continues;
    /// - the recorder could not start: the restart stays pending and is
    ///   tried again later, until the policy gives up (`Idle`, with the
    ///   reason);
    /// - a gate refuses (the data folder or server was changed
    ///   meanwhile): `Idle`, with the gate's reason;
    /// - the user stopped in the meantime (the pending restart is gone and
    ///   the state is `Stopping`): whatever was started is sealed at once,
    ///   and the state is `Idle` without an error.
    ///
    /// `_permit` is the exit gate's permit for this start, held until the
    /// attempt has ended. If the app begins to quit or to install an
    /// update while the recorder is starting, whoever closed the gate
    /// waits for the permit and then seals the session this attempt
    /// started, exactly as it would for a start by the user.
    fn restart_attempt(self: &Arc<Self>, _permit: StartPermit) {
        let guard = TransitionGuard::arm(self, START_INTERNAL_ERROR);
        // Ends the attempt in `Idle`. `message` is dropped when the user
        // has cancelled: they asked for idle and got it.
        let end = |guard: TransitionGuard<'_>, code: &str, message: String| {
            let shown = {
                let mut rec = lock(&self.rec);
                let cancelled = rec.pending.take().is_none();
                // Who cancelled this attempt is of no use to the next.
                rec.cancelled_by = None;
                rec.state = RecorderState::Idle;
                if !cancelled {
                    rec.last_error = Some(message.clone());
                }
                !cancelled
            };
            guard.disarm();
            if shown {
                self.emit(EngineEvent::Error(EngineError {
                    code: code.into(),
                    message,
                }));
            }
            self.emit(EngineEvent::StateChanged);
        };
        let Some(core) = self.core.as_ref() else {
            // Cannot happen (a session was recorded), but must not stick.
            return end(
                guard,
                "restart_refused",
                "Recording was not restarted: the data folder is not available.".into(),
            );
        };
        let settings;
        let gate = {
            let _io = lock(&self.settings_io);
            settings = lock(&self.settings).clone();
            match self.start_gates(core, &settings) {
                Err(refused) => Err(format!("Recording was not restarted. {refused}")),
                Ok(()) => match lock(&self.rec).pending.as_ref() {
                    Some(pending) => Ok((pending.reason, pending.previous)),
                    // Cancelled by the user: nothing to say.
                    None => Err(String::new()),
                },
            }
        };
        let (reason, previous) = match gate {
            Ok(pending) => pending,
            Err(message) => return end(guard, "restart_refused", message),
        };
        match self.launch(core, &settings) {
            Ok((active, mut view)) => {
                // It records, if only for a moment: a launch that resumes
                // continues this session, also when it is sealed at once
                // below. Named before the link is written, so a process
                // killed in between never leaves the next launch
                // continuing the older session too.
                self.session_live(view.id);
                // The link between the two sessions, for whoever reads the
                // recording later: this one continues that one. Written
                // before the session is shown as recording, so nobody who
                // sees the new session can miss it; it is just as true of
                // a session that is sealed at once below.
                let _ = core.journal.log_event(
                    view.id,
                    "session_continues",
                    &serde_json::json!({
                        "previous_session_id": previous.to_string(),
                        "reason": reason.as_str(),
                        "at": now_rfc3339(),
                    }),
                );
                let mut rec = lock(&self.rec);
                if rec.pending.take().is_none() {
                    // Stopped by the user (or a seal for them) while this
                    // was starting.
                    rec.view = Some(view);
                    let by = rec.cancelled_by.take().unwrap_or(StoppedBy::User);
                    drop(rec);
                    // The seal records why it ended.
                    self.finish_stop(active, guard, by);
                    return;
                }
                view.continued = Some(restart::resumed_notice(reason));
                rec.last_error = None;
                self.go_live(&mut rec, active, view);
                drop(rec);
                guard.disarm();
                self.refresh_tiles();
                self.notify_uploader();
                self.emit(EngineEvent::StateChanged);
            }
            Err(e) => {
                let now = self.backend.clocks();
                let retry = {
                    let mut rec = lock(&self.rec);
                    match rec.pending.as_mut() {
                        Some(p) => p.attempt_failed(now, &self.restart_policy),
                        None => false,
                    }
                };
                if retry {
                    // Still `Resuming`; the next try comes after a pause.
                    guard.disarm();
                    return;
                }
                end(
                    guard,
                    "restart_failed",
                    restart::gave_up_message(reason, &format!("{e:#}")),
                );
            }
        }
    }

    /// Whether an uploader runs: the backlog is on its way somewhere.
    /// Reads the system's proxy settings and puts them in force for
    /// every request (see `segcap_uploader::proxy`), at launch and when
    /// they changed since. Returns what in them is not supported, as
    /// sentences.
    fn refresh_proxy(&self, first: bool) -> Vec<String> {
        let (system, auto) = self.host.proxy();
        if !first && *segcap_uploader::proxy::current().system() == system {
            return Vec::new();
        }
        let plan = segcap_uploader::proxy::configure(system, auto);
        plan.unsupported().iter().map(|u| u.message()).collect()
    }

    fn upload_facts(&self, token_refused: bool) -> UploadFacts {
        let (metered, on_battery) = *lock(&self.conditions);
        UploadFacts {
            token_refused,
            metered,
            on_battery,
        }
    }

    fn upload_plan(&self, token_refused: bool) -> uploads::UploadPlan {
        let settings = lock(&self.settings).uploads;
        uploads::plan(&settings, self.upload_facts(token_refused))
    }

    /// Tells the running uploader what the settings and the machine say
    /// now: whether segment uploads are held, and the cap.
    fn apply_upload_plan(&self) {
        let plan = self.upload_plan(false);
        if let Some(run) = lock(&self.uploader).as_ref() {
            run.handle.set_limits(UploadLimits {
                paused: plan.hold,
                bytes_per_sec: plan.bytes_per_sec,
            });
        }
    }

    /// Looks at the network and the power every [`CONDITIONS_EVERY`]
    /// ticks, and adjusts the uploads when either changed.
    fn conditions_pass(&self, n: u32) {
        if !n.is_multiple_of(CONDITIONS_EVERY) {
            return;
        }
        let now = (self.host.metered(), self.host.on_battery());
        let changed = std::mem::replace(&mut *lock(&self.conditions), now) != now;
        // Applied every time, not only on a change: an uploader that
        // started in between is told too.
        self.apply_upload_plan();
        if changed {
            self.emit(EngineEvent::StateChanged);
        }
    }

    /// Looks at the disk: the free space of the data volume and the size
    /// of the backlog, counted from the journal. Remembered for the
    /// status.
    fn read_disk(&self) -> DiskFacts {
        let Some(core) = &self.core else {
            return DiskFacts::default();
        };
        self.refresh_local_backlog();
        let facts = DiskFacts {
            free_bytes: self.host.free_space(&core.data_dir),
            backlog_bytes: lock(&self.local_backlog).1,
        };
        *lock(&self.disk) = facts;
        facts
    }

    /// A start that was meant to happen on its own (at launch, after a
    /// shutdown that was called off) was refused for lack of room, with
    /// `message`. The recording is held like one the disk interrupted
    /// and starts when there is room; the user is told once. Returns
    /// whether a recording now waits or runs; `None` when the disk is
    /// not what refuses any more.
    fn wait_for_disk(&self, message: &str) -> Option<bool> {
        let block = self.disk_block()?;
        {
            let mut rec = lock(&self.rec);
            if rec.state != RecorderState::Idle {
                return Some(true);
            }
            rec.disk_hold = Some(DiskHold {
                block,
                previous: None,
                in_flight: false,
            });
            rec.state = RecorderState::Resuming;
            rec.last_error = None;
        }
        self.intent.started(unix_now());
        self.emit(EngineEvent::Error(EngineError {
            code: block.code().into(),
            message: message.into(),
        }));
        self.emit(EngineEvent::StateChanged);
        Some(true)
    }

    /// Which line the last look at the disk found crossed, if any.
    fn disk_block(&self) -> Option<DiskBlock> {
        let limits = lock(&self.settings).storage.limits();
        limits.verdict(*lock(&self.disk))
    }

    /// The sentence for a recording the disk holds back, from the last
    /// look at the disk.
    fn disk_message(&self, block: DiskBlock) -> String {
        let limits = lock(&self.settings).storage.limits();
        disk::message(block, limits, *lock(&self.disk), self.backlog_wait())
    }

    /// What the backlog is waiting for right now, for the sentences
    /// about a backlog over its limit.
    fn backlog_wait(&self) -> BacklogWait {
        let settings = lock(&self.settings).uploads;
        let (enrolled, token_refused, refused_sessions) = match lock(&self.uploader).as_ref() {
            Some(run) => {
                let stats = run.handle.stats();
                let up = stats.borrow();
                (
                    true,
                    up.auth_rejected.is_some(),
                    up.parked_sessions.len().min(u32::MAX as usize) as u32,
                )
            }
            None => (false, self.token_missing.load(Ordering::Acquire), 0),
        };
        let waiting = uploads::plan(&settings, self.upload_facts(token_refused)).waiting;
        BacklogWait::of(enrolled, waiting, refused_sessions)
    }

    /// The disk's part of a monitor pass, every [`DISK_EVERY`] ticks.
    ///
    /// A recording that runs while the data volume is under its floor or
    /// the backlog over its quota is stopped the way the user stops one:
    /// the open segment is sealed and nothing is deleted. It is then held
    /// (state `Resuming`, with `Rec::disk_hold` set), and this pass starts
    /// it again, in a new session, once [`disk::DiskLimits::clear`] says
    /// there is room. That start goes through the exit gate like every
    /// other. Stop cancels a hold.
    fn disk_pass(self: &Arc<Self>, n: u32) {
        if !n.is_multiple_of(DISK_EVERY) {
            return;
        }
        let Some(core) = self.core.as_ref() else {
            return;
        };
        let facts = self.read_disk();
        let limits = lock(&self.settings).storage.limits();
        let over = {
            let mut rec = lock(&self.rec);
            match limits.verdict(facts) {
                Some(block) if rec.state == RecorderState::Recording && rec.active.is_some() => {
                    rec.state = RecorderState::Stopping;
                    // A stop by the user that arrives during the seal is
                    // remembered, and then nothing is held.
                    rec.monitor_sealing = true;
                    rec.stop_requested = false;
                    rec.active.take().map(|active| (active, block))
                }
                _ => None,
            }
        };
        if let Some((active, block)) = over {
            let guard = TransitionGuard::arm(self, STOP_INTERNAL_ERROR);
            self.emit(EngineEvent::StateChanged);
            self.finish_stop(active, guard, StoppedBy::Disk(block));
            return;
        }

        enum Due {
            No,
            Go(StartPermit),
            Cancelled,
        }
        let due = {
            let mut guard = lock(&self.rec);
            let rec = &mut *guard;
            match rec.disk_hold.as_mut() {
                Some(hold) if rec.state == RecorderState::Resuming && !hold.in_flight => {
                    if !limits.clear(facts) {
                        // Which line is crossed can change while held.
                        if let Some(block) = limits.verdict(facts) {
                            hold.block = block;
                        }
                        Due::No
                    } else {
                        match self.gate.enter_start() {
                            Err(Leaving::Quitting) => {
                                rec.disk_hold = None;
                                rec.state = RecorderState::Idle;
                                Due::Cancelled
                            }
                            // Held a little longer; the installer's seal
                            // cancels it like a pending restart.
                            Err(_) => Due::No,
                            Ok(permit) => {
                                hold.in_flight = true;
                                rec.cancelled_by = None;
                                Due::Go(permit)
                            }
                        }
                    }
                }
                _ => Due::No,
            }
        };
        match due {
            Due::No => {}
            Due::Cancelled => self.emit(EngineEvent::StateChanged),
            Due::Go(permit) => self.resume_from_hold(core, permit),
        }
    }

    /// Starts recording again after a hold by the disk, on the monitor
    /// thread. The state is `Resuming` with the hold marked in flight.
    /// Like a restart attempt, every way out leaves a definite state: the
    /// new session records and names the one it continues; a gate or the
    /// recorder refuses and the state is `Idle` with the reason; or the
    /// user stopped meanwhile (the hold is gone), whatever was started is
    /// sealed at once and the state is `Idle` without an error.
    fn resume_from_hold(self: &Arc<Self>, core: &Core, _permit: StartPermit) {
        let guard = TransitionGuard::arm(self, START_INTERNAL_ERROR);
        let end = |guard: TransitionGuard<'_>, code: &str, message: String| {
            let shown = {
                let mut rec = lock(&self.rec);
                let cancelled = rec.disk_hold.take().is_none();
                rec.cancelled_by = None;
                rec.state = RecorderState::Idle;
                if !cancelled {
                    rec.last_error = Some(message.clone());
                }
                !cancelled
            };
            guard.disarm();
            if shown {
                self.emit(EngineEvent::Error(EngineError {
                    code: code.into(),
                    message,
                }));
            }
            self.emit(EngineEvent::StateChanged);
        };
        let settings;
        let gate = {
            let _io = lock(&self.settings_io);
            settings = lock(&self.settings).clone();
            match self.folder_gates(core, &settings) {
                Err(refused) => Err(format!("Recording was not restarted. {refused}")),
                Ok(()) => match lock(&self.rec).disk_hold.as_ref() {
                    Some(hold) => Ok((hold.block, hold.previous)),
                    None => Err(String::new()),
                },
            }
        };
        let (block, previous) = match gate {
            Ok(hold) => hold,
            Err(message) => return end(guard, "restart_refused", message),
        };
        match self.launch(core, &settings) {
            Ok((active, mut view)) => {
                // As for a restart: what a launch continues, named before
                // the link is written.
                self.session_live(view.id);
                if let Some(previous) = previous {
                    let _ = core.journal.log_event(
                        view.id,
                        "session_continues",
                        &serde_json::json!({
                            "previous_session_id": previous.to_string(),
                            "reason": block.continue_reason(),
                            "at": now_rfc3339(),
                        }),
                    );
                }
                let mut rec = lock(&self.rec);
                if rec.disk_hold.take().is_none() {
                    // Stopped by the user (or a seal for them) while this
                    // was starting.
                    rec.view = Some(view);
                    let by = rec.cancelled_by.take().unwrap_or(StoppedBy::User);
                    drop(rec);
                    self.finish_stop(active, guard, by);
                    return;
                }
                view.continued = Some(block.resumed_notice().into());
                rec.last_error = None;
                self.go_live(&mut rec, active, view);
                drop(rec);
                guard.disarm();
                self.refresh_tiles();
                self.notify_uploader();
                self.emit(EngineEvent::StateChanged);
            }
            Err(e) => end(
                guard,
                "restart_failed",
                format!(
                    "Recording could not continue after there was room on the disk again: {e:#}. Everything recorded before was kept. Press Record to try again."
                ),
            ),
        }
    }

    /// One monitor pass. A panic in it (a recorder's counters, a journal
    /// read) ends this pass, not the monitor: the next pass runs as usual.
    fn tick(self: &Arc<Self>, n: u32) {
        let _ = catch_unwind(AssertUnwindSafe(|| self.tick_pass(n)));
        self.conditions_pass(n);
        // A laptop changes networks: the proxy settings are read again
        // once a minute.
        if n.is_multiple_of(PROXY_EVERY) {
            for note in self.refresh_proxy(false) {
                self.add_notice(note);
            }
        }
        // A recording that ended for good on its own takes the intent to
        // record with it (see `intent`). One that waits to restart is
        // `resuming`, not idle, and one sealed because the app is on its
        // way out is held.
        let idle = lock(&self.rec).state == RecorderState::Idle;
        if idle {
            if self.gate.leaving().is_none() {
                self.intent.idle();
            }
        } else {
            // Still meant to run: said on disk about once an hour, so an
            // intent can be told from one that is weeks old.
            self.intent.confirm(unix_now());
        }
    }

    fn tick_pass(self: &Arc<Self>, n: u32) {
        // 1. A recorder that ended on its own: seal what it has. What
        //    ended it decides between idle and a pending restart.
        let failed = {
            let mut rec = lock(&self.rec);
            let failed = rec.state == RecorderState::Recording
                && rec.active.as_ref().is_some_and(|a| a.is_failed());
            if failed {
                rec.state = RecorderState::Stopping;
                rec.monitor_sealing = true;
                rec.stop_requested = false;
                rec.active.take()
            } else {
                None
            }
        };
        if let Some(active) = failed {
            // Armed before anything else can fail: `stopping` never sticks.
            let guard = TransitionGuard::arm(self, STOP_INTERNAL_ERROR);
            self.emit(EngineEvent::StateChanged);
            // Emits the error, if there is one, and the new state.
            self.finish_stop(active, guard, StoppedBy::Monitor);
        }

        // 1a. The disk: a recording over one of its lines is sealed and
        //     held, and a held one starts again when there is room.
        self.disk_pass(n);

        // 1b. A pending restart whose moment has come. Looked at on every
        //     pass: this is also how the machine sleeping and coming back
        //     is noticed.
        //
        //     The restart is a start like any other, so it asks the exit
        //     gate. While an update is being installed it is held: it
        //     stays pending and is looked at again on the next pass. The
        //     installer's seal cancels it; if the install is given up
        //     after that, the app starts recording again itself
        //     (`shell::resume_after_install`). While the app is quitting
        //     it is cancelled: nothing starts any more.
        enum Due {
            No,
            Go(StartPermit),
            Cancelled,
            Exhausted(String),
            /// The disk has no room: the restart becomes a hold.
            Held(DiskBlock),
        }
        // No restart is attempted while the disk says stop: the restart
        // waits as a hold and goes ahead when there is room again.
        let disk_block = self.disk_block();
        let due = {
            let now = self.backend.clocks();
            let policy = &self.restart_policy;
            let mut guard = lock(&self.rec);
            let rec = &mut *guard;
            let due = match rec.pending.as_mut() {
                Some(p) if rec.state == RecorderState::Resuming => {
                    // Asked on every pass: `ready` also follows the clocks.
                    if !p.ready(now, policy) {
                        Due::No
                    } else if let Some(block) = disk_block {
                        Due::Held(block)
                    } else {
                        match self.gate.enter_start() {
                            Err(Leaving::Installing | Leaving::SessionEnding) => Due::No,
                            Err(Leaving::Quitting) => Due::Cancelled,
                            // A suspend notice after which the machine
                            // never slept is not the expected kind: it
                            // counts against the budget like any other
                            // interruption.
                            Ok(_) if p.owes_budget() && !rec.budget.try_take(now.awake, policy) => {
                                Due::Exhausted(restart::budget_message(p.reason, policy))
                            }
                            Ok(permit) => {
                                p.charged();
                                p.in_flight = true;
                                // Only a stop during this attempt says
                                // who cancelled it.
                                rec.cancelled_by = None;
                                Due::Go(permit)
                            }
                        }
                    }
                }
                _ => Due::No,
            };
            match &due {
                Due::Cancelled => {
                    rec.pending = None;
                    rec.state = RecorderState::Idle;
                }
                Due::Exhausted(message) => {
                    rec.pending = None;
                    rec.state = RecorderState::Idle;
                    rec.last_error = Some(message.clone());
                }
                Due::Held(block) => {
                    let previous = rec.pending.take().map(|p| p.previous);
                    rec.disk_hold = Some(DiskHold {
                        block: *block,
                        previous,
                        in_flight: false,
                    });
                }
                Due::No | Due::Go(_) => {}
            }
            due
        };
        match due {
            Due::No => {}
            Due::Go(permit) => self.restart_attempt(permit),
            Due::Cancelled => self.emit(EngineEvent::StateChanged),
            Due::Held(block) => {
                self.emit(EngineEvent::Error(EngineError {
                    code: block.code().into(),
                    message: self.disk_message(block),
                }));
                self.emit(EngineEvent::StateChanged);
            }
            Due::Exhausted(message) => {
                self.emit(EngineEvent::Error(EngineError {
                    code: "restart_budget_exhausted".into(),
                    message,
                }));
                self.emit(EngineEvent::StateChanged);
            }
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
        let (uploading, token_refused) = match lock(&self.uploader).as_ref() {
            Some(run) => {
                run.handle.set_host_metrics(metrics);
                (true, run.handle.stats().borrow().auth_rejected.is_some())
            }
            None => (false, false),
        };
        // The server no longer accepts this device: said once, when it
        // is found out. The status keeps saying it until the device is
        // enrolled again.
        if token_refused
            != self
                .told_needs_enrollment
                .swap(token_refused, Ordering::AcqRel)
        {
            if token_refused {
                self.emit(EngineEvent::Error(EngineError {
                    code: UploadWait::NeedsEnrollment.code().into(),
                    message: UploadWait::NeedsEnrollment.message().into(),
                }));
            }
            self.emit(EngineEvent::StateChanged);
        }
        if !uploading
            && (self.local_backlog_dirty.load(Ordering::Acquire)
                || n.is_multiple_of(LOCAL_BACKLOG_EVERY))
        {
            self.refresh_local_backlog();
        }
    }

    /// Cancels the running uploader and waits for it to end. False if one
    /// was still running after [`UPLOADER_STOP_TIMEOUT`]; it stays
    /// cancelled, and no other uploader is started until it has ended. The
    /// caller holds `uploader_swap`. The `uploader` lock is not held during
    /// the wait, so status reads are never blocked.
    fn stop_uploader(&self) -> bool {
        let deadline = Instant::now() + UPLOADER_STOP_TIMEOUT;
        let ended = |done: &mpsc::Receiver<()>| {
            // A closed channel also means the task is gone.
            !matches!(
                done.recv_timeout(deadline.saturating_duration_since(Instant::now())),
                Err(mpsc::RecvTimeoutError::Timeout)
            )
        };
        // One that an earlier stop gave up waiting for.
        let earlier = lock(&self.winding_down).take();
        if let Some(done) = earlier {
            if !ended(&done) {
                *lock(&self.winding_down) = Some(done);
                return false;
            }
        }
        let old = lock(&self.uploader).take();
        let Some(run) = old else { return true };
        run.cancel.cancel();
        if !ended(&run.done) {
            *lock(&self.winding_down) = Some(run.done);
            return false;
        }
        true
    }

    /// Changes the settings in memory, applies a changed input logging
    /// choice to the live recorder, then writes the file, all under
    /// `settings_io`. `change` may refuse; nothing is touched then. With
    /// `keep_on_write_error` the change stays in effect when the file cannot
    /// be written; otherwise it is undone. What `change` decided besides
    /// the settings is handed to `saved`, which runs under the same lock
    /// once the file is written.
    fn update_settings<T>(
        &self,
        keep_on_write_error: bool,
        change: impl FnOnce(&Settings) -> EngineResult<(Settings, T)>,
        saved: impl FnOnce(T),
    ) -> EngineResult<Result<Settings, anyhow::Error>> {
        let _io = lock(&self.settings_io);
        let previous = lock(&self.settings).clone();
        let (next, decided) = change(&previous)?;
        self.store_settings(next.clone());
        // Before input logging: a program blocked in the same change is
        // blocked before any key is logged again.
        if next.redaction != previous.redaction {
            self.apply_redaction(&next.redaction);
        }
        self.apply_input_logging(next.input_logging);
        match store::save_settings(&self.config_dir, &next) {
            Ok(()) => {
                saved(decided);
                Ok(Ok(next))
            }
            Err(e) => {
                if !keep_on_write_error {
                    // Memory first: a recorder that is starting reads the
                    // settings, and must not see the undone value after
                    // the live one was told the old one.
                    let logging = previous.input_logging;
                    let rules =
                        (next.redaction != previous.redaction).then(|| previous.redaction.clone());
                    self.store_settings(previous);
                    if let Some(rules) = rules {
                        self.apply_redaction(&rules);
                    }
                    self.apply_input_logging(logging);
                }
                Ok(Err(e))
            }
        }
    }

    /// Segments in the open data folder that wait for `server`, as the
    /// confirmation step shows them, and the newest session among them.
    /// `None` when nothing waits.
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

    /// The server the recordings in the open folder belong to: the one the
    /// folder is bound to. A folder that is not bound yet still counts as
    /// the configured server's, since that is who it was recorded for.
    fn open_owner(&self, core: &Core, settings: &Settings) -> Owner {
        match Owner::of(&core.data_dir) {
            Owner::Nobody if !settings.server_url.is_empty() => {
                Owner::Server(settings.server_url.clone())
            }
            owner => owner,
        }
    }

    /// Decides what a save does to the data folder. Called under
    /// `settings_io`.
    ///
    /// Where the change leads is checked first: a folder that holds
    /// another server's recordings is never taken, since this device's
    /// recordings would be mixed into it. Then what it leaves: segments
    /// are only ever uploaded from the open data folder, so a change that
    /// would pull the folder from under a recording is refused, and one
    /// that would leave segments waiting for the server behind needs the
    /// user's confirmation.
    fn check_data_dir_change(
        &self,
        current: &Settings,
        wanted: &Settings,
        confirmed: bool,
    ) -> EngineResult<FolderChange> {
        let target = data_dir_of(&wanted.data_dir);
        let configured = data_dir_of(&current.data_dir);
        if target == configured {
            return Ok(FolderChange::Nothing);
        }
        let server = &current.server_url;
        if !server.is_empty() {
            match Owner::of(&target) {
                Owner::Server(bound) if bound != *server => {
                    return Err(EngineFailure::Invalid(format!(
                        "The folder {} holds recordings for {bound}, and this device is enrolled with {server}. Choose a different folder. To upload those recordings, enroll with {bound} again.",
                        target.display()
                    )))
                }
                Owner::Unknown(why) => {
                    return Err(EngineFailure::Invalid(format!(
                        "{why} Choose a different folder."
                    )))
                }
                Owner::Nobody | Owner::Server(_) => {}
            }
        }
        // With no usable folder there is nothing to strand, and choosing
        // another one is the way out.
        let Some(core) = &self.core else {
            return Ok(FolderChange::Nothing);
        };
        let folder = core.data_dir.display();
        if lock(&self.rec).state != RecorderState::Idle {
            return Err(EngineFailure::Invalid(format!(
                "Stop the recording before changing the data folder. It is being written to {folder}."
            )));
        }
        if target == core.data_dir {
            return Ok(FolderChange::Back);
        }
        // No server: nothing here is waiting to go anywhere.
        if lock(&self.enrollment).is_none() {
            return Ok(FolderChange::Nothing);
        }
        // The open folder is already being left (an earlier change waits
        // for the restart); nothing has been recorded into it since.
        if configured != core.data_dir {
            return Ok(FolderChange::Nothing);
        }
        let old_server = self.open_owner(core, current).name();
        let Some((backlog, _)) = self.backlog_at_risk(&old_server) else {
            return Ok(FolderChange::Nothing);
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
        Ok(FolderChange::Leaves(Abandoned {
            old_server,
            reason: "data_folder_changed",
            new_folder: target,
            new_server: None,
        }))
    }

    /// Decides what enrolling with `url` does to the data folder. It
    /// changes nothing itself, so it can run before the enrollment request
    /// and again (`after_request`, under `settings_io`) when the request
    /// has been answered and the result is about to be committed.
    ///
    /// A device token is for one server, and so is everything in a data
    /// folder: the folder's marker says which, not the settings file. A
    /// folder that belongs to another server is left exactly as it is and
    /// the new server gets a fresh one, backlog or not, so neither
    /// segments nor session state nor unsent journal events of the old
    /// server can reach the new one. Leaving segments that still wait to
    /// upload needs the user's confirmation.
    fn plan_server_change(
        &self,
        url: &str,
        confirmed: bool,
        after_request: bool,
    ) -> EngineResult<ServerPlan> {
        let settings = lock(&self.settings).clone();
        let configured = data_dir_of(&settings.data_dir);
        let open_owner = self
            .core
            .as_ref()
            .map(|core| self.open_owner(core, &settings));
        let open_conflict = open_owner
            .as_ref()
            .is_some_and(|owner| owner.conflicts_with(url));
        if let Some(owner) = open_owner.as_ref().filter(|_| open_conflict) {
            if lock(&self.rec).state != RecorderState::Idle {
                let previous = owner.name();
                return Err(if after_request {
                    EngineFailure::Busy(format!(
                        "A recording for {previous} started while this device was enrolling with {url}. Nothing was changed. Stop the recording, then enroll again."
                    ))
                } else {
                    EngineFailure::Invalid(format!(
                        "A recording for {previous} is in progress. Stop it before connecting to a different server."
                    ))
                });
            }
        }
        let configured_is_open = self
            .core
            .as_ref()
            .is_some_and(|core| core.data_dir == configured);
        let configured_owner = match (&open_owner, configured_is_open) {
            (Some(owner), true) => owner.clone(),
            _ => Owner::of(&configured),
        };
        if !configured_owner.conflicts_with(url) {
            return Ok(ServerPlan {
                fresh_next_to: None,
                leaves: None,
                upload_here: self.core.is_some() && !open_conflict,
                back_to_open: None,
            });
        }
        // The configured folder is another server's, but it is not in use
        // yet (the move there waits for the restart) and the folder that
        // is open is bound to this very server: the user is coming back.
        // Recording and uploading simply continue where they are; a third
        // folder would strand the backlog a second time.
        if let Some(core) = self.core.as_ref().filter(|_| !configured_is_open) {
            if matches!(Owner::of(&core.data_dir), Owner::Server(bound) if bound == url) {
                return Ok(ServerPlan {
                    fresh_next_to: None,
                    leaves: None,
                    upload_here: true,
                    back_to_open: Some(core.data_dir.clone()),
                });
            }
        }
        let old_server = configured_owner.name();
        let mut leaves = None;
        if configured_is_open {
            if let Some((backlog, _)) = self.backlog_at_risk(&old_server) {
                if !confirmed {
                    return Err(EngineFailure::NeedsConfirmation {
                        message: format!(
                            "{} recorded for {old_server} are still waiting to upload. Let them finish, or confirm leaving them in {}, before connecting to a different server.",
                            segments(backlog.pending_segments),
                            backlog.folder
                        ),
                        backlog,
                    });
                }
                leaves = Some(Abandoned {
                    old_server,
                    reason: "server_changed",
                    // Filled in when the folder is created.
                    new_folder: PathBuf::new(),
                    new_server: Some(url.to_string()),
                });
            }
        }
        Ok(ServerPlan {
            fresh_next_to: Some(configured),
            leaves,
            upload_here: false,
            back_to_open: None,
        })
    }

    /// Writes down that a backlog was knowingly left behind: an event in
    /// the journal of the folder it stays in, and a notice in status.
    /// Nothing is deleted or changed in that folder otherwise. Called with
    /// `uploader_swap` held, after the uploader was told to stop, so the
    /// count is what stays; `uploader_stopped` is false if it had not
    /// ended in time, and the notice then says the count can still shrink.
    fn record_abandoned(&self, core: &Core, left: &Abandoned, uploader_stopped: bool) {
        // Everything was uploaded in the meantime: nothing was left.
        let Some((b, session)) = self.backlog_at_risk(&left.old_server) else {
            return;
        };
        let _ = core.journal.log_event(
            session,
            "backlog_abandoned",
            &serde_json::json!({
                "reason": left.reason,
                "pending_segments": b.pending_segments,
                "pending_bytes": b.pending_bytes,
                "server": b.old_server,
                "folder": b.folder,
                "new_folder": left.new_folder.display().to_string(),
                "new_server": left.new_server,
                "uploader_stopped": uploader_stopped,
                "at": now_rfc3339(),
            }),
        );
        *lock(&self.recorded_leave) = Some(session);
        let mut message = format!(
            "{} for {} were left un-uploaded in {}. Nothing was deleted.",
            segments(b.pending_segments),
            b.old_server,
            b.folder
        );
        if !uploader_stopped {
            message.push_str(&format!(
                " Uploads to {} had not finished stopping within {} s, so a few of these may still be uploaded before segcap quits.",
                b.old_server,
                UPLOADER_STOP_TIMEOUT.as_secs()
            ));
        }
        *lock(&self.change_notice) = Some(message);
    }

    /// What has to happen before recording continues, when a change of
    /// data folder or server waits for a restart.
    fn restart_required(&self, settings: &Settings) -> Option<String> {
        let core = self.core.as_ref()?;
        let configured = data_dir_of(&settings.data_dir);
        if configured == core.data_dir {
            return None;
        }
        let folder = configured.display();
        Some(if settings.server_url.is_empty() {
            format!("Restart segcap to record into {folder}.")
        } else {
            format!(
                "Restart segcap to record into {folder} for {}.",
                settings.server_url
            )
        })
    }

    /// Memory first, then the live recorder, the file last: a pause takes
    /// effect even if the settings file cannot be written, and a recording
    /// that is still starting sees it through `input_paused`. Returns the
    /// new choice.
    fn change_input_logging(&self, choose: impl FnOnce(bool) -> bool) -> EngineResult<bool> {
        let mut enabled = false;
        let saved = self.update_settings(
            true,
            |current| {
                enabled = choose(current.input_logging);
                let next = Settings {
                    input_logging: enabled,
                    ..current.clone()
                };
                Ok((next, ()))
            },
            |()| {},
        )?;
        match saved {
            Ok(_) => Ok(enabled),
            Err(e) => Err(EngineFailure::Internal(format!(
                "Input logging is now {}, but the choice could not be saved: {e:#}",
                if enabled { "on" } else { "paused" }
            ))),
        }
    }

    /// Makes an enrollment the server has just granted the device's own:
    /// token, settings and enrollment record, and the data folder that
    /// goes with the server. All of it under `settings_io`, after asking
    /// [`Self::plan_server_change`] again: the request can take as long as
    /// its timeout, and a recording may have started or segments been
    /// sealed since the first answer. `start_recording` takes the same
    /// lock, so nothing begins to record while this runs. On any failure
    /// everything is put back as it was.
    fn commit_enrollment(
        &self,
        enrollment: &Enrollment,
        token: &str,
        confirmed: bool,
    ) -> EngineResult<()> {
        let url = &enrollment.server_url;
        let _io = lock(&self.settings_io);
        let plan = self.plan_server_change(url, confirmed, true)?;
        let previous = lock(&self.settings).clone();
        let mut next = Settings {
            server_url: url.clone(),
            ..previous.clone()
        };

        // The folder first. Whatever is created here is taken back if a
        // later step fails; it holds nothing but the marker by then.
        let mut created_folder = None;
        let mut created_marker = None;
        if let Some(base) = &plan.fresh_next_to {
            let folder = fresh_sibling(base).map_err(|e| {
                EngineFailure::Internal(format!(
                    "A new data folder next to {} could not be created: {e}.",
                    base.display()
                ))
            })?;
            next.data_dir = folder.to_string_lossy().into_owned();
            created_folder = Some(folder);
        }
        if let Some(open) = &plan.back_to_open {
            next.data_dir = open.to_string_lossy().into_owned();
        }
        let to_bind = match (&created_folder, &self.core) {
            (Some(folder), _) => Some(folder.clone()),
            (None, Some(core)) if plan.upload_here => Some(core.data_dir.clone()),
            _ => None,
        };
        let undo_folder = |marker: &Option<PathBuf>, folder: &Option<PathBuf>| {
            if let Some(dir) = marker {
                let _ = std::fs::remove_file(dir.join(binding::BINDING_FILE));
            }
            if let Some(dir) = folder {
                // Only ever removes the empty folder created above.
                let _ = std::fs::remove_dir(dir);
            }
        };
        if let Some(dir) = to_bind {
            let was_unbound = matches!(Owner::of(&dir), Owner::Nobody);
            if let Err(why) = binding::bind(&dir, url) {
                undo_folder(&None, &created_folder);
                return Err(EngineFailure::Internal(why));
            }
            created_marker = was_unbound.then_some(dir);
        }

        // The token goes to the credential store and nowhere else. A store
        // may hold one token only, so what this replaces is remembered.
        let old_server = Some(previous.server_url.clone()).filter(|s| !s.is_empty() && s != url);
        let displaced = self.tokens.get(url).ok().flatten();
        let old_token = old_server
            .as_ref()
            .and_then(|server| self.tokens.get(server).ok().flatten());
        let undo_token = || {
            let _ = match &displaced {
                Some(token) => self.tokens.set(url, token),
                None => self.tokens.remove(url),
            };
            if let (Some(server), Some(token)) = (&old_server, &old_token) {
                let _ = self.tokens.set(server, token);
            }
        };
        if let Err(e) = self.tokens.set(url, token) {
            undo_token();
            undo_folder(&created_marker, &created_folder);
            return Err(EngineFailure::Internal(format!(
                "The server enrolled this device, but its token could not be stored: {e:#}"
            )));
        }

        self.store_settings(next.clone());
        let saved = store::save_settings(&self.config_dir, &next)
            .and_then(|()| store::save_enrollment(&self.config_dir, enrollment));
        if let Err(e) = saved {
            // Not enrolled after all: the app keeps talking to the server
            // it was on, in memory and (best effort) on disk.
            self.store_settings(previous.clone());
            let _ = store::save_settings(&self.config_dir, &previous);
            undo_token();
            undo_folder(&created_marker, &created_folder);
            return Err(EngineFailure::Internal(format!(
                "The enrollment could not be saved: {e:#}"
            )));
        }
        *lock(&self.enrollment) = Some(enrollment.clone());
        self.token_missing.store(false, Ordering::Release);
        if plan.back_to_open.is_some() {
            // Nothing stays behind: the folder with the backlog is the one
            // in use again, and its uploader starts right after this.
            *lock(&self.pending_leave) = None;
        }
        if let (Some(mut left), Some(folder)) = (plan.leaves, &created_folder) {
            left.new_folder = folder.clone();
            *lock(&self.pending_leave) = Some(left);
        }
        // The device no longer talks to the old server: its token goes.
        if let Some(server) = &old_server {
            if let Err(e) = self.tokens.remove(server) {
                self.add_notice(format!(
                    "The device token for {server} could not be removed from the credential store ({e:#})."
                ));
            }
        }
        Ok(())
    }

    /// Tells the live recorder, if there is one. A recorder that is still
    /// starting sees a pause through `input_paused` when it goes live, and
    /// is told the choice again once it exists.
    fn apply_input_logging(&self, enabled: bool) {
        if let Some(active) = lock(&self.rec).active.as_ref() {
            active.set_input_logging(enabled);
        }
    }

    /// Tells the live recorder, if there is one. One that is still
    /// starting is told when it goes live.
    fn apply_redaction(&self, rules: &RedactionRules) {
        if let Some(active) = lock(&self.rec).active.as_ref() {
            active.set_redaction_rules(rules);
        }
    }
}

impl Engine for RealEngine {
    fn status(&self) -> Status {
        let inner = &self.inner;
        let settings = lock(&inner.settings).clone();
        let mut st = Status::idle(&settings);
        let held;
        {
            let rec = lock(&inner.rec);
            st.state = rec.state;
            st.last_error = rec.last_error.clone();
            st.resuming = rec
                .pending
                .as_ref()
                .filter(|_| rec.state == RecorderState::Resuming)
                .map(|p| restart::resuming_label(p.reason).to_string());
            held = rec
                .disk_hold
                .filter(|_| rec.state == RecorderState::Resuming)
                .map(|hold| hold.block);
            if st.resuming.is_none() {
                st.resuming = held.map(|block| block.waiting_label().to_string());
            }
            if let Some(v) = &rec.view {
                if v.live {
                    st.notices.extend(v.continued.clone());
                    st.notices.extend(v.stats.notices.iter().cloned());
                }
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
                    st.redaction = v.stats.redaction.filter(|_| v.live);
                }
            }
        }
        if st.last_error.is_none() {
            let notices: Vec<String> = [&inner.notice, &inner.change_notice]
                .into_iter()
                .filter_map(|n| lock(n).clone())
                .collect();
            if !notices.is_empty() {
                st.last_error = Some(notices.join(" "));
            }
        }
        st.restart_required = inner.restart_required(&settings);
        if let Some(e) = lock(&inner.enrollment).as_ref() {
            st.device_name = e.device_name.clone();
        }
        match lock(&inner.uploader).as_ref() {
            Some(run) => {
                let up = run.handle.stats().borrow().clone();
                st.enrolled = true;
                st.backlog_segments = up.backlog_segments.min(u64::from(u32::MAX)) as u32;
                st.backlog_bytes = up.backlog_bytes;
                // (Whether uploads are paused is known before the count.)
                let uncounted = UploaderStats {
                    paused: up.paused,
                    ..UploaderStats::default()
                };
                if up == uncounted {
                    // An uploader that has not counted yet (it started a
                    // moment ago): the engine's own count of the journal,
                    // so the backlog never reads as empty meanwhile.
                    let (segments, bytes) = *lock(&inner.local_backlog);
                    st.backlog_segments = segments;
                    st.backlog_bytes = bytes;
                }
                // Bytes per second, like the rest of the UI's rates.
                st.upload_rate_bps = up.rate_bytes_per_sec.max(0.0) as u64;
                st.uploaded_bytes = up.bytes_uploaded;
                st.verified_segments = up.verified_segments;
                apply_file_stats(&mut st, &up);
                let facts = inner.upload_facts(up.auth_rejected.is_some());
                st.uploads = UploadsStatus::of(
                    &settings.uploads,
                    facts,
                    up.parked_sessions.len().min(u32::MAX as usize) as u32,
                );
                // A refused token is said in its own words, not as an
                // error that will be retried.
                st.upload_error = lock(&run.failed)
                    .clone()
                    .or(up.last_error.filter(|_| !facts.token_refused));
            }
            None => {
                // An enrollment whose token is gone: say what to do.
                st.uploads = UploadsStatus::of(
                    &settings.uploads,
                    inner.upload_facts(inner.token_missing.load(Ordering::Acquire)),
                    0,
                );
                // Not connected: these segments stay on this PC.
                let (segments, bytes) = *lock(&inner.local_backlog);
                st.backlog_segments = segments;
                st.backlog_bytes = bytes;
            }
        }
        st.recovery = lock(&inner.recovery).clone();
        // The disk: what holds a recording back, or would refuse a start.
        let facts = *lock(&inner.disk);
        let limits = settings.storage.limits();
        let backlog_wait =
            BacklogWait::of(st.enrolled, st.uploads.waiting, st.uploads.refused_sessions);
        let would_refuse = (st.state == RecorderState::Idle)
            .then(|| limits.verdict(facts))
            .flatten();
        st.storage = StorageStatus {
            free_bytes: facts.free_bytes,
            blocked: held.or(would_refuse),
            message: held
                .map(|block| disk::message(block, limits, facts, backlog_wait))
                .or_else(|| {
                    would_refuse.map(|block| disk::refusal(block, limits, facts, backlog_wait))
                }),
            ..StorageStatus::of(&settings.storage)
        };
        st
    }

    fn start_recording(&self) -> EngineResult<()> {
        self.inner.start_by_user()
    }

    fn stop_recording(&self) -> EngineResult<()> {
        // The user's stop. Whatever it is answered (the recorder may be
        // busy sealing for an install or a shutdown, or already idle) and
        // whenever it comes, it ends the wish to record: nothing resumes
        // at the next launch, and nothing that a seal put aside comes
        // back. The seals have their own entry point, `stop_for`.
        let stopped = self.stop_now(None);
        {
            let mut rec = lock(&self.inner.rec);
            rec.set_aside = None;
            rec.stopped_after_seal = true;
        }
        self.inner.intent.cleared();
        stopped
    }

    fn stop_for(&self, leaving: Leaving) -> EngineResult<()> {
        // Before the recorder goes idle, so the monitor does not take an
        // idle recorder for a recording that ended on its own.
        let running = lock(&self.inner.rec).state != RecorderState::Idle;
        self.inner.intent.hold(unix_now(), running);
        self.stop_now(Some(leaving))
    }

    fn resume_after_seal(&self) -> EngineResult<bool> {
        let inner = &self.inner;
        {
            let mut rec = lock(&inner.rec);
            let held = rec.set_aside.take();
            // The user said stop while the app was sealing or sealed:
            // that stands.
            if rec.stopped_after_seal {
                return Ok(false);
            }
            // A hold by the disk that the seal interrupted is taken up
            // where it was: the monitor starts when there is room.
            if let Some(hold) = held {
                if rec.state == RecorderState::Idle {
                    rec.disk_hold = Some(hold);
                    rec.state = RecorderState::Resuming;
                    rec.last_error = None;
                    drop(rec);
                    inner.emit(EngineEvent::StateChanged);
                    return Ok(true);
                }
            }
        }
        match inner.start_by_user() {
            Ok(()) => Ok(true),
            // No room on the disk by now: held like a recording the disk
            // stopped, and started when there is room.
            Err(EngineFailure::Storage(message)) => match inner.wait_for_disk(&message) {
                Some(waiting) => Ok(waiting),
                None => Err(EngineFailure::Storage(message)),
            },
            Err(e) => Err(e),
        }
    }

    fn leaving_called_off(&self, resume_failed: bool) {
        let inner = &self.inner;
        let idle = {
            let mut rec = lock(&inner.rec);
            rec.set_aside = None;
            rec.stopped_after_seal = false;
            rec.state == RecorderState::Idle
        };
        if resume_failed {
            // The app could not start it again: the wish stands, and is
            // kept from the monitor while the recorder is idle. The next
            // launch tries again.
            inner.intent.resume_failed();
        } else if idle {
            // Nothing records and nothing waits to. What this seal held
            // is over: the user was told, and is the one to start again.
            // A wish held for a resume that failed earlier stands.
            inner.intent.called_off_idle();
        } else {
            inner.intent.released();
        }
    }

    fn set_uploads_paused(&self, paused: bool) -> EngineResult<()> {
        let inner = &self.inner;
        let saved = inner.update_settings(
            true,
            |current| {
                let mut next = current.clone();
                next.uploads.paused = paused;
                Ok((next, ()))
            },
            |()| {},
        )?;
        inner.apply_upload_plan();
        inner.emit(EngineEvent::StateChanged);
        saved.map(|_| ()).map_err(|e| {
            EngineFailure::Internal(format!(
                "Uploads are now {}, but the choice could not be saved: {e:#}",
                if paused { "paused" } else { "running" }
            ))
        })
    }

    fn choose_local_only(&self) -> EngineResult<()> {
        let saved = self.inner.update_settings(
            true,
            |current| {
                let mut next = current.clone();
                next.local_only = true;
                Ok((next, ()))
            },
            |()| {},
        )?;
        saved.map(|_| ()).map_err(|e| {
            EngineFailure::Internal(format!(
                "The choice to record without a server could not be saved, so segcap asks again at the next start: {e:#}"
            ))
        })
    }

    fn resume_on_launch(&self) -> EngineResult<bool> {
        let inner = &self.inner;
        let consent = lock(&inner.settings).startup.resume_recording;
        let failed = |message: String| {
            {
                let mut rec = lock(&inner.rec);
                if rec.state == RecorderState::Idle {
                    rec.last_error = Some(message.clone());
                }
            }
            inner.emit(EngineEvent::StateChanged);
            Err(EngineFailure::Internal(message))
        };
        match inner.intent.at_launch(consent, unix_now()) {
            LaunchDecision::Stay(NoResume::TooManyResumes) => failed(format!(
                "Recording was not resumed: the last {} starts of segcap each resumed it and ended soon after. Press Record to start.",
                intent::MAX_RESUMES
            )),
            LaunchDecision::Stay(_) => Ok(false),
            LaunchDecision::Resume => match inner.start_idle(Some(Resumed {
                notice: RESUMED_ON_LAUNCH,
                continues: inner
                    .core
                    .as_ref()
                    .and_then(|core| inner.intent.continues(&core.data_dir)),
            })) {
                Ok(()) => Ok(true),
                // The user got there first.
                Err(EngineFailure::Busy(_))
                    if lock(&inner.rec).state != RecorderState::Idle =>
                {
                    Ok(true)
                }
                // No room on the disk: held like a recording the disk
                // stopped, and started when there is room.
                // Anything else: the app failed, the user did not decide
                // to stop. The intent stands and the next launch tries
                // again, within the limits of `intent`.
                Err(EngineFailure::Storage(message)) => match inner.wait_for_disk(&message) {
                    Some(waiting) => Ok(waiting),
                    None => {
                        inner.intent.resume_failed();
                        failed(format!("Recording was not resumed. {message} {}", intent::resume_again(true)))
                    }
                },
                Err(e) => {
                    inner.intent.resume_failed();
                    failed(format!("Recording was not resumed. {e} {}", intent::resume_again(true)))
                }
            },
        }
    }

    fn shutdown(&self) {
        // Quitting is the user saying "no more", whatever was sealed for
        // them before.
        if self.inner.gate.leaving() == Some(Leaving::Quitting) {
            self.inner.intent.cleared();
        }
        self.shutdown_now();
    }
    fn set_input_logging(&self, enabled: bool) -> EngineResult<()> {
        self.inner.change_input_logging(|_| enabled).map(|_| ())
    }

    fn toggle_input_logging(&self) -> EngineResult<bool> {
        // Read and written in one step under the settings lock: two presses
        // always end where they began.
        self.inner.change_input_logging(|current| !current)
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
        settings.redaction = settings.redaction.normalized();
        // Input logging and the programs that are never recorded apply
        // to a running session now. Frame rate,
        // bitrate, encoder, capture method, audio and window titles apply
        // from the next session; the data folder from the next start.
        let mut came_back = false;
        // The Run value is written before the setting is stored, and put
        // back if the save is refused: the two do not stay apart. What a
        // failed write of the settings file leaves behind is put right at
        // the next launch.
        let autostart_was = lock(&inner.settings).startup.autostart;
        let autostart = settings.startup.autostart;
        if autostart != autostart_was {
            let mut checked = settings.clone();
            checked.server_url = lock(&inner.settings).server_url.clone();
            validate_settings(&checked)?;
            inner
                .host
                .set_autostart(autostart)
                .map_err(EngineFailure::Internal)?;
        }
        let saved = inner.update_settings(
            false,
            |current| {
                // Only `enroll` changes the server.
                settings.server_url = current.server_url.clone();
                // A choice made once: a copy of the settings read before it
                // does not take it back.
                settings.local_only |= current.local_only;
                validate_settings(&settings)?;
                let folder =
                    inner.check_data_dir_change(current, &settings, confirm_abandon_backlog)?;
                Ok((settings, folder))
            },
            // Only once the new folder setting is on disk, and under the
            // lock it was decided under.
            |folder| match folder {
                FolderChange::Nothing => {}
                FolderChange::Back => {
                    *lock(&inner.pending_leave) = None;
                    came_back = true;
                }
                FolderChange::Leaves(left) => *lock(&inner.pending_leave) = Some(left),
            },
        );
        if saved.is_err() && autostart != autostart_was {
            let _ = inner.host.set_autostart(autostart_was);
        }
        let saved = saved?;
        // A changed cap or pause reaches the running uploader now.
        inner.apply_upload_plan();
        let saved = saved.map_err(|e| {
            EngineFailure::Internal(format!("The settings could not be saved: {e:#}"))
        })?;
        // Stops the uploader when a backlog was just left behind (and
        // writes down what stays); restarts it when the folder came back.
        let start = if came_back {
            StartUploader::IfStopped
        } else {
            StartUploader::No
        };
        if let Err(why) = inner.settle_uploader(start) {
            return Err(EngineFailure::Internal(format!(
                "The settings were saved, but uploads could not start: {why}. Restart segcap."
            )));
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
        let Ok(_one_at_a_time) = inner.enrolling.try_lock() else {
            return Err(EngineFailure::Busy(
                "An enrollment is already in progress. Wait for it to finish.".into(),
            ));
        };
        // Asked before the request so nothing is sent while the user still
        // has to confirm. The answer that counts is the one after it.
        inner.plan_server_change(&url, confirm_abandon_backlog, false)?;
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
        let enrollment = Enrollment {
            device_id: issued.device_id,
            device_name: name,
            server_url: url.clone(),
        };

        inner.commit_enrollment(&enrollment, &issued.token, confirm_abandon_backlog)?;
        let settled = inner.settle_uploader(StartUploader::WithToken(&issued.token));
        inner.emit(EngineEvent::StateChanged);
        settled.map_err(|why| {
            EngineFailure::Internal(format!(
                "Enrolled, but uploads could not start: {why}. Restart segcap."
            ))
        })?;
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
}

impl RealEngine {
    /// `for_seal`: the stop is made for the user by a seal
    /// ([`Engine::stop_for`]), for that reason of leaving. A restart that
    /// was waiting is then put aside instead of given up, and the
    /// recording says that it ended for the system, not by the user.
    fn stop_now(&self, leaving: Option<Leaving>) -> EngineResult<()> {
        let for_seal = leaving.is_some();
        let by = StoppedBy::of(leaving);
        let inner = &self.inner;
        let active = {
            let mut rec = lock(&inner.rec);
            match rec.state {
                RecorderState::Recording => {}
                RecorderState::Resuming => {
                    // The user's stop wins over a pending restart. One
                    // that is being attempted right now cannot be
                    // interrupted: it finds its restart gone, seals
                    // whatever it started and goes idle.
                    let pending = rec.pending.take();
                    let disk_hold = rec.disk_hold.take();
                    let in_flight = pending.as_ref().is_some_and(|p| p.in_flight)
                        | disk_hold.is_some_and(|hold| hold.in_flight);
                    // A seal keeps a hold by the disk for the case that
                    // the app stays. An attempt under way ends on its
                    // own and is then simply a recording that was sealed.
                    rec.set_aside = disk_hold.filter(|_| for_seal && !in_flight);
                    if in_flight {
                        rec.cancelled_by = Some(by);
                    }
                    if for_seal {
                        rec.stopped_after_seal = false;
                    }
                    rec.last_error = None;
                    rec.state = if in_flight {
                        RecorderState::Stopping
                    } else {
                        RecorderState::Idle
                    };
                    drop(rec);
                    inner.emit(EngineEvent::StateChanged);
                    return Ok(());
                }
                RecorderState::Idle => return Err(EngineFailure::Busy("Not recording.".into())),
                RecorderState::Starting => {
                    return Err(EngineFailure::Busy(
                        "Recording is still starting. Try again in a moment.".into(),
                    ))
                }
                // The recorder ended on its own and the monitor is saving
                // what it recorded. The stop is remembered: whatever ended
                // the recorder, nothing restarts after it.
                RecorderState::Stopping if rec.monitor_sealing => {
                    rec.stop_requested = true;
                    return Ok(());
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
            if for_seal {
                rec.set_aside = None;
                rec.stopped_after_seal = false;
            }
            active
        };
        // Armed before anything else can fail: `stopping` never sticks.
        let guard = TransitionGuard::arm(inner, STOP_INTERNAL_ERROR);
        inner.emit(EngineEvent::StateChanged);
        match inner.finish_stop(active, guard, by).message {
            None => Ok(()),
            Some(message) => Err(EngineFailure::Internal(message)),
        }
    }

    fn shutdown_now(&self) {
        self.inner.shutdown.store(true, Ordering::Release);
        let _swap = lock(&self.inner.uploader_swap);
        // An uploader that does not end in time is cancelled all the same
        // and goes down with the process; the journal has what it did.
        let _ended = self.inner.stop_uploader();
    }
}

#[cfg(test)]
mod tests;
