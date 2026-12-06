//! Shared data model. These types are the contract between the recorder,
//! the journal, the uploader and the server. Changing a serialized field is
//! a wire-format change: update `docs/api.md` in the same commit.

use crate::redaction::{RedactionReason, RedactionScope};
use serde::{Deserialize, Serialize};
use std::fmt;
use uuid::Uuid;

/// Time in 100-nanosecond units ("HNS"), the native unit of Media Foundation
/// and QueryPerformanceCounter-derived timestamps. All tracks of a session
/// (video, audio, input events) share one origin: the session start.
pub type Hns = i64;
pub const HNS_PER_SEC: Hns = 10_000_000;
pub const HNS_PER_MS: Hns = 10_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, PartialOrd, Ord)]
#[serde(transparent)]
pub struct SessionId(pub Uuid);

impl SessionId {
    /// UUIDv7: time-ordered, so sessions sort by start time everywhere.
    pub fn new() -> Self {
        Self(Uuid::now_v7())
    }
}

impl Default for SessionId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for SessionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl std::str::FromStr for SessionId {
    type Err = uuid::Error;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(Self(Uuid::parse_str(s)?))
    }
}

/// Zero-based, contiguous within a session. A segment that could not be
/// kept (crash, missing file, repeated server rejection) stays in the
/// sequence as a `Lost` tombstone.
pub type SegmentIndex = u32;

/// Lifecycle of one segment on the client.
///
/// ```text
/// Recording -> Sealed -> Uploading -> Uploaded -> Verified
///     |                     |  ^
///     |                     +--+ (retry: Uploading -> Sealed on hard failure)
///     +-> Lost (crash left nothing salvageable)
///
/// Also: Sealed -> Uploaded (server already has it), Uploaded -> Sealed
/// (verification failed, re-upload), and Sealed/Uploading/Uploaded -> Lost
/// (terminal failure after the retry budget).
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SegmentState {
    /// File is open and being written.
    Recording,
    /// File is closed, fsynced, hashed. Immutable from here on.
    Sealed,
    /// A multipart upload exists; some parts may be done.
    Uploading,
    /// All parts uploaded and the server accepted `complete`.
    Uploaded,
    /// The server confirmed size, checksum and container integrity.
    Verified,
    /// Nothing playable survived (crash, missing file, or repeated server
    /// rejection). Kept as a tombstone so the server and dashboard can show
    /// the gap honestly.
    Lost,
}

impl SegmentState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Recording => "recording",
            Self::Sealed => "sealed",
            Self::Uploading => "uploading",
            Self::Uploaded => "uploaded",
            Self::Verified => "verified",
            Self::Lost => "lost",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "recording" => Self::Recording,
            "sealed" => Self::Sealed,
            "uploading" => Self::Uploading,
            "uploaded" => Self::Uploaded,
            "verified" => Self::Verified,
            "lost" => Self::Lost,
            _ => return None,
        })
    }

    /// The only legal transitions. The journal rejects everything else,
    /// with one exception that has a call of its own and is not listed
    /// here: `Lost -> Sealed` for a segment that was given up because its
    /// file was missing and whose file has been found again
    /// (`Journal::recover_lost`).
    pub fn can_transition_to(self, next: Self) -> bool {
        use SegmentState::*;
        matches!(
            (self, next),
            (Recording, Sealed)
                | (Recording, Lost)
                | (Sealed, Uploading)
                | (Uploading, Uploading)
                | (Uploading, Sealed)
                | (Uploading, Uploaded)
                | (Uploaded, Verified)
                | (Uploaded, Sealed)
                // Server says it already has this exact segment (crash between
                // `complete` and the journal update).
                | (Sealed, Uploaded)
                // Terminal failure: file missing or corrupt, or the server
                // rejected it after the retry budget. Reason in `last_error`.
                | (Sealed, Lost)
                | (Uploading, Lost)
                | (Uploaded, Lost)
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionState {
    /// Recorder is (or was, if the process died) writing segments.
    Recording,
    /// Recording stopped cleanly; uploads may still be draining.
    Stopped,
    /// The process died while recording. Set by crash recovery on next start.
    Interrupted,
}

impl SessionState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Recording => "recording",
            Self::Stopped => "stopped",
            Self::Interrupted => "interrupted",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "recording" => Self::Recording,
            "stopped" => Self::Stopped,
            "interrupted" => Self::Interrupted,
            _ => return None,
        })
    }
}

