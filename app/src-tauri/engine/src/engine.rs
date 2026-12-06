//! The boundary between the window/tray and the recorder.
//!
//! The UI only talks to an [`Engine`]. [`MockEngine`] simulates a recorder so
//! the app can be built and demoed anywhere; it is selected only by the
//! `mock-engine` cargo feature or `SEGCAP_MOCK=1`, and every status it returns
//! says `simulated: true` so the window can say so. `RealEngine` (in
//! `real.rs`) drives `segcap-capture` (recording), `segcap-core` (journal,
//! recovery) and `segcap-uploader` (uploads, heartbeat).
//!
//! Engines push asynchronous facts through an [`EventSink`]; the app layer
//! turns them into Tauri events. `status` is pulled every 500 ms by the app
//! while recording, so engines do not need to push it.

use crate::disk::{StorageSettings, StorageStatus};
use crate::intent::StartupSettings;
use crate::uploads::{UploadSettings, UploadsStatus};
pub use segcap_capture::host::autostart::is_autostart_launch;
pub use segcap_capture::host::window::{exclude_from_capture, SelfCapture};
use segcap_core::model::{Hns, SegmentIndex, SegmentState, SessionState, HNS_PER_SEC};
use segcap_core::redaction::{RedactionReason, RedactionRules};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/* ------------------------------------------------------------------ */
/* Types shared with the UI (serialized as snake_case JSON)            */
/* ------------------------------------------------------------------ */

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecorderState {
    Idle,
    Starting,
    Recording,
    Stopping,
    /// The recording was interrupted by something a new session recovers
    /// from (sleep, a lost display); one starts on its own when the moment
    /// is right. `Status::resuming` says what is awaited. Stopping in this
    /// state cancels the restart.
    Resuming,
}

/// One cell in the recent-segments strip.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SegmentTile {
    pub index: SegmentIndex,
    pub state: SegmentState,
    pub recovered: bool,
    pub duration_hns: Hns,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Status {
    pub state: RecorderState,
    pub session_id: Option<String>,
    /// Session clock at the time of the call.
    pub elapsed_hns: Hns,
    /// Frames per second of the session shown (what the recorder really
    /// runs at, which a limit can make lower than the setting); the
    /// setting when there is no session.
    pub fps: u32,
    /// Segment being written now.
    pub current_segment: Option<SegmentIndex>,
    /// Up to the last 12 segments, oldest first, including the one recording.
    pub recent_segments: Vec<SegmentTile>,
    /// Recorder overhead (capture + encode + upload), percent of one machine.
    pub cpu_percent: f32,
    /// `None` when GPU load is not measured (the real engine does not yet).
    pub gpu_percent: Option<f32>,
    pub encoder_name: String,
    pub hardware_encoder: bool,
    pub input_logging: bool,
    /// Why the recording is being redacted right now, while it is:
    /// `password_field` and `unknown_focus` leave out keys only, every
    /// other reason also blacks the video and silences the audio.
    pub redaction: Option<RedactionReason>,
    pub backlog_segments: u32,
    pub backlog_bytes: u64,
    pub upload_rate_bps: u64,
    /// Bytes sent to storage since the app started.
    pub uploaded_bytes: u64,
    /// Segments the server verified since the app started.
    pub verified_segments: u64,
    /// Why uploads are not getting through right now, if they are not.
    pub upload_error: Option<String>,
    /// Why uploads wait although nothing is wrong with the network (the
    /// device has to be enrolled again): see [`crate::uploads`].
    pub uploads: UploadsStatus,
    /// Segments in the backlog with a video or events file that is not
    /// in the data folder. They wait for the file to come back and are
    /// given up after the uploader's grace period.
    pub waiting_for_files_segments: u32,
    /// Segments that went up without their input events, because the
    /// events file was gone for the whole grace period.
    pub events_lost_segments: u32,
    /// How many of those have an events file on this PC again. It is
    /// kept; nothing is uploaded again.
    pub events_files_returned: u32,
    /// Lost segments whose video file is on this PC again, after the
    /// server had recorded the loss. The files are kept and not
    /// uploaded.
    pub lost_files_kept: u32,
    /// Why the last recording stopped on its own, or why the recorder
    /// cannot run at all. Cleared when a recording starts.
    pub last_error: Option<String>,
    /// While `state` is `resuming`: what the recorder waits for, as a short
    /// label ("Resuming after sleep").
    pub resuming: Option<String>,
    /// Things about the running session the user should know that are not
    /// errors: an encoder fallback, a size or rate limit that was applied,
    /// a recording that continued in a new session.
    pub notices: Vec<String>,
    /// False when no server is connected: nothing is uploaded and
    /// `backlog_*` counts segments kept on this PC.
    pub enrolled: bool,
    /// The user chose to record without a server ("Record without a
    /// server" on the first run): `Settings::local_only`. A window then
    /// no longer opens on the enrollment page.
    pub local_only: bool,
    pub device_name: String,
    /// Set while a change of data folder or server waits for a restart:
    /// one sentence saying where and for whom recording continues. Until
    /// then nothing can be recorded.
    pub restart_required: Option<String>,
    /// Free space of the data volume, the limits from the settings, and
    /// whether one of them holds the recording back: see [`crate::disk`].
    pub storage: StorageStatus,
    /// Last crash recovery, until the user dismisses it.
    pub recovery: Option<RecoveryReport>,
    /// True when the simulated engine is running: nothing is captured or
    /// uploaded.
    pub simulated: bool,
    /// Whether the pause shortcut is registered with the OS. Filled in by the
    /// app layer, which owns the shortcut.
    pub hotkey_registered: bool,
    /// Whether the recorder window is left out of recordings. Filled in by
    /// the app layer, which owns the window. `unsupported` until a window
    /// exists.
    pub self_capture: SelfCapture,
}

