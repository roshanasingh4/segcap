//! Shared data model. These types are the contract between the recorder,
//! the journal, the uploader and the server. Changing a serialized field is
//! a wire-format change: update `docs/api.md` in the same commit.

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
    MouseMove { x: i32, y: i32 },
    MouseButton {
        x: i32,
        y: i32,
        button: MouseButton,
        down: bool,
    },
    MouseWheel {
        x: i32,
        y: i32,
        delta: i32,
        horizontal: bool,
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
    },
    /// The foreground window changed (or its title changed). Titles can
    /// contain document names; `title` is empty when title capture is off.
    FocusChange {
        app: String,
        title: String,
        pid: u32,
    },
    /// Input logging was paused or resumed by the user.
    InputLogging { enabled: bool },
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
            },
        };
        let j = serde_json::to_value(&e).unwrap();
        assert_eq!(j["type"], "key");
        assert_eq!(j["t_hns"], 123);
        assert_eq!(j["vk"], 65);
    }
}