/// Facts about a sealed segment. Sent to the server when the upload starts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SegmentInfo {
    pub session_id: SessionId,
    pub index: SegmentIndex,
    /// Presentation time of the first sample, relative to session start.
    pub start_hns: Hns,
    pub duration_hns: Hns,
    pub size_bytes: u64,
    /// Lowercase hex SHA-256 of the whole file.
    pub sha256: String,
    /// True if crash recovery truncated this file to its last complete fragment.
    pub recovered: bool,
}

/// What the recorder captured, written once per session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionMeta {
    pub session_id: SessionId,
    /// Wall clock at session start, RFC 3339 UTC. Display only; never used for sync.
    pub started_at: String,
    pub device_name: String,
    pub os_version: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub video_codec: VideoCodec,
    pub encoder_name: String,
    pub hardware_encoder: bool,
    pub audio: bool,
    pub input_events: bool,
    pub segment_target_hns: Hns,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VideoCodec {
    H264,
    Hevc,
    Av1,
}

/// One input or context event, timestamped on the session clock.
/// Written as JSON Lines next to each segment (`seg_000012.events.jsonl`)
/// and uploaded with it, so video and events are always paired.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InputEvent {
    pub t_hns: Hns,
    #[serde(flatten)]
    pub kind: InputEventKind,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum InputEventKind {
    /// Absolute virtual-desktop coordinates in physical pixels. Movement is
    /// coalesced to at most one event per video frame.
    MouseMove {
        x: i32,
        y: i32,
    },
    MouseButton {
        x: i32,
        y: i32,
        button: MouseButton,
        down: bool,
        /// True when the event was synthesised by software (`SendInput`,
        /// remote control, automation) rather than a physical device.
        /// Omitted from the JSON when false.
        #[serde(default, skip_serializing_if = "is_false")]
        injected: bool,
    },
    MouseWheel {
        x: i32,
        y: i32,
        delta: i32,
        horizontal: bool,
        /// See `MouseButton::injected`.
        #[serde(default, skip_serializing_if = "is_false")]
        injected: bool,
    },
    /// Virtual-key code and scan code. segcap never stores text, but an
    /// ordered key stream can be turned back into what was typed, so event
    /// files are as sensitive as the video itself. The user can pause input
    /// logging at any time; see `InputLogging`.
    Key {
        vk: u32,
        scan: u32,
        down: bool,
        modifiers: Modifiers,
        /// See `MouseButton::injected`.
        #[serde(default, skip_serializing_if = "is_false")]
        injected: bool,
    },
    /// The foreground window changed (or its title changed). Titles can
    /// contain document names; `title` is empty when title capture is off.
    FocusChange {
        app: String,
        title: String,
        pid: u32,
        /// Window rectangle in virtual-desktop physical pixels, when known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rect: Option<PixelRect>,
        /// Stable id of the monitor that holds most of the window (matches
        /// `MonitorDesc::id` in the latest `display_geometry` event).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        monitor_id: Option<String>,
    },
    /// Input logging was paused or resumed by the user.
    InputLogging {
        enabled: bool,
    },
    /// What the video shows and how desktop coordinates map onto it. Emitted
    /// at session start (t = 0) and again whenever it changes mid-session
    /// (mode change, monitor moved, letterboxing).
    DisplayGeometry(Box<DisplayGeometry>),
    /// The pointer entered or left the captured monitor. Mouse events carry
    /// virtual-desktop coordinates for every monitor; this flag says whether
    /// the following ones are visible in the video.
    PointerMonitor {
        on_captured: bool,
        x: i32,
        y: i32,
    },
    /// The workstation was locked (Win+L, screen saver with password, ...).
    SessionLocked,
    SessionUnlocked,
    /// The OS reports user input but the hooks receive none (typically an
    /// elevated window is in the foreground). Input events are missing from
    /// here until `InputRestored`.
    InputBlind {
        /// Best effort: whether the foreground process is elevated.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        foreground_elevated: Option<bool>,
    },
    InputRestored,
    /// The system audio endpoint feeding the audio track changed state. The
    /// track itself is continuous; it holds silence while no endpoint is open.
    AudioEndpoint {
        state: AudioEndpointState,
        /// A short, stable, non-identifying tag for the endpoint (a hash of
        /// its device id), so a reader can tell "the same device came back"
        /// from "another device". Never the device's name: names are
        /// personal text ("Anna's AirPods") and these events are recorded
        /// even while input logging is paused.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        device: Option<String>,
        /// Endpoint mix format, e.g. `48000 Hz 2 ch F32`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        format: Option<String>,
    },
    /// There is no video for a stretch of session time: the disk writer
    /// could not keep up and frames were dropped, or the capture loop was
    /// blocked (a driver call that took seconds). The gap starts at
    /// `start_hns` and video resumes with a keyframe `duration_hns` later,
    /// in a new segment. `dropped_frames` counts the frame slots lost.
    VideoGap {
        start_hns: Hns,
        duration_hns: Hns,
        dropped_frames: u32,
    },
    /// The recorder began to leave something out on purpose (see
    /// `docs/privacy.md`). With `scope` `keys`, key events are replaced by
    /// `input_redacted` counts until `redaction_ended`. With `scope` `all`,
    /// the video frames are black and the audio is silent as well, mouse
    /// events are counted instead of recorded, and `focus_change` events
    /// carry `[redacted]` for the application and the title. At most one
    /// redaction is open at a time. Neither event ever names the window
    /// or the application that caused it.
    ///
    /// A redaction that is still open when a new segment starts is
    /// announced again as that segment's first event, with `continued`
    /// set and the segment's start as its time. Every segment therefore
    /// says by itself whether it begins inside a redaction, also when the
    /// segment before it is missing. A reader that follows the stream
    /// treats a `continued` event for the redaction it already knows as
    /// no news.
    RedactionStarted {
        reason: RedactionReason,
        scope: RedactionScope,
        /// See above. Omitted from the JSON when false.
        #[serde(default, skip_serializing_if = "is_false")]
        continued: bool,
    },
    /// The redaction opened by the last `redaction_started` is over. A
    /// session that ends inside a redaction has no such event.
    RedactionEnded {
        reason: RedactionReason,
        scope: RedactionScope,
    },
    /// Input that was not recorded during a redaction: how many key
    /// presses and how many mouse button presses and wheel steps there
    /// were between `start_hns` and `start_hns + duration_hns`. Counts and
    /// times only; which keys, where the pointer was and the order of
    /// presses inside the stretch are not kept. A stretch is at most about
    /// a second long. Stamped at the time it was written, like `video_gap`.
    InputRedacted {
        start_hns: Hns,
        duration_hns: Hns,
        keys: u32,
        pointer: u32,
    },
    /// A kind this build does not know (written by a newer recorder). Only
    /// ever produced by reading: readers skip such events, as the API
    /// contract asks, instead of failing on the whole file. The recorder
    /// never writes it.
    #[serde(other)]
    Unknown,
}

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioEndpointState {
    /// An endpoint was opened at session start.
    Opened,
    /// The endpoint went away (unplugged, disabled); silence follows.
    Lost,
    /// An endpoint is delivering audio again after `Lost` or `Unavailable`,
    /// or the default endpoint changed.
    Restored,
    /// No endpoint exists at session start; silence until one appears.
    Unavailable,
}