impl Status {
    /// An idle status with nothing recorded and nobody enrolled.
    pub fn idle(settings: &Settings) -> Self {
        Self {
            state: RecorderState::Idle,
            session_id: None,
            elapsed_hns: 0,
            fps: settings.fps,
            current_segment: None,
            recent_segments: Vec::new(),
            cpu_percent: 0.0,
            gpu_percent: None,
            encoder_name: String::new(),
            hardware_encoder: false,
            input_logging: settings.input_logging,
            redaction: None,
            backlog_segments: 0,
            backlog_bytes: 0,
            upload_rate_bps: 0,
            uploaded_bytes: 0,
            verified_segments: 0,
            upload_error: None,
            uploads: UploadsStatus::default(),
            waiting_for_files_segments: 0,
            events_lost_segments: 0,
            events_files_returned: 0,
            lost_files_kept: 0,
            last_error: None,
            resuming: None,
            notices: Vec::new(),
            enrolled: false,
            local_only: settings.local_only,
            device_name: String::new(),
            restart_required: None,
            storage: StorageStatus::of(&settings.storage),
            recovery: None,
            simulated: false,
            hotkey_registered: false,
            self_capture: SelfCapture::Unsupported,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EncoderPreference {
    Auto,
    Hardware,
    Software,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureMethod {
    /// Windows.Graphics.Capture, falling back to Desktop Duplication.
    Auto,
    GraphicsCapture,
    DesktopDuplication,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub server_url: String,
    /// The first-run choice to record without a server ("Record without a
    /// server"). Kept in `settings.json` with everything else, so a later
    /// update or reinstall does not ask again. A version without this
    /// field never stored the choice, so it is asked once more after the
    /// first update to a version that has it.
    /// Enrolling later does not need it cleared: an enrolled device never
    /// opens on the enrollment page.
    pub local_only: bool,
    pub fps: u32,
    /// Video bitrate in kbit/s. `None` derives one from the screen size and
    /// frame rate.
    pub bitrate_kbps: Option<u32>,
    /// Target length of one segment, in seconds.
    pub segment_seconds: u32,
    pub encoder: EncoderPreference,
    pub capture_method: CaptureMethod,
    pub audio: bool,
    pub data_dir: String,
    /// How much of the disk the recorder may use: see [`crate::disk`].
    pub storage: StorageSettings,
    /// Starting with Windows, and resuming a recording that was cut off:
    /// see [`crate::intent`].
    pub startup: StartupSettings,
    /// Pausing and capping uploads, metered connections, battery: see
    /// [`crate::uploads`].
    pub uploads: UploadSettings,
    pub input_logging: bool,
    /// Store foreground window titles in focus events. Titles can include
    /// document and file names.
    pub record_window_titles: bool,
    /// Global shortcut that pauses and resumes input logging.
    pub pause_hotkey: String,
    /// Programs that are never recorded, and the optional list of the
    /// only ones that are. Applies to a running recording at once. Keys
    /// typed into password fields are left out whatever this says.
    pub redaction: RedactionRules,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            server_url: String::new(),
            local_only: false,
            fps: 30,
            bitrate_kbps: None,
            segment_seconds: 4,
            encoder: EncoderPreference::Auto,
            capture_method: CaptureMethod::Auto,
            audio: true,
            data_dir: default_data_dir().to_string_lossy().into_owned(),
            storage: StorageSettings::default(),
            startup: StartupSettings::default(),
            uploads: UploadSettings::default(),
            input_logging: true,
            record_window_titles: true,
            pause_hotkey: "Ctrl+Shift+F9".into(),
            redaction: RedactionRules::default(),
        }
    }
}

/// The default data folder's name under `%LOCALAPPDATA%`.
pub const DATA_FOLDER: &str = "segcap-data";
/// The default data folder of earlier versions. Under `%LOCALAPPDATA%` it
/// is also the folder the installer puts the program in.
pub const LEGACY_DATA_FOLDER: &str = "segcap";

/// What is known about a folder that may hold recordings.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FolderFacts {
    /// The folder exists.
    pub exists: bool,
    /// It holds the server binding marker (`binding::BINDING_FILE`).
    pub has_binding: bool,
    /// It holds a journal.
    pub has_journal: bool,
}

impl FolderFacts {
    /// Looks at `dir`. Anything that cannot be read counts as absent.
    pub fn of(dir: &Path) -> Self {
        Self {
            exists: dir.is_dir(),
            has_binding: dir.join(crate::binding::BINDING_FILE).is_file(),
            has_journal: dir.join(segcap_core::journal::JOURNAL_FILE_NAME).is_file(),
        }
    }

