//! The boundary between the window/tray and the recorder.
//!
//! The UI only talks to an [`Engine`]. [`MockEngine`] simulates a recorder so
//! the app can be built and demoed anywhere; it is selected only by the
//! `mock-engine` cargo feature or `SEGCAP_MOCK=1`, and every status it returns
//! says `simulated: true` so the window can say so. [`RealEngine`] is the
//! place to wire `segcap-capture` (recording), `segcap-core` (journal,
//! recovery) and `segcap-uploader` (uploads, heartbeat). Until then it fails
//! every action with a clear error instead of panicking.
//!
//! Engines push asynchronous facts through an [`EventSink`]; the app layer
//! turns them into Tauri events. `status` is pulled every 500 ms by the app
//! while recording, so engines do not need to push it.

use segcap_core::model::{Hns, SegmentIndex, SegmentState, SessionState, HNS_PER_SEC};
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
    pub fps: u32,
    /// Segment being written now.
    pub current_segment: Option<SegmentIndex>,
    /// Up to the last 12 segments, oldest first, including the one recording.
    pub recent_segments: Vec<SegmentTile>,
    /// Recorder overhead (capture + encode + upload), percent of one machine.
    pub cpu_percent: f32,
    pub gpu_percent: f32,
    pub encoder_name: String,
    pub hardware_encoder: bool,
    pub input_logging: bool,
    pub backlog_segments: u32,
    pub backlog_bytes: u64,
    pub upload_rate_bps: u64,
    pub enrolled: bool,
    pub device_name: String,
    /// Last crash recovery, until the user dismisses it.
    pub recovery: Option<RecoveryReport>,
    /// True when the simulated engine is running: nothing is captured or
    /// uploaded.
    pub simulated: bool,
    /// Whether the pause shortcut is registered with the OS. Filled in by the
    /// app layer, which owns the shortcut.
    pub hotkey_registered: bool,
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
            gpu_percent: 0.0,
            encoder_name: String::new(),
            hardware_encoder: false,
            input_logging: settings.input_logging,
            backlog_segments: 0,
            backlog_bytes: 0,
            upload_rate_bps: 0,
            enrolled: false,
            device_name: String::new(),
            recovery: None,
            simulated: false,
            hotkey_registered: false,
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
pub struct Settings {
    pub server_url: String,
    pub fps: u32,
    pub encoder: EncoderPreference,
    pub capture_method: CaptureMethod,
    pub audio: bool,
    pub data_dir: String,
    pub input_logging: bool,
    /// Store foreground window titles in focus events. Titles can include
    /// document and file names.
    pub record_window_titles: bool,
    /// Global shortcut that pauses and resumes input logging.
    pub pause_hotkey: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            server_url: String::new(),
            fps: 30,
            encoder: EncoderPreference::Auto,
            capture_method: CaptureMethod::Auto,
            audio: true,
            data_dir: default_data_dir().to_string_lossy().into_owned(),
            input_logging: true,
            record_window_titles: true,
            pause_hotkey: "Ctrl+Shift+F9".into(),
        }
    }
}

pub fn default_data_dir() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("segcap")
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
    /// Sealed segments that survived intact.
    pub kept_segments: u32,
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
    fn stop_recording(&self) -> EngineResult<()>;
    /// Pause or resume input logging; video keeps recording. Writes an
    /// `InputLogging` event into the stream and persists the choice.
    fn set_input_logging(&self, enabled: bool) -> EngineResult<()>;
    fn settings(&self) -> Settings;
    /// Validate and persist. Capture settings apply from the next session.
    /// `server_url` is kept as it is: only `enroll` changes it.
    fn save_settings(&self, settings: Settings) -> EngineResult<Settings>;
    /// `POST /v1/devices` with the enrollment key; stores the device token.
    fn enroll(&self, server_url: &str, enroll_key: &str) -> EngineResult<Enrollment>;
    fn recent_sessions(&self) -> Vec<RecentSession>;
    /// Clear the recovery banner.
    fn dismiss_recovery(&self);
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
            gpu_percent: if recording { 5.9 + jitter2 * 2.2 } else { 0.0 },
            encoder_name: match s.settings.encoder {
                EncoderPreference::Software => "Microsoft H.264 Video Encoder MFT".into(),
                _ => "NVIDIA H.264 Encoder MFT".into(),
            },
            hardware_encoder: s.settings.encoder != EncoderPreference::Software,
            input_logging: s.settings.input_logging,
            backlog_segments: s.queue.len() as u32,
            backlog_bytes: s.queue.iter().map(|q| q.1 - q.2).sum(),
            upload_rate_bps: s.rate_bps,
            enrolled: s.enrollment.is_some(),
            device_name: s
                .enrollment
                .as_ref()
                .map(|e| e.device_name.clone())
                .unwrap_or_default(),
            recovery: s.recovery.clone(),
            simulated: true,
            hotkey_registered: false,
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

    fn settings(&self) -> Settings {
        self.state.lock().unwrap().settings.clone()
    }

    fn save_settings(&self, mut settings: Settings) -> EngineResult<Settings> {
        let mut s = self.state.lock().unwrap();
        settings.server_url = s.settings.server_url.clone();
        validate_settings(&settings)?;
        s.settings = settings;
        Ok(s.settings.clone())
    }

    fn enroll(&self, server_url: &str, enroll_key: &str) -> EngineResult<Enrollment> {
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
    if s.data_dir.trim().is_empty() {
        return Err(EngineFailure::Invalid(
            "Choose a data folder for segments and the journal.".into(),
        ));
    }
    if !Path::new(s.data_dir.trim()).is_absolute() {
        return Err(EngineFailure::Invalid("Enter the data folder as a full path, for example C:\\Users\\you\\AppData\\Local\\segcap.".into()));
    }
    if !s.server_url.is_empty() {
        normalize_server_url(&s.server_url)?;
    }
    if s.pause_hotkey.trim().is_empty() {
        return Err(EngineFailure::Invalid(
            "Set a shortcut for pausing input logging, for example Ctrl+Shift+F9.".into(),
        ));
    }
    Ok(())
}