/// A rectangle in physical pixels. In virtual-desktop coordinates `left` and
/// `top` can be negative (monitors left of or above the primary one).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PixelRect {
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
}

impl PixelRect {
    pub fn contains(&self, x: i32, y: i32) -> bool {
        let (x, y) = (x as i64, y as i64);
        let (l, t) = (self.left as i64, self.top as i64);
        x >= l && y >= t && x < l + self.width as i64 && y < t + self.height as i64
    }
}

/// One monitor of the desktop topology.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MonitorDesc {
    /// Stable id: the monitor device interface path when the OS reports one
    /// (survives re-enumeration and reboots), else the GDI device name.
    pub id: String,
    /// GDI device name, e.g. `\\.\DISPLAY1`. Not stable across topology changes.
    #[serde(default)]
    pub name: String,
    /// Position and size in virtual-desktop physical pixels.
    pub rect: PixelRect,
    #[serde(default)]
    pub primary: bool,
}

/// Geometry of the recorded monitor and of the video made from it. Carried
/// by the `display_geometry` input event. Every field except the first four
/// is optional on the wire so older and newer writers stay compatible.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DisplayGeometry {
    /// Stable id of the recorded monitor (see `MonitorDesc::id`).
    pub monitor_id: String,
    /// The recorded monitor in virtual-desktop physical pixels.
    pub monitor_rect: PixelRect,
    /// Encoded video size.
    pub output_width: u32,
    pub output_height: u32,
    /// Where the monitor image sits inside the video frame (the rest is
    /// black letterbox or pillarbox).
    #[serde(default)]
    pub content_rect: PixelRect,
    /// Size of the captured image before scaling, upright.
    #[serde(default)]
    pub native_width: u32,
    #[serde(default)]
    pub native_height: u32,
    /// GDI device name of the recorded monitor.
    #[serde(default)]
    pub monitor_name: String,
    /// Effective DPI / 96 (1.0, 1.25, 1.5, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dpi_scale: Option<f32>,
    /// Display rotation in degrees clockwise (0, 90, 180, 270). The video is
    /// always upright; this is informational.
    #[serde(default)]
    pub rotation_degrees: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_hz: Option<f32>,
    /// True when the monitor runs in HDR (the video is 8-bit SDR regardless).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hdr_active: Option<bool>,
    /// `wgc` or `dxgi_duplication`.
    #[serde(default)]
    pub capture_method: String,
    /// Whether the mouse cursor is drawn into the video.
    #[serde(default)]
    pub cursor_in_video: bool,
    /// Input locale of the foreground window's thread when this event was
    /// written, as eight hex digits: layout handle in the high word,
    /// language id in the low word, e.g. `04090409` (US English). It is a
    /// snapshot; the user can switch layouts at any time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keyboard_layout: Option<String>,
    /// Local time minus UTC, in minutes, at session start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub utc_offset_minutes: Option<i32>,
    /// Every monitor attached to the desktop, including the recorded one.
    #[serde(default)]
    pub topology: Vec<MonitorDesc>,
}