    /// Whether segcap has recorded into the folder. The program files of an
    /// install in the same folder do not count.
    pub fn holds_recordings(self) -> bool {
        self.exists && (self.has_binding || self.has_journal)
    }
}

/// The default data folder under `local_app_data` (`%LOCALAPPDATA%`).
///
/// New installs record into `segcap-data`, a folder of their own: the
/// installer puts the program into `segcap`, and recordings do not belong
/// between program files. An install from before that separation, whose
/// `segcap` folder already holds a journal or a server binding, keeps
/// using it: nothing is moved and nothing is deleted.
pub fn pick_default_data_dir(local_app_data: &Path, legacy: FolderFacts) -> PathBuf {
    if legacy.holds_recordings() {
        local_app_data.join(LEGACY_DATA_FOLDER)
    } else {
        local_app_data.join(DATA_FOLDER)
    }
}

/// Where recordings go unless the user chooses a folder. On Windows
/// `%LOCALAPPDATA%\\segcap-data` (see [`pick_default_data_dir`] for
/// installs that already record into `%LOCALAPPDATA%\\segcap`). Elsewhere
/// (development and CI only) `segcap` in the XDG data directory, where no
/// installer puts anything.
pub fn default_data_dir() -> PathBuf {
    let var = |k: &str| {
        std::env::var_os(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    if let Some(local) = var("LOCALAPPDATA") {
        let legacy = FolderFacts::of(&local.join(LEGACY_DATA_FOLDER));
        return pick_default_data_dir(&local, legacy);
    }
    var("XDG_DATA_HOME")
        .or_else(|| var("HOME").map(|h| h.join(".local").join("share")))
        .unwrap_or_else(std::env::temp_dir)
        .join(LEGACY_DATA_FOLDER)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Enrollment {
    pub device_id: String,
    pub device_name: String,
    pub server_url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecentSession {
    pub session_id: String,
    /// RFC 3339 UTC.
    pub started_at: String,
    pub duration_hns: Hns,
    pub state: SessionState,
    pub segments: u32,
    pub verified_segments: u32,
    pub lost_segments: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecoveryReport {
    pub session_id: String,
    /// Sealed segments that survived intact: their files are there, or
    /// the server already has them.
    pub kept_segments: u32,
    /// Sealed segments whose video file is certainly not there: its
    /// folder is there without it. Nothing is decided about them here:
    /// they are uploaded if the file returns and given up as lost if
    /// it stays away.
    #[serde(default)]
    pub missing_segments: u32,
    /// Sealed segments whose video file cannot be seen because the
    /// storage it is on is away (an unplugged drive, a share that is
    /// down). They are never given up for that: they are uploaded when
    /// the storage is back.
    #[serde(default)]
    pub unreachable_segments: u32,
    /// Partial segments cut back to their last complete fragment.
    pub repaired_segments: u32,
    /// Segments with nothing playable, recorded as lost.
    pub lost_segments: u32,
    /// RFC 3339 UTC time of the recovery.
    pub recovered_at: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct SegmentSealed {
    pub index: SegmentIndex,
    pub duration_hns: Hns,
    pub size_bytes: u64,
    pub recovered: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct UploadProgress {
    pub index: SegmentIndex,
    pub state: SegmentState,
    pub bytes_sent: u64,
    pub bytes_total: u64,
    pub backlog_segments: u32,
    pub backlog_bytes: u64,
    pub rate_bps: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct EngineError {
    /// Stable machine code, e.g. `encoder_failed`, `upload_rejected`.
    pub code: String,
    /// One sentence for the user: what happened and what to do.
    pub message: String,
}

/// Facts an engine pushes to the UI. Each maps to a Tauri event of the same
/// name (`segment_sealed`, `upload_progress`, `recovery_report`, `error`).
#[derive(Debug, Clone)]
pub enum EngineEvent {
    SegmentSealed(SegmentSealed),
    UploadProgress(UploadProgress),
    RecoveryReport(RecoveryReport),
    Error(EngineError),
    /// Recording started or stopped from inside the engine (e.g. a fatal
    /// capture error). The app refreshes the tray and pushes a status.
    StateChanged,
}

pub type EventSink = Arc<dyn Fn(EngineEvent) + Send + Sync>;

#[derive(Debug, thiserror::Error)]
pub enum EngineFailure {
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    Busy(String),
    #[error("{0}")]
    Network(String),
    #[error("{0}")]
    Internal(String),
    /// The disk says no: the data volume is under its free space floor or
    /// the backlog is over its quota (see [`crate::disk`]).
    #[error("{0}")]
    Storage(String),
    /// The action would leave segments behind that have not been uploaded.
    /// It is refused until the user confirms it, and only the user can:
    /// the same call with `confirm_abandon_backlog` set.
    #[error("{message}")]
    NeedsConfirmation {
        message: String,
        backlog: BacklogAtRisk,
    },
}

/// The segments an action would leave behind, for the confirmation step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BacklogAtRisk {
    pub pending_segments: u32,
    pub pending_bytes: u64,
    /// The server they were recorded for.
    pub old_server: String,
    /// The data folder they stay in.
    pub folder: String,
}

pub type EngineResult<T> = Result<T, EngineFailure>;

/// Everything the window and tray need from the recorder. All methods are
/// called from Tauri command handlers; slow ones (`enroll`, `start`, `stop`)
/// run on a blocking thread, so implementations may block.
pub trait Engine: Send + Sync + 'static {
    fn status(&self) -> Status;
    /// Start a new session with the current settings.
    fn start_recording(&self) -> EngineResult<()>;
    /// Seal the current segment, mark the session stopped. Uploads continue.
    /// While the state is `resuming` this cancels the pending restart.
    fn stop_recording(&self) -> EngineResult<()>;
    /// Stops the recording *for* the user, not by them: the seal before
    /// an install or before Windows ends the session. Seals like
    /// [`Self::stop_recording`], but the user's wish to record stands
    /// (see [`crate::intent`]), and a restart that was waiting is put
    /// aside, not given up. Only the seals in [`crate::shell`] call this;
    /// everything the user can reach calls `stop_recording`.
    fn stop_for(&self, leaving: crate::shell::Leaving) -> EngineResult<()> {
        let _ = leaving;
        self.stop_recording()
    }
    /// The app is not leaving after all (the install was given up, the
    /// shutdown called off): goes on with what [`Self::stop_for`] ended.
    /// A recording starts again in a new session; a restart that was
    /// waiting (for room on the disk, for its next attempt) waits again.
    /// Returns whether a recording is now running or waiting to run.
    /// `Ok(false)` when the user has said stop in the meantime.
    fn resume_after_seal(&self) -> EngineResult<bool> {
        self.start_recording().map(|()| true)
    }
    /// Called when the app is not leaving after all, after
    /// [`Self::resume_after_seal`] was tried or was not due. Whatever was
    /// kept for the way out is settled: if nothing records now because
    /// the seal ended nothing, the wish to record is over, and the next
    /// launch does not resume. `resume_failed`: the resume was due and
    /// failed; the wish to record stands then (see [`crate::intent`]).
    fn leaving_called_off(&self, resume_failed: bool) {
        let _ = resume_failed;
    }
    /// Pause or resume input logging; video keeps recording. Writes an
    /// `InputLogging` event into the stream and persists the choice.
    fn set_input_logging(&self, enabled: bool) -> EngineResult<()>;
    /// Flip input logging and return the new choice. One step, so two
    /// toggles that arrive together cannot both read the same old value.
    fn toggle_input_logging(&self) -> EngineResult<bool>;
    fn settings(&self) -> Settings;
    /// Validate and persist. Capture settings apply from the next session.
    /// `server_url` is kept as it is: only `enroll` changes it. A data
    /// folder change that would leave segments waiting for the server
    /// behind fails with [`EngineFailure::NeedsConfirmation`] unless
    /// `confirm_abandon_backlog` is set; nothing is ever deleted.
    /// The programs never recorded and the allow list (`redaction`)
    /// apply to a running recording at once.
    fn save_settings(
        &self,
        settings: Settings,
        confirm_abandon_backlog: bool,
    ) -> EngineResult<Settings>;
    /// `POST /v1/devices` with the enrollment key; stores the device token.
    /// A data folder belongs to one server: moving to a different server
    /// always continues in a new folder after a restart (see
    /// `Status::restart_required`), and doing so while segments wait for
    /// the current one fails with [`EngineFailure::NeedsConfirmation`]
    /// unless `confirm_abandon_backlog` is set.
    fn enroll(
        &self,
        server_url: &str,
        enroll_key: &str,
        confirm_abandon_backlog: bool,
    ) -> EngineResult<Enrollment>;
    fn recent_sessions(&self) -> Vec<RecentSession>;
    /// Clear the recovery banner.
    fn dismiss_recovery(&self);
    /// Pause or resume uploads (`Settings::uploads.paused`), persisted.
    /// Recording is not affected; what is recorded meanwhile stays on
    /// this PC.
    fn set_uploads_paused(&self, paused: bool) -> EngineResult<()>;
    /// The user chose to record without a server on the first run:
    /// stores `Settings::local_only`, so later launches, updates and
    /// reinstalls do not open on the enrollment page again.
    fn choose_local_only(&self) -> EngineResult<()>;
    /// Called once when the app has started: starts recording again if a
    /// recording was cut off when the app last ended and the user agreed
    /// to resuming (`Settings::startup`, see [`crate::intent`]). Returns
    /// whether a recording is now running or waiting to run. Never
    /// starts anything on a first run.
    fn resume_on_launch(&self) -> EngineResult<bool> {
        Ok(false)
    }
    /// Called once when the app quits, after any recording was stopped:
    /// stop background work (uploads resume on the next launch).
    fn shutdown(&self) {}
}

pub fn now_rfc3339() -> String {
    // Minimal UTC formatter so the app does not need a date crate.
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0) as i64;
    rfc3339(secs)
}

pub fn rfc3339(unix: i64) -> String {
    let days = unix.div_euclid(86_400);
    let rem = unix.rem_euclid(86_400);
    // Civil-from-days (Howard Hinnant).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem / 60 % 60,
        rem % 60
    )
}

/* ------------------------------------------------------------------ */
/* MockEngine                                                          */
/* ------------------------------------------------------------------ */

const MOCK_SEGMENT: Duration = Duration::from_secs(4);
const STRIP: usize = 12;

struct MockState {
    settings: Settings,
    enrollment: Option<Enrollment>,
    recorder: RecorderState,
    session_id: Option<String>,
    started: Option<Instant>,
    started_at: String,
    last_seal: Instant,
    next_index: SegmentIndex,
    tiles: VecDeque<SegmentTile>,
    /// Sealed segments not yet uploaded: (index, size, sent).
    queue: VecDeque<(SegmentIndex, u64, u64)>,
    verify_at: Vec<(SegmentIndex, Instant)>,
    rate_bps: u64,
    recovery: Option<RecoveryReport>,
    sessions: Vec<RecentSession>,
    rng: u64,
}

impl MockState {
    fn rand(&mut self) -> f32 {
        // xorshift64*
        self.rng ^= self.rng >> 12;
        self.rng ^= self.rng << 25;
        self.rng ^= self.rng >> 27;
        ((self.rng.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 40) as f32) / (1u64 << 24) as f32
    }

    fn tile_mut(&mut self, index: SegmentIndex) -> Option<&mut SegmentTile> {
        self.tiles.iter_mut().find(|t| t.index == index)
    }

    fn push_tile(&mut self, tile: SegmentTile) {
        self.tiles.push_back(tile);
        while self.tiles.len() > STRIP {
            self.tiles.pop_front();
        }
    }
}

/// How the simulated engine starts.
#[derive(Debug, Clone, Copy, Default)]
pub struct MockOptions {
    /// Start enrolled with two finished sessions (`SEGCAP_MOCK_DEMO=1`).
    /// Otherwise it starts unenrolled with no history, like a fresh install.
    pub demo: bool,
    /// Report a crash recovery on launch (`SEGCAP_MOCK_RECOVERY=1`).
    pub recovery: bool,
}

impl MockOptions {
    pub fn from_env() -> Self {
        let on = |k: &str| std::env::var(k).is_ok_and(|v| v == "1");
        Self {
            demo: on("SEGCAP_MOCK_DEMO"),
            recovery: on("SEGCAP_MOCK_RECOVERY"),
        }
    }
}

/// Simulated recorder: seals a segment every 4 s, uploads at a few MB/s,
/// verifies a second later. Nothing is captured and nothing leaves the
/// machine; enrollment only checks the address and key format.
pub struct MockEngine {
    state: Arc<Mutex<MockState>>,
}

impl MockEngine {
    pub fn new(sink: EventSink, opts: MockOptions) -> Self {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0) as i64;
        let recovery = opts.recovery.then(|| RecoveryReport {
            session_id: "0193a3b0-1f52-7c88-8e21-94d0b6f3a210".into(),
            kept_segments: 6,
            missing_segments: 0,
            unreachable_segments: 0,
            repaired_segments: 1,
            lost_segments: 0,
            recovered_at: now_rfc3339(),
        });
        let mut sessions = vec![
            RecentSession {
                session_id: "0193a3b0-1f52-7c88-8e21-94d0b6f3a210".into(),
                started_at: rfc3339(now - 3_600 * 20),
                duration_hns: (14 * 60 + 28) * HNS_PER_SEC,
                state: SessionState::Interrupted,
                segments: 87,
                verified_segments: 86,
                lost_segments: 1,
            },
            RecentSession {
                session_id: "01939e10-5a2b-7c41-a0f3-8b7e6d5c4a31".into(),
                started_at: rfc3339(now - 3_600 * 30),
                duration_hns: (52 * 60 + 4) * HNS_PER_SEC,
                state: SessionState::Stopped,
                segments: 313,
                verified_segments: 313,
                lost_segments: 0,
            },
        ];
        let demo_server = "https://capture.example.com";
        let (settings, enrollment) = if opts.demo {
            let enrollment = Enrollment {
                device_id: "5f0c2a9e-3b71-4d6a-b0e4-1a7c9d22e801".into(),
                device_name: "EDIT-BAY-04".into(),
                server_url: demo_server.into(),
            };
            (
                Settings {
                    server_url: demo_server.into(),
                    ..Settings::default()
                },
                Some(enrollment),
            )
        } else {
            sessions.clear();
            (Settings::default(), None)
        };
        let state = Arc::new(Mutex::new(MockState {
            settings,
            enrollment,
            recorder: RecorderState::Idle,
            session_id: None,
            started: None,
            started_at: String::new(),
            last_seal: Instant::now(),
            next_index: 0,
            tiles: VecDeque::new(),
            queue: VecDeque::new(),
            verify_at: Vec::new(),
            rate_bps: 0,
            recovery: recovery.clone(),
            sessions,
            rng: 0x9e37_79b9_7f4a_7c15,
        }));
        if let Some(r) = recovery {
            sink(EngineEvent::RecoveryReport(r));
        }
        let weak = Arc::downgrade(&state);
        thread::Builder::new()
            .name("mock-engine".into())
            .spawn(move || {
                while let Some(state) = weak.upgrade() {
                    Self::tick(&state, &sink);
                    drop(state);
                    thread::sleep(Duration::from_millis(250));
                }
            })
            .expect("spawn mock engine thread");
        Self { state }
    }

    fn tick(state: &Mutex<MockState>, sink: &EventSink) {
        let mut events = Vec::new();
        {
            let mut s = state.lock().unwrap();
            let now = Instant::now();
            if s.recorder == RecorderState::Recording
                && now.duration_since(s.last_seal) >= MOCK_SEGMENT
            {
                s.last_seal = now;
                let index = s.next_index;
                let size = (2_600_000.0 * (0.8 + s.rand() * 0.4)) as u64;
                let duration_hns = MOCK_SEGMENT.as_secs() as i64 * HNS_PER_SEC;
                if let Some(t) = s.tile_mut(index) {
                    t.state = SegmentState::Sealed;
                    t.size_bytes = size;
                    t.duration_hns = duration_hns;
                }
                s.queue.push_back((index, size, 0));
                s.next_index += 1;
                let next = s.next_index;
                s.push_tile(SegmentTile {
                    index: next,
                    state: SegmentState::Recording,
                    recovered: false,
                    duration_hns: 0,
                    size_bytes: 0,
                });
                events.push(EngineEvent::SegmentSealed(SegmentSealed {
                    index,
                    duration_hns,
                    size_bytes: size,
                    recovered: false,
                }));
            }

            // Upload the oldest sealed segment at 0.4 to 1.0 MB per tick.
            if let Some(&(index, size, sent)) = s.queue.front() {
                let chunk = (400_000.0 + s.rand() * 600_000.0) as u64;
                let sent = (sent + chunk).min(size);
                s.rate_bps = chunk * 4;
                let state_now = if sent >= size {
                    SegmentState::Uploaded
                } else {
                    SegmentState::Uploading
                };
                if let Some(t) = s.tile_mut(index) {
                    t.state = state_now;
                }
                if sent >= size {
                    s.queue.pop_front();
                    s.verify_at.push((index, now + Duration::from_millis(1200)));
                } else if let Some(front) = s.queue.front_mut() {
                    front.2 = sent;
                }
                let backlog_segments = s.queue.len() as u32;
                let backlog_bytes = s.queue.iter().map(|q| q.1 - q.2).sum();
                events.push(EngineEvent::UploadProgress(UploadProgress {
                    index,
                    state: state_now,
                    bytes_sent: sent,
                    bytes_total: size,
                    backlog_segments,
                    backlog_bytes,
                    rate_bps: s.rate_bps,
                }));
            } else {
                s.rate_bps = 0;
            }

            let due: Vec<SegmentIndex> = s
                .verify_at
                .iter()
                .filter(|(_, at)| *at <= now)
                .map(|(i, _)| *i)
                .collect();
            s.verify_at.retain(|(_, at)| *at > now);
            for index in due {
                if let Some(t) = s.tile_mut(index) {
                    t.state = SegmentState::Verified;
                }
            }
        }
        for e in events {
            sink(e);
        }
    }
}

impl Engine for MockEngine {
    fn status(&self) -> Status {
        let mut s = self.state.lock().unwrap();
        let elapsed_hns = s
            .started
            .map(|t| (t.elapsed().as_nanos() / 100) as i64)
            .unwrap_or(0);
        let recording = s.recorder == RecorderState::Recording;
        let jitter = s.rand();
        let jitter2 = s.rand();
        let uploading = !s.queue.is_empty();
        Status {
            state: s.recorder,
            session_id: s.session_id.clone(),
            elapsed_hns,
            fps: s.settings.fps,
            current_segment: recording.then_some(s.next_index),
            recent_segments: s.tiles.iter().cloned().collect(),
            cpu_percent: if recording {
                3.4 + jitter * 1.8
            } else if uploading {
                0.9
            } else {
                0.2
            },
            gpu_percent: Some(if recording { 5.9 + jitter2 * 2.2 } else { 0.0 }),
            encoder_name: match s.settings.encoder {
                EncoderPreference::Software => "Microsoft H.264 Video Encoder MFT".into(),
                _ => "NVIDIA H.264 Encoder MFT".into(),
            },
            hardware_encoder: s.settings.encoder != EncoderPreference::Software,
            input_logging: s.settings.input_logging,
            redaction: None,
            backlog_segments: s.queue.len() as u32,
            backlog_bytes: s.queue.iter().map(|q| q.1 - q.2).sum(),
            upload_rate_bps: s.rate_bps,
            uploaded_bytes: 0,
            verified_segments: 0,
            upload_error: None,
            uploads: UploadsStatus::of(
                &s.settings.uploads,
                crate::uploads::UploadFacts::default(),
                0,
            ),
            waiting_for_files_segments: 0,
            events_lost_segments: 0,
            events_files_returned: 0,
            lost_files_kept: 0,
            last_error: None,
            resuming: None,
            notices: Vec::new(),
            enrolled: s.enrollment.is_some(),
            local_only: s.settings.local_only,
            device_name: s
                .enrollment
                .as_ref()
                .map(|e| e.device_name.clone())
                .unwrap_or_default(),
            restart_required: None,
            storage: StorageStatus::of(&s.settings.storage),
            recovery: s.recovery.clone(),
            simulated: true,
            hotkey_registered: false,
            self_capture: SelfCapture::Unsupported,
        }
    }

    fn start_recording(&self) -> EngineResult<()> {
        let mut s = self.state.lock().unwrap();
        if s.enrollment.is_none() {
            return Err(EngineFailure::Invalid(
                "Enroll this device with a server before recording.".into(),
            ));
        }
        if s.recorder != RecorderState::Idle {
            return Err(EngineFailure::Busy("Already recording.".into()));
        }
        s.recorder = RecorderState::Recording;
        s.session_id = Some(uuid::Uuid::now_v7().to_string());
        s.started = Some(Instant::now());
        s.started_at = now_rfc3339();
        s.last_seal = Instant::now();
        s.next_index = 0;
        s.tiles.clear();
        s.push_tile(SegmentTile {
            index: 0,
            state: SegmentState::Recording,
            recovered: false,
            duration_hns: 0,
            size_bytes: 0,
        });
        Ok(())
    }

    fn stop_recording(&self) -> EngineResult<()> {
        let mut s = self.state.lock().unwrap();
        if s.recorder != RecorderState::Recording {
            return Err(EngineFailure::Busy("Not recording.".into()));
        }
        let elapsed = s.started.map(|t| t.elapsed()).unwrap_or_default();
        // Seal the partial last segment.
        let index = s.next_index;
        let partial = s.last_seal.elapsed();
        let size = (650_000.0 * partial.as_secs_f32()) as u64;
        if let Some(t) = s.tile_mut(index) {
            t.state = SegmentState::Sealed;
            t.size_bytes = size;
            t.duration_hns = (partial.as_nanos() / 100) as i64;
        }
        s.queue.push_back((index, size.max(1), 0));
        let segments = index + 1;
        let session = RecentSession {
            session_id: s.session_id.clone().unwrap_or_default(),
            started_at: s.started_at.clone(),
            duration_hns: (elapsed.as_nanos() / 100) as i64,
            state: SessionState::Stopped,
            segments,
            verified_segments: segments.saturating_sub(s.queue.len() as u32),
            lost_segments: 0,
        };
        s.sessions.insert(0, session);
        s.recorder = RecorderState::Idle;
        s.started = None;
        s.session_id = None;
        Ok(())
    }

    fn set_input_logging(&self, enabled: bool) -> EngineResult<()> {
        self.state.lock().unwrap().settings.input_logging = enabled;
        Ok(())
    }

    fn set_uploads_paused(&self, paused: bool) -> EngineResult<()> {
        self.state.lock().unwrap().settings.uploads.paused = paused;
        Ok(())
    }

    fn choose_local_only(&self) -> EngineResult<()> {
        self.state.lock().unwrap().settings.local_only = true;
        Ok(())
    }

    fn toggle_input_logging(&self) -> EngineResult<bool> {
        let mut s = self.state.lock().unwrap();
        s.settings.input_logging = !s.settings.input_logging;
        Ok(s.settings.input_logging)
    }

    fn settings(&self) -> Settings {
        self.state.lock().unwrap().settings.clone()
    }

    fn save_settings(&self, mut settings: Settings, _confirm: bool) -> EngineResult<Settings> {
        let mut s = self.state.lock().unwrap();
        settings.server_url = s.settings.server_url.clone();
        settings.local_only |= s.settings.local_only;
        validate_settings(&settings)?;
        s.settings = settings;
        Ok(s.settings.clone())
    }

    fn enroll(
        &self,
        server_url: &str,
        enroll_key: &str,
        _confirm: bool,
    ) -> EngineResult<Enrollment> {
        let url = normalize_server_url(server_url)?;
        if enroll_key.trim().len() < 8 {
            return Err(EngineFailure::Invalid("The enrollment key is too short. Copy SEGCAP_ENROLL_KEY from the server's environment.".into()));
        }
        thread::sleep(Duration::from_millis(700));
        let e = Enrollment {
            device_id: uuid::Uuid::now_v7().to_string(),
            device_name: std::env::var("COMPUTERNAME").unwrap_or_else(|_| "EDIT-BAY-04".into()),
            server_url: url.clone(),
        };
        let mut s = self.state.lock().unwrap();
        s.settings.server_url = url;
        s.enrollment = Some(e.clone());
        Ok(e)
    }

    fn recent_sessions(&self) -> Vec<RecentSession> {
        self.state
            .lock()
            .unwrap()
            .sessions
            .iter()
            .take(5)
            .cloned()
            .collect()
    }

    fn dismiss_recovery(&self) {
        self.state.lock().unwrap().recovery = None;
    }
}

/// Validates a server address and returns its origin (`scheme://host[:port]`).
/// https is required; plain http is accepted only for a loopback host. User
/// names, passwords, paths, queries and fragments are refused rather than
/// silently dropped, so what the user typed is what the device talks to.
pub fn normalize_server_url(raw: &str) -> EngineResult<String> {
    let invalid = |m: &str| EngineFailure::Invalid(m.to_string());
    let example =
        "Enter the server address with https://, for example https://capture.example.com.";
    let u = url::Url::parse(raw.trim()).map_err(|_| invalid(example))?;
    let loopback = match u.host() {
        Some(url::Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => return Err(invalid(example)),
    };
    match u.scheme() {
        "https" => {}
        "http" if loopback => {}
        "http" => {
            return Err(invalid(
                "Use https:// for the server address. Plain http works only for localhost.",
            ))
        }
        _ => return Err(invalid(example)),
    }
    if !u.username().is_empty() || u.password().is_some() {
        return Err(invalid("Remove the user name and password from the server address; the enrollment key goes in its own field."));
    }
    if u.query().is_some() || u.fragment().is_some() || u.path() != "/" {
        return Err(invalid("Enter only the server address, without a path, for example https://capture.example.com."));
    }
    Ok(u.origin().ascii_serialization())
}

pub fn validate_settings(s: &Settings) -> EngineResult<()> {
    if !matches!(s.fps, 15 | 24 | 30 | 60) {
        return Err(EngineFailure::Invalid(
            "Frame rate must be 15, 24, 30 or 60 fps.".into(),
        ));
    }
    if !(1..=60).contains(&s.segment_seconds) {
        return Err(EngineFailure::Invalid(
            "Segment length must be between 1 and 60 seconds.".into(),
        ));
    }
    if s.bitrate_kbps
        .is_some_and(|b| !(100..=200_000).contains(&b))
    {
        return Err(EngineFailure::Invalid(
            "Video bitrate must be between 100 and 200000 kbit/s, or empty for automatic.".into(),
        ));
    }
    if s.data_dir.trim().is_empty() {
        return Err(EngineFailure::Invalid(
            "Choose a data folder for segments and the journal.".into(),
        ));
    }
    if !Path::new(s.data_dir.trim()).is_absolute() {
        return Err(EngineFailure::Invalid("Enter the data folder as a full path, for example C:\\Users\\you\\AppData\\Local\\segcap-data.".into()));
    }
    s.storage.validate().map_err(EngineFailure::Invalid)?;
    s.uploads.validate().map_err(EngineFailure::Invalid)?;
    if !s.server_url.is_empty() {
        normalize_server_url(&s.server_url)?;
    }
    if s.pause_hotkey.trim().is_empty() {
        return Err(EngineFailure::Invalid(
            "Set a shortcut for pausing input logging, for example Ctrl+Shift+F9.".into(),
        ));
    }
    s.redaction.validate().map_err(EngineFailure::Invalid)?;
    Ok(())
}

/// Resets every field [`validate_settings`] would refuse to its default and
/// returns what was reset, in the words the settings window uses. For
/// settings read from a file, which anything may have written.
pub fn repair_settings(s: &mut Settings) -> Vec<&'static str> {
    let d = Settings::default();
    let mut reset = Vec::new();
    if !matches!(s.fps, 15 | 24 | 30 | 60) {
        s.fps = d.fps;
        reset.push("frame rate");
    }
    if !(1..=60).contains(&s.segment_seconds) {
        s.segment_seconds = d.segment_seconds;
        reset.push("segment length");
    }
    if s.bitrate_kbps
        .is_some_and(|b| !(100..=200_000).contains(&b))
    {
        s.bitrate_kbps = d.bitrate_kbps;
        reset.push("video bitrate");
    }
    if s.data_dir.trim().is_empty() || !Path::new(s.data_dir.trim()).is_absolute() {
        s.data_dir = d.data_dir.clone();
        reset.push("data folder");
    }
    if s.uploads.validate().is_err() {
        // The pause is a choice, not a number that can be wrong.
        s.uploads = UploadSettings {
            paused: s.uploads.paused,
            ..d.uploads
        };
        reset.push("upload limits");
    }
    if s.storage.validate().is_err() {
        s.storage = d.storage.clone();
        reset.push("disk space limits");
    }
    if !s.server_url.is_empty() && normalize_server_url(&s.server_url).is_err() {
        s.server_url = d.server_url.clone();
        reset.push("server address");
    }
    if s.pause_hotkey.trim().is_empty() {
        s.pause_hotkey = d.pause_hotkey.clone();
        reset.push("pause shortcut");
    }
    // The redaction rules are never reset: see `repair_redaction`.
    if repair_redaction(s).is_some() {
        reset.push("programs that are not recorded");
    }
    // Whatever the checks above do not know about yet. The redaction
    // rules are kept: defaults would record more than the file asked for.
    let rules = std::mem::take(&mut s.redaction);
    if validate_settings(s).is_err() {
        *s = d;
        reset.push("all other settings");
    }
    s.redaction = rules;
    reset
}

/// Makes the redaction rules usable without ever recording more than they
/// asked for: a rule that cannot be used is dropped, every other rule is
/// kept, and "record only the listed programs" stays on even if its list
/// ends up empty (nothing is recorded then, until the list is filled in).
/// Returns one sentence for the user when anything was dropped.
///
/// Called on its own before [`repair_settings`] by a caller that wants
/// that sentence; `repair_settings` does the same repair if it was not.
pub fn repair_redaction(s: &mut Settings) -> Option<String> {
    let (rules, dropped) = std::mem::take(&mut s.redaction).repaired();
    s.redaction = rules;
    if dropped.is_empty() {
        return None;
    }
    // What was dropped can be anything a file may hold.
    let shown: Vec<String> = dropped
        .iter()
        .take(5)
        .map(|line| {
            let clean: String = line
                .chars()
                .map(|c| if c.is_control() { '?' } else { c })
                .take(60)
                .collect();
            format!("\"{clean}\"")
        })
        .collect();
    let more = match dropped.len() - shown.len() {
        0 => String::new(),
        n => format!(" and {n} more"),
    };
    let mut text = format!(
        "The settings file had entries in the lists of programs that cannot be used ({}{more}). They were left out; every other entry still applies.",
        shown.join(", ")
    );
    if s.redaction.allow_only && s.redaction.allowlist.is_empty() {
        text.push_str(" The list of programs to record is now empty, so nothing is recorded until you add a program in Settings.");
    }
    Some(text)
}

/// The built-in list of programs that are never recorded, for the
/// settings window's "restore" control.
pub fn builtin_blocklist() -> Vec<segcap_core::redaction::AppRule> {
    segcap_core::redaction::default_blocklist()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redaction_rules_are_checked_and_repaired_like_other_settings() {
        use segcap_core::redaction::AppRule;
        let mut s = Settings::default();
        assert!(validate_settings(&s).is_ok());
        // Out of the box password managers are never recorded.
        assert!(!s.redaction.blocklist.is_empty());
        assert!(!s.redaction.allow_only);

        s.redaction.blocklist.push(AppRule::app(""));
        match validate_settings(&s) {
            Err(EngineFailure::Invalid(why)) => assert!(why.contains("file name"), "{why}"),
            other => panic!("an empty rule was accepted: {other:?}"),
        }
        // A file with a rule that cannot be used loses that rule and
        // nothing else: the other rules stay, and so does "record only
        // the listed programs". (Falling back to the defaults here would
        // turn that mode off and record everything.)
        s.redaction.allow_only = true;
        s.redaction.allowlist = vec![AppRule::app("Resolve.exe"), AppRule::app("*")];
        s.redaction.blocklist.push(AppRule::app("Vault.exe"));
        let mut direct = s.clone();
        let notice = repair_redaction(&mut direct).expect("a notice");
        assert!(
            notice.contains("\"\"") && notice.contains("\"*\""),
            "{notice}"
        );
        assert!(!notice.contains("nothing is recorded"), "{notice}");
        assert_eq!(
            repair_settings(&mut s),
            vec!["programs that are not recorded"]
        );
        assert_eq!(s.redaction, direct.redaction);
        assert!(s.redaction.allow_only);
        assert_eq!(s.redaction.allowlist, vec![AppRule::app("Resolve.exe")]);
        let mut expected = RedactionRules::default().blocklist;
        expected.push(AppRule::app("Vault.exe"));
        assert_eq!(s.redaction.blocklist, expected);
        assert!(validate_settings(&s).is_ok());
        assert!(repair_settings(&mut s).is_empty());

        // The only allowed program was the unusable one: the mode stays
        // on with an empty list, nothing is recorded, and the notice
        // says so. Other broken settings do not change that.
        s.redaction.allowlist = vec![AppRule::app("")];
        s.fps = 7;
        let notice = repair_redaction(&mut s.clone()).expect("a notice");
        assert!(notice.contains("nothing is recorded"), "{notice}");
        assert_eq!(
            repair_settings(&mut s),
            vec!["frame rate", "programs that are not recorded"]
        );
        assert!(s.redaction.allow_only);
        assert!(s.redaction.allowlist.is_empty());
        assert_eq!(s.redaction.blocklist, expected);
        assert_eq!(s.fps, Settings::default().fps);
        assert_eq!(
            s.redaction
                .verdict(Some(&segcap_core::redaction::WindowInfo::new(
                    "notepad.exe",
                    "x"
                ))),
            Some(RedactionReason::NotAllowedApp)
        );
        // Saving such settings from the window is still refused, with
        // the sentence that says what to do.
        assert!(validate_settings(&s).is_err());

        // Settings written before the rules existed get the built-in list.
        let old: Settings = serde_json::from_str(r#"{"fps": 24}"#).unwrap();
        assert_eq!(old.redaction, RedactionRules::default());
        // An emptied list is the user's choice and stays empty.
        let emptied: Settings =
            serde_json::from_str(r#"{"redaction": {"blocklist": []}}"#).unwrap();
        assert!(emptied.redaction.blocklist.is_empty());
    }

    #[test]
    fn a_new_install_records_next_to_the_program_not_inside_it() {
        let local = Path::new("local");
        // Nothing there yet.
        assert_eq!(
            pick_default_data_dir(local, FolderFacts::default()),
            local.join("segcap-data")
        );
        // The installer has put the program into `segcap`: program files
        // are not recordings.
        let installed = FolderFacts {
            exists: true,
            ..FolderFacts::default()
        };
        assert_eq!(
            pick_default_data_dir(local, installed),
            local.join("segcap-data")
        );
    }

    #[test]
    fn an_existing_data_folder_keeps_being_used() {
        let local = Path::new("local");
        for (has_binding, has_journal) in [(true, false), (false, true), (true, true)] {
            let legacy = FolderFacts {
                exists: true,
                has_binding,
                has_journal,
            };
            assert_eq!(
                pick_default_data_dir(local, legacy),
                local.join("segcap"),
                "binding {has_binding}, journal {has_journal}"
            );
        }
        // Facts about a folder that is not there mean nothing.
        let gone = FolderFacts {
            exists: false,
            has_binding: true,
            has_journal: true,
        };
        assert_eq!(
            pick_default_data_dir(local, gone),
            local.join("segcap-data")
        );
    }

    #[test]
    fn folder_facts_are_read_from_disk_and_nothing_is_created() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join(LEGACY_DATA_FOLDER);
        assert_eq!(FolderFacts::of(&legacy), FolderFacts::default());
        std::fs::create_dir(&legacy).unwrap();
        std::fs::write(legacy.join("segcap-app.exe"), b"MZ").unwrap();
        assert!(!FolderFacts::of(&legacy).holds_recordings());
        assert_eq!(
            pick_default_data_dir(dir.path(), FolderFacts::of(&legacy)),
            dir.path().join(DATA_FOLDER)
        );
        std::fs::write(legacy.join(crate::binding::BINDING_FILE), b"{}").unwrap();
        assert!(FolderFacts::of(&legacy).holds_recordings());
        std::fs::remove_file(legacy.join(crate::binding::BINDING_FILE)).unwrap();
        std::fs::write(
            legacy.join(segcap_core::journal::JOURNAL_FILE_NAME),
            b"journal",
        )
        .unwrap();
        assert_eq!(
            pick_default_data_dir(dir.path(), FolderFacts::of(&legacy)),
            legacy
        );
        // Looking never makes the new folder.
        assert!(!dir.path().join(DATA_FOLDER).exists());
    }

    #[test]
    fn repair_resets_only_what_is_invalid() {
        let mut ok = Settings {
            fps: 60,
            ..Settings::default()
        };
        assert!(repair_settings(&mut ok).is_empty());
        assert_eq!(ok.fps, 60);

        let mut bad = Settings {
            fps: 0,
            segment_seconds: 4000,
            bitrate_kbps: Some(1),
            data_dir: "relative/segcap".into(),
            server_url: "http://capture.example.com/x".into(),
            pause_hotkey: " ".into(),
            audio: false,
            ..Settings::default()
        };
        assert_eq!(
            repair_settings(&mut bad),
            [
                "frame rate",
                "segment length",
                "video bitrate",
                "data folder",
                "server address",
                "pause shortcut"
            ]
        );
        assert!(validate_settings(&bad).is_ok());
        let d = Settings::default();
        assert_eq!((bad.fps, bad.segment_seconds), (d.fps, d.segment_seconds));
        assert_eq!(bad.data_dir, d.data_dir);
        assert_eq!(bad.server_url, "");
        // Valid fields are left alone.
        assert!(!bad.audio);
    }

    #[test]
    fn rfc3339_formats_known_dates() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339(1_733_412_345), "2024-12-05T15:25:45Z");
    }

    #[test]
    fn settings_validation() {
        let mut s = Settings::default();
        assert!(validate_settings(&s).is_ok());
        s.fps = 31;
        assert!(validate_settings(&s).is_err());
        s.fps = 30;
        s.data_dir = "relative\\segcap".into();
        assert!(validate_settings(&s).is_err());
        let mut s = Settings {
            segment_seconds: 0,
            ..Settings::default()
        };
        assert!(validate_settings(&s).is_err());
        s.segment_seconds = 4;
        s.bitrate_kbps = Some(50);
        assert!(validate_settings(&s).is_err());
        s.bitrate_kbps = Some(8000);
        assert!(validate_settings(&s).is_ok());
    }

    #[test]
    fn server_url_rules() {
        let ok = |u: &str| normalize_server_url(u).unwrap();
        let bad = |u: &str| assert!(normalize_server_url(u).is_err(), "{u} should be refused");
        assert_eq!(ok(" https://a.example.com/ "), "https://a.example.com");
        assert_eq!(
            ok("https://A.Example.com:8443"),
            "https://a.example.com:8443"
        );
        assert_eq!(ok("http://localhost:8080"), "http://localhost:8080");
        assert_eq!(ok("http://127.0.0.1:8080/"), "http://127.0.0.1:8080");
        assert_eq!(ok("http://[::1]:8080"), "http://[::1]:8080");
        bad("capture.example.com");
        bad("http://capture.example.com");
        bad("http://localhost.evil.example");
        bad("ftp://capture.example.com");
        bad("https://user:pw@capture.example.com");
        bad("https://capture.example.com/?next=x");
        bad("https://capture.example.com/#frag");
        bad("https://capture.example.com/api");
    }

    #[test]
    fn save_settings_keeps_server_url() {
        let e = MockEngine::new(
            Arc::new(|_| {}),
            MockOptions {
                demo: true,
                recovery: false,
            },
        );
        let mut s = e.settings();
        s.server_url = "https://elsewhere.example".into();
        s.fps = 60;
        let saved = e.save_settings(s, false).unwrap();
        assert_eq!(saved.server_url, "https://capture.example.com");
        assert_eq!(saved.fps, 60);
    }

    #[test]
    fn mock_starts_fresh_without_demo() {
        let e = MockEngine::new(Arc::new(|_| {}), MockOptions::default());
        let st = e.status();
        assert!(st.simulated && !st.enrolled);
        assert!(e.recent_sessions().is_empty());
        assert!(e.start_recording().is_err());
    }

    #[test]
    fn mock_seals_and_uploads() {
        let sink: EventSink = Arc::new(|_| {});
        let e = MockEngine::new(
            sink,
            MockOptions {
                demo: true,
                recovery: true,
            },
        );
        assert!(e.status().recovery.is_some());
        e.start_recording().unwrap();
        assert_eq!(e.status().state, RecorderState::Recording);
        assert!(e.start_recording().is_err());
        e.stop_recording().unwrap();
        assert_eq!(e.recent_sessions().len(), 3);
    }
}