/* ------------------------------------------------------------------ */
/* RealEngine                                                          */
/* ------------------------------------------------------------------ */

/// Message for every action the unwired engine cannot do.
pub const ENGINE_UNAVAILABLE: &str = "recorder engine not available in this build";

/// The production engine. Not wired yet: every action fails with
/// [`ENGINE_UNAVAILABLE`] and the comments say what to call. It never panics,
/// so a build without the recorder still opens, shows its state and quits.
pub struct RealEngine {
    #[allow(dead_code)]
    sink: EventSink,
    settings: Mutex<Settings>,
}

impl RealEngine {
    /// On construction:
    /// 1. Load settings from `<data_dir>/settings.json` (or defaults) and the
    ///    device token from the OS credential store (`enroll` puts it there).
    /// 2. Open the journal (`segcap_core::journal`) in `<data_dir>/journal.db`.
    /// 3. Run crash recovery (`segcap_core::recovery`) over sessions left in
    ///    `Recording` state: salvage partial segments to their last complete
    ///    fragment, mark empty ones `Lost`, set the session `Interrupted`, and
    ///    report a `crash_recovered` client event. Send the result through
    ///    `sink(EngineEvent::RecoveryReport(..))` and keep it for `status`.
    /// 4. Start the uploader (`segcap_uploader`) on the journal's backlog, with
    ///    a heartbeat every 15 s, forwarding progress as `UploadProgress`.
    pub fn new(sink: EventSink) -> Self {
        Self {
            sink,
            settings: Mutex::new(Settings::default()),
        }
    }

    fn unavailable<T>() -> EngineResult<T> {
        Err(EngineFailure::Internal(ENGINE_UNAVAILABLE.into()))
    }
}

impl Engine for RealEngine {
    fn status(&self) -> Status {
        // Combine: recorder state and session clock from the capture
        // pipeline (`segcap_capture`), the last 12 segment rows from the
        // journal, backlog and rate from the uploader, and process CPU plus
        // GPU engine utilisation (PDH `\GPU Engine(*)\Utilization Percentage`
        // filtered to this pid) for the overhead meters.
        Status::idle(&self.settings.lock().unwrap())
    }

    fn start_recording(&self) -> EngineResult<()> {
        // Create `SessionMeta` (SessionId::new(), encoder from the capture
        // probe honouring `Settings::encoder`), register it with the journal
        // and `PUT /v1/sessions/{id}` via the uploader (queued if offline),
        // then start `segcap_capture` with a segmenter callback that seals
        // segments into the journal and emits `SegmentSealed`.
        Self::unavailable()
    }

    fn stop_recording(&self) -> EngineResult<()> {
        // Stop capture, let the segmenter seal the last segment, set the
        // session `Stopped` in the journal and post the state to the server.
        // The uploader keeps draining the backlog.
        Self::unavailable()
    }

    fn set_input_logging(&self, _enabled: bool) -> EngineResult<()> {
        // Toggle the input hook in segcap_capture, write an
        // `InputEventKind::InputLogging { enabled }` event at the current
        // session time, send a `logging_paused`/`logging_resumed` client event
        // with `t_hns`, and persist `Settings::input_logging`.
        Self::unavailable()
    }

    fn settings(&self) -> Settings {
        // Read `settings.json` next to the journal (serde_json).
        self.settings.lock().unwrap().clone()
    }

    fn save_settings(&self, _settings: Settings) -> EngineResult<Settings> {
        // Keep `server_url`, validate_settings(), write atomically (temp file
        // + rename), apply `record_window_titles` and `input_logging` to a
        // running session now; fps, encoder, capture method and audio apply
        // from the next session.
        Self::unavailable()
    }

    fn enroll(&self, _server_url: &str, _enroll_key: &str) -> EngineResult<Enrollment> {
        // normalize_server_url(), then POST {origin}/v1/devices with
        // `Authorization: Bearer <key>` and {"name": COMPUTERNAME,
        // "os_version": ...}; store the returned token in the Windows
        // credential manager, never in settings.json.
        Self::unavailable()
    }

    fn recent_sessions(&self) -> Vec<RecentSession> {
        // Last 5 sessions from the journal with per-state segment counts.
        Vec::new()
    }

    fn dismiss_recovery(&self) {
        // Forget the in-memory recovery report.
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let saved = e.save_settings(s).unwrap();
        assert_eq!(saved.server_url, "https://capture.example.com");
        assert_eq!(saved.fps, 60);
    }

    #[test]
    fn real_engine_fails_softly() {
        let e = RealEngine::new(Arc::new(|_| {}));
        assert!(!e.status().simulated);
        assert!(
            matches!(e.start_recording(), Err(EngineFailure::Internal(m)) if m == ENGINE_UNAVAILABLE)
        );
        assert!(e.enroll("https://a.example.com", "key-key-key").is_err());
        assert!(e.recent_sessions().is_empty());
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