impl DisplayGeometry {
    /// Map a virtual-desktop point (the coordinates of mouse events) to a
    /// pixel of the video frame. `None` when the point is not on the
    /// recorded monitor (it is then not visible in the video).
    pub fn map_point(&self, x: i32, y: i32) -> Option<(u32, u32)> {
        let m = &self.monitor_rect;
        let c = &self.content_rect;
        if !m.contains(x, y) || c.width == 0 || c.height == 0 {
            return None;
        }
        let rx = (x as i64 - m.left as i64) as u64;
        let ry = (y as i64 - m.top as i64) as u64;
        let ox = (rx * c.width as u64 / m.width as u64).min(c.width as u64 - 1);
        let oy = (ry * c.height as u64 / m.height as u64).min(c.height as u64 - 1);
        let px = c.left as i64 + ox as i64;
        let py = c.top as i64 + oy as i64;
        if px < 0 || py < 0 || px >= self.output_width as i64 || py >= self.output_height as i64 {
            return None;
        }
        Some((px as u32, py as u32))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    X1,
    X2,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Modifiers {
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
    pub win: bool,
}

pub fn segment_file_name(index: SegmentIndex) -> String {
    format!("seg_{index:06}.mp4")
}

pub fn events_file_name(index: SegmentIndex) -> String {
    format!("seg_{index:06}.events.jsonl")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transitions() {
        use SegmentState::*;
        assert!(Recording.can_transition_to(Sealed));
        assert!(!Sealed.can_transition_to(Recording));
        assert!(!Verified.can_transition_to(Sealed));
        assert!(!Lost.can_transition_to(Sealed));
        assert!(Sealed.can_transition_to(Uploaded));
        assert!(Uploaded.can_transition_to(Lost));
        assert!(!Verified.can_transition_to(Lost));
        for s in [Recording, Sealed, Uploading, Uploaded, Verified, Lost] {
            assert_eq!(SegmentState::parse(s.as_str()), Some(s));
        }
    }

    #[test]
    fn event_json_shape() {
        let e = InputEvent {
            t_hns: 123,
            kind: InputEventKind::Key {
                vk: 65,
                scan: 30,
                down: true,
                modifiers: Modifiers::default(),
                injected: false,
            },
        };
        let j = serde_json::to_value(&e).unwrap();
        assert_eq!(j["type"], "key");
        assert_eq!(j["t_hns"], 123);
        assert_eq!(j["vk"], 65);
        // The JSON of a non-injected event is unchanged from before the
        // field existed, and old lines without it still parse.
        assert!(j.get("injected").is_none());
        let old = r#"{"t_hns":1,"type":"key","vk":65,"scan":30,"down":true,"modifiers":{"ctrl":false,"shift":false,"alt":false,"win":false}}"#;
        let e: InputEvent = serde_json::from_str(old).unwrap();
        assert!(matches!(
            e.kind,
            InputEventKind::Key {
                injected: false,
                ..
            }
        ));
        let old = r#"{"t_hns":1,"type":"focus_change","app":"a.exe","title":"t","pid":4}"#;
        let e: InputEvent = serde_json::from_str(old).unwrap();
        assert!(matches!(
            e.kind,
            InputEventKind::FocusChange {
                rect: None,
                monitor_id: None,
                ..
            }
        ));
    }

    fn geometry() -> DisplayGeometry {
        DisplayGeometry {
            monitor_id: "MON-B".into(),
            monitor_rect: PixelRect {
                left: -1280,
                top: 0,
                width: 1280,
                height: 1024,
            },
            output_width: 1920,
            output_height: 1080,
            // 5:4 content pillarboxed into 16:9.
            content_rect: PixelRect {
                left: 285,
                top: 0,
                width: 1350,
                height: 1080,
            },
            native_width: 1280,
            native_height: 1024,
            monitor_name: r"\\.\DISPLAY2".into(),
            dpi_scale: Some(1.25),
            capture_method: "wgc".into(),
            cursor_in_video: true,
            topology: vec![MonitorDesc {
                id: "MON-B".into(),
                name: r"\\.\DISPLAY2".into(),
                rect: PixelRect {
                    left: -1280,
                    top: 0,
                    width: 1280,
                    height: 1024,
                },
                primary: false,
            }],
            ..Default::default()
        }
    }

    #[test]
    fn new_event_kinds_round_trip() {
        let kinds = vec![
            InputEventKind::DisplayGeometry(Box::new(geometry())),
            InputEventKind::PointerMonitor {
                on_captured: false,
                x: 5,
                y: -3,
            },
            InputEventKind::SessionLocked,
            InputEventKind::SessionUnlocked,
            InputEventKind::InputBlind {
                foreground_elevated: Some(true),
            },
            InputEventKind::InputRestored,
            InputEventKind::AudioEndpoint {
                state: AudioEndpointState::Unavailable,
                device: None,
                format: None,
            },
            InputEventKind::VideoGap {
                start_hns: 10,
                duration_hns: 20,
                dropped_frames: 3,
            },
            InputEventKind::MouseButton {
                x: 1,
                y: 2,
                button: MouseButton::Left,
                down: true,
                injected: true,
            },
            InputEventKind::RedactionStarted {
                reason: RedactionReason::BlockedApp,
                scope: RedactionScope::All,
                continued: false,
            },
            InputEventKind::RedactionStarted {
                reason: RedactionReason::BlockedApp,
                scope: RedactionScope::All,
                continued: true,
            },
            InputEventKind::RedactionEnded {
                reason: RedactionReason::PasswordField,
                scope: RedactionScope::Keys,
            },
            InputEventKind::InputRedacted {
                start_hns: 5,
                duration_hns: 2,
                keys: 9,
                pointer: 1,
            },
        ];
        for kind in kinds {
            let e = InputEvent { t_hns: 7, kind };
            let line = serde_json::to_string(&e).unwrap();
            let back: InputEvent = serde_json::from_str(&line).unwrap();
            assert_eq!(back, e, "{line}");
        }
        let j = serde_json::to_value(InputEvent {
            t_hns: 0,
            kind: InputEventKind::DisplayGeometry(Box::new(geometry())),
        })
        .unwrap();
        assert_eq!(j["type"], "display_geometry");
        assert_eq!(j["monitor_rect"]["left"], -1280);
        assert_eq!(j["topology"][0]["id"], "MON-B");
        let j = serde_json::to_value(InputEvent {
            t_hns: 0,
            kind: InputEventKind::SessionLocked,
        })
        .unwrap();
        assert_eq!(j, serde_json::json!({"t_hns": 0, "type": "session_locked"}));
        let j = serde_json::to_value(InputEvent {
            t_hns: 3,
            kind: InputEventKind::RedactionStarted {
                reason: RedactionReason::NotAllowedApp,
                scope: RedactionScope::All,
                continued: false,
            },
        })
        .unwrap();
        assert_eq!(
            j,
            serde_json::json!({
                "t_hns": 3, "type": "redaction_started",
                "reason": "not_allowed_app", "scope": "all"
            })
        );
        let j = serde_json::to_value(InputEvent {
            t_hns: 4,
            kind: InputEventKind::RedactionStarted {
                reason: RedactionReason::BlockedApp,
                scope: RedactionScope::All,
                continued: true,
            },
        })
        .unwrap();
        assert_eq!(
            j,
            serde_json::json!({
                "t_hns": 4, "type": "redaction_started",
                "reason": "blocked_app", "scope": "all", "continued": true
            })
        );
        let j = serde_json::to_value(InputEvent {
            t_hns: 9,
            kind: InputEventKind::InputRedacted {
                start_hns: 4,
                duration_hns: 5,
                keys: 7,
                pointer: 0,
            },
        })
        .unwrap();
        assert_eq!(
            j,
            serde_json::json!({
                "t_hns": 9, "type": "input_redacted",
                "start_hns": 4, "duration_hns": 5, "keys": 7, "pointer": 0
            })
        );
    }

    #[test]
    fn unknown_event_kinds_are_read_as_unknown_not_as_errors() {
        // A kind from a newer recorder, with fields this build never saw.
        let line = r#"{"t_hns":12,"type":"gaze_point","x":0.5,"nested":{"a":[1,2]}}"#;
        let e: InputEvent = serde_json::from_str(line).unwrap();
        assert_eq!(e.t_hns, 12);
        assert_eq!(e.kind, InputEventKind::Unknown);
        // A whole sidecar with one unknown line in the middle still reads.
        let file = [
            r#"{"t_hns":1,"type":"mouse_move","x":1,"y":2}"#,
            line,
            r#"{"t_hns":20,"type":"session_locked"}"#,
        ];
        let kinds: Vec<InputEventKind> = file
            .iter()
            .map(|l| serde_json::from_str::<InputEvent>(l).unwrap().kind)
            .filter(|k| *k != InputEventKind::Unknown)
            .collect();
        assert_eq!(
            kinds,
            vec![
                InputEventKind::MouseMove { x: 1, y: 2 },
                InputEventKind::SessionLocked
            ]
        );
        // A known kind with a broken payload is still an error.
        assert!(serde_json::from_str::<InputEvent>(r#"{"t_hns":1,"type":"mouse_move"}"#).is_err());
    }

    #[test]
    fn geometry_tolerates_missing_optional_fields() {
        let minimal = r#"{"t_hns":0,"type":"display_geometry","monitor_id":"m",
            "monitor_rect":{"left":0,"top":0,"width":1024,"height":768},
            "output_width":1024,"output_height":768}"#;
        let e: InputEvent = serde_json::from_str(minimal).unwrap();
        let InputEventKind::DisplayGeometry(g) = e.kind else {
            panic!("wrong kind")
        };
        assert!(g.topology.is_empty());
        assert_eq!(g.hdr_active, None);
        // No content rect recorded: nothing can be mapped.
        assert_eq!(g.map_point(10, 10), None);
    }

    #[test]
    fn maps_desktop_points_to_video_pixels() {
        let g = geometry();
        // Top-left of the monitor lands on the top-left of the content rect.
        assert_eq!(g.map_point(-1280, 0), Some((285, 0)));
        // Bottom-right pixel of the monitor: inside the last content pixels
        // (the mapping rounds down).
        assert_eq!(g.map_point(-1, 1023), Some((285 + 1348, 1078)));
        // Centre.
        assert_eq!(g.map_point(-640, 512), Some((285 + 675, 540)));
        // On another monitor (the primary, to the right) or outside: None.
        assert_eq!(g.map_point(0, 0), None);
        assert_eq!(g.map_point(-1281, 5), None);
        assert_eq!(g.map_point(-5, 1024), None);
        // Identity geometry maps 1:1.
        let id = DisplayGeometry {
            monitor_rect: PixelRect {
                left: 0,
                top: 0,
                width: 1024,
                height: 768,
            },
            output_width: 1024,
            output_height: 768,
            content_rect: PixelRect {
                left: 0,
                top: 0,
                width: 1024,
                height: 768,
            },
            ..Default::default()
        };
        assert_eq!(id.map_point(1023, 767), Some((1023, 767)));
        assert_eq!(id.map_point(17, 400), Some((17, 400)));
    }
}
