//! Dataset export: packages one recorded session into the directory an AI
//! lab trains from. The format is specified in `docs/dataset.md`; the
//! short version:
//!
//! ```text
//! <out>/
//!   manifest.json                  schema, session, clock, clips, gaps, totals, hashes
//!   events.jsonl                   every input event, time ordered, with its frame
//!   actions.jsonl                  the events reduced to clicks, drags, hotkeys, ...
//!   episodes.jsonl                 the session cut at idle time, focus changes and holes
//!   steps.parquet                  one row per action with its episode, as a table
//!   video/clip_0000.mp4            contiguous segments joined into one fMP4
//!   video/clip_0000.frames.jsonl   only for a clip that is not constant frame rate
//!   segments.jsonl                 the source segments and their checksums
//!   DATASET_CARD.md                counts, limitations and provenance of this export
//!   README.md                      the format in plain language
//!   frames/                        only with `keyframes`: pre-action frames as PNG
//! ```
//!
//! # How clips are made
//!
//! A clip is a pure remux: the init section (ftyp + moov) of its first
//! segment, then the moof + mdat pairs of every segment, byte for byte.
//! That is valid because the writer in [`crate::fmp4`] addresses sample
//! data relative to each moof (`default-base-is-moof`) and stamps decode
//! times on the session clock, so a fragment means the same thing at any
//! file offset. The only bytes changed are the `mfhd` sequence numbers,
//! renumbered 1..N per clip. Timestamps stay session absolute.
//!
//! A new clip starts after a gap, when the next segment does not begin
//! exactly where the previous one ended (the recorder dropped frames, or
//! was stopped and resumed), or when the init section changes. Inside a
//! clip, frame times never skip.
//!
//! # What the events say beyond input
//!
//! The recorder also writes context events (see
//! [`crate::model::InputEventKind`]). The exporter copies them like any
//! event and uses them where they change what the derived files mean:
//! `display_geometry` fills [`Manifest::display`] and maps pointer
//! positions of actions to video pixels; `pointer_monitor` says whether
//! an action is on the recorded monitor; `session_locked` and
//! `input_blind` spans interrupt actions and become episodes of their
//! own kind; `redaction_started` and `redaction_ended` (the recorder left
//! something out on purpose, see `docs/privacy.md`) do the same and are
//! listed in [`Manifest::capture_redaction`]; `video_gap` names the clip
//! boundary it explains. The
//! `injected` flag of input events is carried into actions, steps and
//! episodes. Event types this build does not know pass through
//! untouched unless something is redacted.
//!
//! # Guarantees
//!
//! - Only segments the journal has in `sealed` or a later state are read;
//!   a segment still `recording` is skipped and reported.
//! - Every segment's size and SHA-256 are checked against the journal
//!   before a byte of it is used, through the one handle that is then
//!   parsed and copied from; the copy hashes the file again as it reads
//!   and a difference fails the export ("segment changed during export").
//! - Media is streamed through a fixed buffer. What is held in memory is
//!   one segment's sample table, eight bytes per frame of the clip being
//!   written, and a capped number of events ([`MAX_HELD_EVENTS`]; in
//!   practice those of two segments).
//! - The export is built in a temporary directory beside the destination
//!   and renamed into place, so the destination is either absent or whole.
//!   Whatever way an export fails, an error or a panic, the temporary
//!   directory and any parent directory made for it are removed again.
//! - The same input gives a byte-identical export: nothing in it depends
//!   on the time, the machine or the paths involved.
//! - Segment and sidecar files are treated as hostile: parsing goes through
//!   [`fmp4::probe_detailed`] (capped, checked arithmetic), sidecars are
//!   size and line capped, event times outside [`MIN_EVENT_HNS`] to
//!   [`MAX_EVENT_HNS`] are refused when they are read, and every
//!   calculation on a value that comes from a file or the journal is
//!   checked or saturating. Nothing here panics on bad bytes.

use crate::actions::{
    Action, ActionKind, ActionThresholds, Injected, RawEvent, Reducer, ReducerOptions, VideoContext,
};
use crate::episodes::{
    ActionFacts, Episode, EpisodeClip, EpisodeThresholds, FocusTotals, Segmenter,
    DEFAULT_IDLE_GAP_HNS, MIN_IDLE_GAP_HNS,
};
use crate::fmp4::{self, VIDEO_TIMESCALE};
use crate::fsutil;
use crate::journal::{Journal, SegmentRow};
use crate::model::{
    DisplayGeometry, InputEventKind, PixelRect, SegmentIndex, SegmentState, SessionId, SessionMeta,
    VideoCodec, HNS_PER_SEC,
};
use crate::redaction::RedactionScope;
use crate::steps::{Step, StepsWriter, STEPS_SCHEMA};
use anyhow::Context;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// Version of the export layout and of `manifest.json`. Bumped on any
/// change a reader could notice.
pub const SCHEMA_VERSION: u32 = 5;
pub const MANIFEST_FILE: &str = "manifest.json";
pub const EVENTS_FILE: &str = "events.jsonl";
pub const ACTIONS_FILE: &str = "actions.jsonl";
pub const EPISODES_FILE: &str = "episodes.jsonl";
pub const STEPS_FILE: &str = "steps.parquet";
pub const SEGMENTS_FILE: &str = "segments.jsonl";
pub const CARD_FILE: &str = "DATASET_CARD.md";
/// Directory of the optional keyframes, and its index.
pub const FRAMES_DIR: &str = "frames";
pub const FRAMES_INDEX_FILE: &str = "frames/index.jsonl";
pub const DEFAULT_MAX_KEYFRAMES: u32 = 2000;
pub const README_FILE: &str = "README.md";
pub const VIDEO_DIR: &str = "video";

/// Init sections (ftyp + moov) are a few hundred bytes; anything above
/// this is not one of ours.
const MAX_INIT_BYTES: u64 = 8 * 1024 * 1024;
/// A sidecar larger than this is refused rather than loaded. The recorder
/// queues at most 100,000 events between two flushes and a line is 60 to
/// 130 bytes unless it carries a long window title, so a real sidecar
/// stays below this even in that worst case.
const MAX_EVENTS_FILE_BYTES: u64 = 16 * 1024 * 1024;
/// Events that may wait in memory for a later segment before the segment
/// that would exceed it is refused as `malformed_events`. An event waits
/// only while a later segment could still bring an older one, which the
/// per-segment time bound in `load_events` limits to about two segments.
pub const MAX_HELD_EVENTS: usize = 400_000;
/// Event times outside this range make a sidecar `malformed_events`. The
/// range is 2^53 HNS either side of the session start, about 28 years:
/// far beyond any session, small enough that the difference of two times
/// cannot overflow, and exactly the integers every JSON reader keeps
/// intact when it stores numbers as doubles.
pub const MAX_EVENT_HNS: i64 = 1 << 53;
pub const MIN_EVENT_HNS: i64 = -MAX_EVENT_HNS;
/// How long after the end of the session's last segment an event of that
/// segment may be stamped: this, or one segment length if that is longer.
/// The recorder flushes what is queued when it stops, which is input from
/// the moments after the last frame, not from hours later.
pub const MAX_TRAILING_EVENT_HNS: i64 = 3600 * HNS_PER_SEC;
const MAX_EVENT_LINE_BYTES: u64 = 1024 * 1024;
const MAX_EVENT_TYPE_BYTES: usize = 64;
/// Distinct event types counted in the manifest.
const MAX_EVENT_TYPES: usize = 256;
const COPY_BUFFER_BYTES: usize = 1024 * 1024;
/// Longest contributor id, consent version or content license.
const MAX_LABEL_CHARS: usize = 200;
const SEGMENT_CHAIN_RULE: &str = "chain = 32 zero bytes; for every line of segments.jsonl in \
     order: chain = sha256(chain || index as 4 bytes big endian || the 32 bytes of sha256); \
     segment_chain_sha256 is the final chain in hex";

/// Fields the export adds to every event; an input field of the same name
/// is dropped so the meaning of these is never in doubt.
const RESERVED_EVENT_FIELDS: [&str; 8] = [
    "i",
    "t_hns",
    "t_s",
    "frame",
    "frame_before",
    "clip",
    "clip_frame",
    "type",
];

/// What the caller can choose. Start from `ExportOptions::default()`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportOptions {
    /// Export a session that has unusable segments (lost according to the
    /// journal, or failing verification now), recording each run of them
    /// as a gap. Without this, the first such segment fails the export.
    pub include_lost_gaps: bool,
    /// Drop keyboard events. Like `no_titles`, this also switches the
    /// events to an allowlist: only the event types and fields of
    /// [`crate::model::InputEventKind`] survive.
    pub no_keys: bool,
    /// Blank window titles (the application name is kept).
    pub no_titles: bool,
    /// Turn typing runs into `type` actions that carry the text, read off
    /// a US keyboard layout. Off by default: it makes whatever was typed,
    /// passwords included, searchable as plain text. Cannot be combined
    /// with `no_keys`.
    pub reconstruct_text: bool,
    /// Downsample drag paths in `actions.jsonl`: drop points closer than
    /// this many pixels to the line between the points kept around them.
    /// 0 keeps every recorded point.
    pub drag_path_tolerance_px: u32,
    /// No input for this long is an `idle` span in `episodes.jsonl`.
    /// Default 30 s, at least 1 s.
    pub idle_gap_hns: i64,
    /// Opaque identifier of whoever recorded the session, copied to the
    /// manifest and the dataset card. The exporter knows none of these
    /// three; they are `null` unless the caller supplies them.
    pub contributor_id: Option<String>,
    /// Version of the consent terms the recording was made under.
    pub consent_version: Option<String>,
    /// Licence the content is offered under.
    pub content_license: Option<String>,
    /// Also extract the pre-action frame of every click, drag and hotkey
    /// as a PNG into `frames/`. Needs an `ffmpeg` binary on `PATH`, and
    /// fails without one. Everything outside `frames/` is byte for byte
    /// what it is without this option.
    pub keyframes: bool,
    /// At most this many keyframes are extracted (the first ones).
    pub max_keyframes: u32,
}

impl Default for ExportOptions {
    fn default() -> Self {
        Self {
            include_lost_gaps: false,
            no_keys: false,
            no_titles: false,
            reconstruct_text: false,
            drag_path_tolerance_px: 0,
            idle_gap_hns: DEFAULT_IDLE_GAP_HNS,
            contributor_id: None,
            consent_version: None,
            content_license: None,
            keyframes: false,
            max_keyframes: DEFAULT_MAX_KEYFRAMES,
        }
    }
}

/// What an export needed while it ran. Not part of the output.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ExportStats {
    /// Most events that waited in memory at once for a later segment.
    pub peak_held_events: usize,
}

/// Why a segment could not be exported. Serialized in the manifest's gaps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GapReason {
    /// The journal says the segment is lost (crash, missing file, or
    /// repeated server rejection).
    Lost,
    /// The journal has the segment but the file is gone (for example
    /// pruned after upload).
    MissingFile,
    SizeMismatch,
    Sha256Mismatch,
    /// Not a parseable segment, or one this exporter cannot join
    /// (reordered frames, absolute data offsets, foreign timescale).
    MalformedVideo,
    MissingEvents,
    MalformedEvents,
    /// Starts before the end of the video already exported.
    TimeOverlap,
}

impl GapReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Lost => "lost",
            Self::MissingFile => "missing_file",
            Self::SizeMismatch => "size_mismatch",
            Self::Sha256Mismatch => "sha256_mismatch",
            Self::MalformedVideo => "malformed_video",
            Self::MissingEvents => "missing_events",
            Self::MalformedEvents => "malformed_events",
            Self::TimeOverlap => "time_overlap",
        }
    }
}

/// Typed failures callers may want to match on (via `downcast_ref`).
#[derive(Debug, thiserror::Error)]
pub enum ExportError {
    #[error("session {0} is not in the journal")]
    UnknownSession(SessionId),
    #[error(
        "segment {index} cannot be exported: {} ({detail}); \
         pass --include-lost-gaps to export around it and record the gap",
        .reason.as_str()
    )]
    Segment {
        index: SegmentIndex,
        reason: GapReason,
        detail: String,
    },
    #[error("session {0} has no exportable segment")]
    NothingToExport(SessionId),
    #[error("output {0} already exists and is not an empty directory")]
    OutputExists(PathBuf),
}

// ---------------------------------------------------------------------------
// Manifest
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Manifest {
    pub schema_version: u32,
    /// Always `"segcap-dataset"`.
    pub format: String,
    /// True if the export is the whole session: no gaps and no segment
    /// skipped because it was still recording.
    pub complete: bool,
    pub session: ManifestSession,
    /// What the video shows and how pointer coordinates map onto it, from
    /// the session's first `display_geometry` event. `null` for a session
    /// recorded without one (or exported without it).
    pub display: Option<Display>,
    pub clock: ManifestClock,
    pub redaction: Redaction,
    /// What the recorder itself left out while it recorded: password
    /// fields, blocked applications, the secure desktop.
    pub capture_redaction: CaptureRedaction,
    /// How the derived files were made from the events.
    pub derivation: Derivation,
    pub provenance: Provenance,
    pub clips: Vec<Clip>,
    pub gaps: Vec<Gap>,
    /// Segments left out because the recorder had not sealed them yet.
    pub skipped_recording_segments: Vec<SegmentIndex>,
    pub totals: Totals,
    /// Every file of the export except this manifest, sorted by path.
    pub files: Vec<FileEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestSession {
    pub session_id: SessionId,
    /// Wall clock at session start, RFC 3339 UTC. For display; never
    /// used for synchronization.
    pub started_at: String,
    /// `recording`, `stopped` or `interrupted` at export time.
    pub state: String,
    pub width: u32,
    pub height: u32,
    /// Nominal frame rate the recorder was configured for.
    pub fps: u32,
    pub video_codec: VideoCodec,
    pub audio: bool,
    pub input_events: bool,
    pub encoder_name: String,
    pub hardware_encoder: bool,
    pub os_version: String,
}

/// The recorded monitor and the video made from it, as the first
/// `display_geometry` event of the export describes them. Later events
/// of that type (`geometry_events` counts them all) replace it from their
/// time on; they are in `events.jsonl`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Display {
    /// `i` of the event in `events.jsonl` this was read from.
    pub source_event: u64,
    /// `display_geometry` events in the export. More than one means the
    /// geometry changed during the session.
    pub geometry_events: u64,
    /// Stable id of the recorded monitor; `focus_change` events name the
    /// monitor of the focused window by the same id.
    pub monitor_id: String,
    /// The recorded monitor in virtual-desktop physical pixels, the
    /// coordinate space of `x` and `y` in events and actions.
    pub monitor_rect: PixelRect,
    /// Size of the video frame.
    pub output_width: u32,
    pub output_height: u32,
    /// Where the monitor's image sits inside the video frame; the rest is
    /// black. `null` if the recorder did not say, in which case
    /// coordinates cannot be mapped to video pixels.
    pub content_rect: Option<PixelRect>,
    /// Size of the captured image before scaling; `null` if not recorded.
    pub native_width: Option<u32>,
    pub native_height: Option<u32>,
    /// Display scaling: effective DPI / 96.
    pub dpi_scale: Option<f32>,
    pub rotation_degrees: u32,
    pub refresh_hz: Option<f32>,
    pub hdr_active: Option<bool>,
    /// `wgc` or `dxgi_duplication`; `null` if not recorded.
    pub capture_method: Option<String>,
    /// Whether the mouse cursor is drawn into the frames.
    pub cursor_in_video: bool,
    /// Input locale at the time of the event, eight hex digits: keyboard
    /// layout in the high half, language id in the low half. A snapshot.
    pub keyboard_layout: Option<String>,
    /// Local time minus UTC at session start, in minutes.
    pub utc_offset_minutes: Option<i32>,
    /// How to map `x`, `y` to a video pixel with the fields above.
    pub mapping: String,
}

/// Longest monitor id copied into the manifest.
const MAX_MONITOR_ID_CHARS: usize = 260;
const DISPLAY_MAPPING_RULE: &str = "a point (x, y) outside monitor_rect is not in the video; \
     otherwise x_video = content_rect.left + min(floor((x - monitor_rect.left) * \
     content_rect.width / monitor_rect.width), content_rect.width - 1), and the same for y \
     with top and height";

impl Display {
    fn new(source_event: u64, g: &DisplayGeometry) -> Self {
        let word = |s: &str, max: usize| {
            (!s.is_empty()).then(|| s.chars().filter(|c| !c.is_control()).take(max).collect())
        };
        let layout = g
            .keyboard_layout
            .as_deref()
            .filter(|l| l.len() == 8 && l.bytes().all(|b| b.is_ascii_hexdigit()));
        Self {
            source_event,
            geometry_events: 1,
            monitor_id: word(&g.monitor_id, MAX_MONITOR_ID_CHARS).unwrap_or_default(),
            monitor_rect: g.monitor_rect,
            output_width: g.output_width,
            output_height: g.output_height,
            content_rect: (g.content_rect.width > 0 && g.content_rect.height > 0)
                .then_some(g.content_rect),
            native_width: (g.native_width > 0).then_some(g.native_width),
            native_height: (g.native_height > 0).then_some(g.native_height),
            dpi_scale: g.dpi_scale.filter(|v| v.is_finite()),
            rotation_degrees: g.rotation_degrees,
            refresh_hz: g.refresh_hz.filter(|v| v.is_finite()),
            hdr_active: g.hdr_active,
            capture_method: word(&g.capture_method, 32),
            cursor_in_video: g.cursor_in_video,
            keyboard_layout: layout.map(str::to_ascii_lowercase),
            utc_offset_minutes: g.utc_offset_minutes,
            mapping: DISPLAY_MAPPING_RULE.to_string(),
        }
    }
}

/// How to read every time in the export.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestClock {
    /// `"hns"`: 100 ns units since session start.
    pub unit: String,
    pub hns_per_second: i64,
    pub origin: String,
    /// Ticks per second of the video track (`start_ticks`, `pts_ticks`).
    pub video_timescale: u32,
    /// `"session_absolute"`: a frame's timestamp inside a clip file is
    /// its time on the session clock, not an offset from the clip start.
    pub video_timestamps: String,
    pub hns_to_seconds: String,
    pub hns_to_ticks: String,
    pub time_to_frame: String,
    /// How an event's `frame_before` is derived.
    pub frame_before: String,
}

/// What the export removed from the events. The export never changes
/// video or audio; what the recorder blacked out while recording is in
/// [`CaptureRedaction`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Redaction {
    /// Keyboard events were removed.
    pub keys_removed: bool,
    /// Window titles were blanked.
    pub titles_removed: bool,
    /// True if either flag was set: only known event types and fields
    /// were kept.
    pub allowlist: bool,
    /// Events of a type the allowlist does not know, dropped.
    pub events_dropped_unknown: u64,
    /// Fields the allowlist does not know (or with a value of the wrong
    /// kind), dropped from events that were kept.
    pub fields_dropped_unknown: u64,
}

/// Most redacted spans listed in the manifest. All of them are counted,
/// and all of them are in `events.jsonl` and `episodes.jsonl`.
pub const MAX_LISTED_REDACTIONS: usize = 10_000;

/// What the recorder left out on purpose while it recorded, from the
/// `redaction_started`, `redaction_ended` and `input_redacted` events of
/// the export. With scope `all` the frames of a span are black and its
/// audio is silent; with scope `keys` only key events are missing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureRedaction {
    /// `redaction_started` events in the export.
    pub spans: u64,
    pub spans_by_reason: BTreeMap<String, u64>,
    /// Session time inside spans of scope `all` and of scope `keys`
    /// whose end is known.
    pub all_hns: i64,
    pub keys_hns: i64,
    /// Key presses, and mouse button presses and wheel steps, that were
    /// counted instead of recorded (sums over `input_redacted` events).
    pub keys_redacted: u64,
    pub pointer_redacted: u64,
    /// The spans, in time order; the first [`MAX_LISTED_REDACTIONS`].
    pub listed: Vec<RedactedSpan>,
    /// True if there are more spans than are listed.
    pub truncated: bool,
}

/// One stretch the recorder redacted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedactedSpan {
    /// `password_field`, `blocked_app`, `not_allowed_app`,
    /// `secure_desktop`, `unknown_app`, `unknown_focus` or `other`.
    pub reason: String,
    /// `keys` or `all`.
    pub scope: String,
    pub t_start_hns: i64,
    /// `null` if no `redaction_ended` follows: the session ended inside
    /// the span, or the event that ended it is in a gap.
    pub t_end_hns: Option<i64>,
    /// `i` of the `redaction_started` event in `events.jsonl`, and of the
    /// `redaction_ended` event.
    pub start_event: u64,
    pub end_event: Option<u64>,
}

impl CaptureRedaction {
    fn close(&mut self, open: Option<usize>, end: Option<(i64, u64)>) {
        let Some((t_end, i)) = end else {
            return;
        };
        // Counted even when the span is past the listing limit.
        if let Some(span) = open.and_then(|n| self.listed.get_mut(n)) {
            span.t_end_hns = Some(t_end);
            span.end_event = Some(i);
        }
    }
}

/// Follows the redaction events of `events.jsonl`.
#[derive(Default)]
struct RedactionScan {
    out: CaptureRedaction,
    /// The span that is open: its place in `listed` (if it is listed),
    /// its start and whether its scope is `keys`.
    open: Option<(Option<usize>, i64, bool)>,
}

impl RedactionScan {
    fn event(&mut self, e: &RawEvent) {
        match &e.kind {
            Some(InputEventKind::RedactionStarted {
                reason,
                scope,
                continued,
            }) => {
                // The recorder saying again, at the start of a segment,
                // that the open redaction goes on: the same span. (With
                // no span open its start is missing; it starts here.)
                let same = |(listed, _, _): &(Option<usize>, i64, bool)| {
                    listed.is_none_or(|at| self.out.listed[at].reason == reason.as_str())
                };
                if *continued && self.open.as_ref().is_some_and(same) {
                    return;
                }
                // A start while a span is open: its end was lost. The
                // open one keeps `t_end_hns: null`.
                self.out.spans += 1;
                *self
                    .out
                    .spans_by_reason
                    .entry(reason.as_str().to_string())
                    .or_insert(0) += 1;
                let listed = (self.out.listed.len() < MAX_LISTED_REDACTIONS).then(|| {
                    self.out.listed.push(RedactedSpan {
                        reason: reason.as_str().to_string(),
                        scope: scope.as_str().to_string(),
                        t_start_hns: e.t_hns,
                        t_end_hns: None,
                        start_event: e.i,
                        end_event: None,
                    });
                    self.out.listed.len() - 1
                });
                self.out.truncated |= listed.is_none();
                self.open = Some((listed, e.t_hns, *scope == RedactionScope::Keys));
            }
            Some(InputEventKind::RedactionEnded { .. }) => {
                if let Some((listed, start, keys)) = self.open.take() {
                    let length = e.t_hns.saturating_sub(start).max(0);
                    let total = if keys {
                        &mut self.out.keys_hns
                    } else {
                        &mut self.out.all_hns
                    };
                    *total = total.saturating_add(length);
                    self.out.close(listed, Some((e.t_hns, e.i)));
                }
            }
            Some(InputEventKind::InputRedacted { keys, pointer, .. }) => {
                self.out.keys_redacted += u64::from(*keys);
                self.out.pointer_redacted += u64::from(*pointer);
            }
            _ => {}
        }
    }
}

/// The settings of the action reduction, so that a consumer knows what a
/// "double click" or a "drag" meant when this export was made.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Derivation {
    /// True if typing runs were written as `type` actions with their text.
    pub reconstruct_text: bool,
    pub action_thresholds: ActionThresholds,
    pub episode_thresholds: EpisodeThresholds,
    /// The application with the most focused time: episodes with another
    /// one in front are `away`. `null` if focus was never reported.
    pub primary_app: Option<String>,
    /// Schema of `steps.parquet`, in Parquet's message notation.
    pub steps_schema: String,
}

/// Where the export came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Provenance {
    /// Source segments in the export (lines of `segments.jsonl`).
    pub segments: u32,
    /// One hash over the checksums of all of them, in order.
    pub segment_chain_sha256: String,
    pub segment_chain_rule: String,
    /// Supplied by the caller; `null` if not.
    pub contributor_id: Option<String>,
    pub consent_version: Option<String>,
    pub content_license: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Clip {
    pub index: u32,
    /// Path inside the export, with forward slashes.
    pub file: String,
    pub first_segment: SegmentIndex,
    pub last_segment: SegmentIndex,
    /// Why this clip does not continue the previous one: `session_start`,
    /// `gap`, `video_gap`, `time_discontinuity` or `init_change`.
    pub starts_after: String,
    pub width: u32,
    pub height: u32,
    pub has_audio: bool,
    pub fragments: u32,
    /// Session-wide index of this clip's first frame.
    pub first_frame: u64,
    pub frame_count: u64,
    /// Time of the first frame, in video ticks and in HNS.
    pub start_ticks: u64,
    pub start_hns: i64,
    /// End of the last frame.
    pub end_ticks: u64,
    pub duration_hns: i64,
    /// True if every frame starts exactly `frame_duration_ticks` after the
    /// one before: frame `i` is at `start_ticks + i * frame_duration_ticks`.
    pub cfr: bool,
    /// Present when `cfr` is true.
    pub frame_duration_ticks: Option<u64>,
    /// Present when `cfr` is false: per-frame times, one JSON line each.
    pub frames_file: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Gap {
    pub first_segment: SegmentIndex,
    pub last_segment: SegmentIndex,
    /// Where the missing stretch starts and how long it is, when the
    /// journal and the neighbouring segments say enough to know.
    pub start_hns: Option<i64>,
    pub duration_hns: Option<i64>,
    pub segments: Vec<GapSegment>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GapSegment {
    pub index: SegmentIndex,
    pub reason: GapReason,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Totals {
    pub clips: u32,
    pub gaps: u32,
    pub segments_exported: u32,
    pub segments_lost: u32,
    pub frames: u64,
    /// Sum of the clip durations.
    pub duration_hns: i64,
    /// Bytes of the source segment files that were exported.
    pub source_bytes: u64,
    /// Bytes of every file in `files`.
    pub bytes: u64,
    pub events: u64,
    pub events_by_type: BTreeMap<String, u64>,
    /// Events that fall outside every clip (`frame` is null).
    pub events_without_frame: u64,
    /// Events left out because an earlier segment's sidecar had already
    /// brought the very same event (same time, type and fields).
    pub duplicate_events_dropped: u64,
    /// Lines of `actions.jsonl`.
    pub actions: u64,
    pub actions_by_type: BTreeMap<String, u64>,
    /// Lines of `episodes.jsonl`, of every kind.
    pub episodes: u64,
    pub episodes_by_kind: BTreeMap<String, u64>,
    /// Rows of `steps.parquet`: one per action.
    pub steps: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntry {
    pub path: String,
    pub bytes: u64,
    /// Lowercase hex.
    pub sha256: String,
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

/// Export `session` from `journal` into the directory `out`, which must
/// not exist or be empty. Returns the manifest that was written.
pub fn export_session(
    journal: &Journal,
    session: SessionId,
    out: &Path,
    opts: &ExportOptions,
) -> anyhow::Result<Manifest> {
    export_session_with_stats(journal, session, out, opts).map(|(manifest, _)| manifest)
}

/// [`export_session`], also reporting what the export needed while it ran.
pub fn export_session_with_stats(
    journal: &Journal,
    session: SessionId,
    out: &Path,
    opts: &ExportOptions,
) -> anyhow::Result<(Manifest, ExportStats)> {
    anyhow::ensure!(
        !(opts.reconstruct_text && opts.no_keys),
        "text cannot be reconstructed from an export without key events: \
         --reconstruct-text and --no-keys exclude each other"
    );
    anyhow::ensure!(
        opts.idle_gap_hns >= MIN_IDLE_GAP_HNS,
        "the idle gap must be at least one second"
    );
    for (name, value) in [
        ("contributor id", &opts.contributor_id),
        ("consent version", &opts.consent_version),
        ("content license", &opts.content_license),
    ] {
        // These end up in a JSON file and a Markdown file as they are.
        let ok = value.as_ref().is_none_or(|v| {
            !v.is_empty()
                && v.chars().count() <= MAX_LABEL_CHARS
                && !v.chars().any(char::is_control)
        });
        anyhow::ensure!(
            ok,
            "the {name} must be one line of 1 to {MAX_LABEL_CHARS} characters"
        );
    }
    if opts.keyframes {
        // Before any work is done, not after an hour of copying.
        require_ffmpeg()?;
    }
    let row = journal
        .session(session)?
        .ok_or(ExportError::UnknownSession(session))?;
    let mut segments = journal.segments(session)?;
    segments.sort_by_key(|s| s.index);

    let out = std::path::absolute(out).with_context(|| format!("resolve {}", out.display()))?;
    ensure_absent_or_empty(&out)?;
    let (Some(parent), Some(name)) = (out.parent(), out.file_name()) else {
        anyhow::bail!("output {} has no parent directory", out.display());
    };
    let mut scratch = Scratch::create(parent, name)?;
    let built = build(&scratch.tmp, &row.meta, row.state.as_str(), &segments, opts)?;
    publish(&scratch.tmp, &out, parent)?;
    scratch.published = true;
    Ok(built)
}

/// Distinguishes the exports of one process from each other.
static EXPORT_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// What an export puts on disk before it is published: the temporary
/// directory it is built in, and the parent directories that did not
/// exist. Dropping it takes all of that away again unless the export was
/// published, so nothing is left behind by an error, or by a panic.
struct Scratch {
    tmp: PathBuf,
    /// Directories this export created above `tmp`, deepest first.
    created_parents: Vec<PathBuf>,
    published: bool,
}

impl Scratch {
    /// Create `parent` if needed and, inside it, an empty directory with
    /// a name no other export uses.
    fn create(parent: &Path, name: &std::ffi::OsStr) -> anyhow::Result<Self> {
        let created_parents: Vec<PathBuf> = parent
            .ancestors()
            .take_while(|dir| !dir.as_os_str().is_empty() && !dir.exists())
            .map(Path::to_path_buf)
            .collect();
        let mut scratch = Self {
            tmp: PathBuf::new(),
            created_parents,
            published: false,
        };
        std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
        // Process, export within the process, and the clock: two exports
        // to the same destination never share a directory, whether they
        // run in one process or in several. The name is not part of the
        // output.
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let mut tmp_name = std::ffi::OsString::from(".");
        tmp_name.push(name);
        tmp_name.push(format!(
            ".tmp-{}-{}-{nanos:08x}",
            std::process::id(),
            EXPORT_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        ));
        let tmp = parent.join(tmp_name);
        // `create_dir` fails if the name is taken, so the directory that
        // is removed on failure is always one made here.
        std::fs::create_dir(&tmp).with_context(|| format!("create {}", tmp.display()))?;
        scratch.tmp = tmp;
        Ok(scratch)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if self.published {
            return;
        }
        if !self.tmp.as_os_str().is_empty() {
            if let Err(e) = remove_dir_all_if_exists(&self.tmp) {
                tracing::warn!(
                    dir = %self.tmp.display(),
                    error = %e,
                    "could not remove the partial export"
                );
            }
        }
        // `remove_dir` only removes an empty directory: a parent that
        // something else has started to use meanwhile stays.
        for dir in &self.created_parents {
            if std::fs::remove_dir(dir).is_err() {
                break;
            }
        }
    }
}

fn ensure_absent_or_empty(out: &Path) -> anyhow::Result<()> {
    match std::fs::read_dir(out) {
        Ok(mut entries) => match entries.next() {
            None => Ok(()),
            Some(Ok(_)) => Err(ExportError::OutputExists(out.to_path_buf()).into()),
            Some(Err(e)) => Err(e).with_context(|| format!("read {}", out.display())),
        },
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        // A file, or a directory we cannot list: either way not ours to replace.
        Err(_) => Err(ExportError::OutputExists(out.to_path_buf()).into()),
    }
}

fn remove_dir_all_if_exists(dir: &Path) -> anyhow::Result<()> {
    match std::fs::remove_dir_all(dir) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("remove {}", dir.display())),
    }
}

/// Move the finished temporary directory into place.
fn publish(tmp: &Path, out: &Path, parent: &Path) -> anyhow::Result<()> {
    fsutil::sync_dir(&tmp.join(VIDEO_DIR))?;
    let frames = tmp.join(FRAMES_DIR);
    if frames.is_dir() {
        fsutil::sync_dir(&frames)?;
    }
    fsutil::sync_dir(tmp)?;
    // `remove_dir` only removes an empty directory, so this cannot destroy
    // anything that appeared since the first check. (Renaming a directory
    // over an existing one is not portable.)
    match std::fs::remove_dir(out) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(_) => return Err(ExportError::OutputExists(out.to_path_buf()).into()),
    }
    std::fs::rename(tmp, out)
        .with_context(|| format!("rename {} to {}", tmp.display(), out.display()))?;
    fsutil::sync_dir(parent)
}

// ---------------------------------------------------------------------------
// Output files
// ---------------------------------------------------------------------------

/// A file being written, hashed as it goes so nothing is read back.
struct HashingWriter {
    rel: String,
    path: PathBuf,
    inner: BufWriter<File>,
    hasher: Sha256,
    bytes: u64,
}

impl HashingWriter {
    fn create(root: &Path, rel: &str) -> anyhow::Result<Self> {
        let path = root.join(rel);
        let file = File::create_new(&path).with_context(|| format!("create {}", path.display()))?;
        Ok(Self {
            rel: rel.to_string(),
            path,
            inner: BufWriter::with_capacity(256 * 1024, file),
            hasher: Sha256::new(),
            bytes: 0,
        })
    }

    fn put(&mut self, data: &[u8]) -> anyhow::Result<()> {
        self.inner
            .write_all(data)
            .with_context(|| format!("write {}", self.path.display()))?;
        self.hasher.update(data);
        self.bytes += data.len() as u64;
        Ok(())
    }

    /// Flush, fsync and describe the file.
    fn finish(self) -> anyhow::Result<FileEntry> {
        let file = self
            .inner
            .into_inner()
            .map_err(|e| e.into_error())
            .with_context(|| format!("flush {}", self.path.display()))?;
        file.sync_all()
            .with_context(|| format!("fsync {}", self.path.display()))?;
        Ok(FileEntry {
            path: self.rel,
            bytes: self.bytes,
            sha256: hex::encode(self.hasher.finalize()),
        })
    }
}

/// For writers that want a `Write` (the Parquet writer): same accounting.
impl Write for HashingWriter {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.inner.write_all(data)?;
        self.hasher.update(data);
        self.bytes += data.len() as u64;
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

fn write_small(root: &Path, rel: &str, data: &[u8]) -> anyhow::Result<FileEntry> {
    let mut w = HashingWriter::create(root, rel)?;
    w.put(data)?;
    w.finish()
}

// ---------------------------------------------------------------------------
// Frame timelines
// ---------------------------------------------------------------------------

/// Start times of a clip's frames, in video ticks.
#[derive(Debug)]
enum FrameTimes {
    /// Frame `i` starts at `start + i * step`.
    Constant {
        step: u64,
        count: u64,
    },
    Table(Vec<u64>),
}

/// A finished clip, as the event mapper needs it.
#[derive(Debug)]
struct Timeline {
    start: u64,
    end: u64,
    first_frame: u64,
    times: FrameTimes,
}

/// Index of the frame on screen at `tick`: the last one that starts at or
/// before it. `times` is non-empty, ascending and starts at or before `tick`.
fn frame_in_table(times: &[u64], tick: u64) -> u64 {
    (times.partition_point(|&t| t <= tick) as u64).saturating_sub(1)
}

impl Timeline {
    fn frame_at(&self, tick: u64) -> u64 {
        match &self.times {
            FrameTimes::Constant { step, count } => {
                (tick.saturating_sub(self.start) / (*step).max(1)).min(count.saturating_sub(1))
            }
            FrameTimes::Table(t) => frame_in_table(t, tick),
        }
    }

    /// Index within the clip of the first frame that starts at or after
    /// `tick`, if the clip has one.
    fn frame_at_or_after(&self, tick: u64) -> Option<u64> {
        match &self.times {
            FrameTimes::Constant { step, count } => {
                let k = tick.saturating_sub(self.start).div_ceil((*step).max(1));
                (k < *count).then_some(k)
            }
            FrameTimes::Table(t) => {
                let k = t.partition_point(|&pts| pts < tick);
                (k < t.len()).then_some(k as u64)
            }
        }
    }

    /// Start time of frame `k` of the clip.
    fn pts(&self, k: u64) -> u64 {
        match &self.times {
            FrameTimes::Constant { step, .. } => self.start.saturating_add(k.saturating_mul(*step)),
            FrameTimes::Table(t) => t.get(k as usize).copied().unwrap_or(self.end),
        }
    }
}

/// If every frame starts the same number of ticks after the previous one,
/// that number. A single frame lasts until the end of the clip.
fn constant_step(times: &[u64], end: u64) -> Option<u64> {
    let first = *times.first()?;
    let Some(&second) = times.get(1) else {
        return Some(end.saturating_sub(first));
    };
    let step = second.checked_sub(first)?;
    times
        .windows(2)
        .all(|w| w[1].checked_sub(w[0]) == Some(step))
        .then_some(step)
}

fn ticks_to_hns(ticks: u64) -> i64 {
    fmp4::ticks_to_hns(i64::try_from(ticks).unwrap_or(i64::MAX), VIDEO_TIMESCALE)
}

/// `hns` as decimal seconds with all seven digits, exact (no float).
fn seconds(hns: i64) -> String {
    let sign = if hns < 0 { "-" } else { "" };
    let abs = hns.unsigned_abs();
    let per = HNS_PER_SEC as u64;
    format!("{sign}{}.{:07}", abs / per, abs % per)
}

// ---------------------------------------------------------------------------
// Segments
// ---------------------------------------------------------------------------

/// A reason plus the specifics for the error message.
struct Problem {
    reason: GapReason,
    detail: String,
}

fn problem<T>(reason: GapReason, detail: impl Into<String>) -> anyhow::Result<Result<T, Problem>> {
    Ok(Err(Problem {
        reason,
        detail: detail.into(),
    }))
}

/// A verified segment, ready to append.
struct Prepared {
    file: File,
    init: Vec<u8>,
    width: u32,
    height: u32,
    has_audio: bool,
    /// (offset, len, absolute offset of the mfhd sequence number).
    fragments: Vec<(u64, u64, Option<u64>)>,
    /// Start of every video frame, ascending.
    times: Vec<u64>,
    end: u64,
    source_bytes: u64,
    /// The journal's SHA-256, which the file matched when it was checked.
    sha256: String,
    events: Vec<Event>,
    dropped: Dropped,
}

/// Check one journal row against the files it names. The outer error is
/// an I/O failure (always fatal); the inner one says the segment itself is
/// unusable.
///
/// The segment file is opened once: the checksum, the parse and (later)
/// the copy all go through that handle, so they see the same file even if
/// the path is replaced meanwhile.
fn prepare(
    row: &SegmentRow,
    exported_until: u64,
    is_last: bool,
    opts: &ExportOptions,
) -> anyhow::Result<Result<Prepared, Problem>> {
    use GapReason::*;
    if row.state == SegmentState::Lost {
        return problem(Lost, "the journal marks it lost");
    }
    let Some(info) = &row.info else {
        return problem(Lost, "the journal has no size or checksum for it");
    };
    let path = &row.path;
    let mut file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return problem(MissingFile, format!("{} does not exist", path.display()));
        }
        Err(e) => return Err(e).with_context(|| format!("open {}", path.display())),
    };
    let len = file
        .metadata()
        .with_context(|| format!("stat {}", path.display()))?
        .len();
    if len != info.size_bytes {
        return problem(
            SizeMismatch,
            format!("journal says {} bytes, file has {len}", info.size_bytes),
        );
    }
    let sha256 =
        fsutil::sha256_reader(&mut file).with_context(|| format!("read {}", path.display()))?;
    if !sha256.eq_ignore_ascii_case(&info.sha256) {
        return problem(
            Sha256Mismatch,
            format!("journal says sha256 {}, file has {sha256}", info.sha256),
        );
    }

    let probe = match fmp4::probe_detailed_file(&file) {
        Ok(p) => p,
        Err(e) if fmp4::is_format_error(&e) => return problem(MalformedVideo, format!("{e:#}")),
        Err(e) => return Err(e),
    };
    if probe.video_timescale != VIDEO_TIMESCALE {
        return problem(
            MalformedVideo,
            format!("video timescale {} is not supported", probe.video_timescale),
        );
    }
    if probe.report.complete_len != len {
        return problem(
            MalformedVideo,
            format!(
                "only the first {} of {len} bytes are complete fragments",
                probe.report.complete_len
            ),
        );
    }
    if probe.report.init_len > MAX_INIT_BYTES {
        return problem(MalformedVideo, "init section too large");
    }
    let mut fragments = Vec::with_capacity(probe.fragments.len());
    let mut times = Vec::with_capacity(probe.report.video_samples as usize);
    let mut end = 0u64;
    let mut copied_until = probe.report.init_len;
    for f in &probe.fragments {
        // The copy reads the file front to back, so the fragments must be
        // in file order, after the init section and inside the file.
        match f.offset.checked_add(f.len) {
            Some(frag_end) if f.offset >= copied_until && frag_end <= len => {
                copied_until = frag_end;
            }
            _ => return problem(MalformedVideo, "fragments are not in file order"),
        }
        if !f.relocatable {
            return problem(
                MalformedVideo,
                "a fragment addresses its data by absolute file offset",
            );
        }
        if f.video_reordered {
            return problem(MalformedVideo, "frames are reordered (B-frames)");
        }
        fragments.push((f.offset, f.len, f.sequence_offset));
        if f.video_durations.is_empty() {
            continue;
        }
        // The probe guarantees a fragment never starts before the previous
        // one ended, and that base + durations stays below i64::MAX.
        let mut t = f.video_base_ticks;
        for &d in &f.video_durations {
            if d == 0 || times.last().is_some_and(|&prev| t <= prev) {
                return problem(MalformedVideo, "frame times do not increase");
            }
            times.push(t);
            let Some(next) = t.checked_add(u64::from(d)) else {
                return problem(MalformedVideo, "frame time overflows");
            };
            t = next;
        }
        end = t;
    }
    let Some(&start) = times.first() else {
        return problem(MalformedVideo, "no video frames");
    };
    if start < exported_until {
        return problem(
            TimeOverlap,
            format!("starts at tick {start}, before the previous segment's end {exported_until}"),
        );
    }

    let mut init = vec![0u8; probe.report.init_len as usize];
    file.seek(SeekFrom::Start(0))
        .and_then(|_| file.read_exact(&mut init))
        .with_context(|| format!("read {}", path.display()))?;

    // An event belongs to the segment that covers its time. One stamped
    // more than a segment's length past the segment's own end is not the
    // recorder's, and would have to wait in memory for video that may
    // never come. The last segment gets more room, because whatever was
    // queued when the recorder stopped is flushed into it and nothing
    // waits behind it, but not unlimited room.
    let mut slack = end.saturating_sub(start);
    if is_last {
        let trailing = fmp4::hns_to_ticks(MAX_TRAILING_EVENT_HNS, VIDEO_TIMESCALE);
        slack = slack.max(u64::try_from(trailing).unwrap_or(0));
    }
    let latest_tick = i64::try_from(end.saturating_add(slack)).unwrap_or(i64::MAX);
    let (events, dropped) = match load_events(&row.events_path, latest_tick, opts)? {
        Ok(e) => e,
        Err(p) => return Ok(Err(p)),
    };
    Ok(Ok(Prepared {
        file,
        init,
        width: probe.report.width,
        height: probe.report.height,
        has_audio: probe.report.has_audio,
        fragments,
        times,
        end,
        source_bytes: len,
        sha256: info.sha256.to_ascii_lowercase(),
        events,
        dropped,
    }))
}

/// A fragment to copy: where it is in the source, and the four bytes to
/// write over absolute source offset `patch.0` (the `mfhd` sequence number).
struct Piece {
    offset: u64,
    len: u64,
    patch: Option<(u64, [u8; 4])>,
}

/// Why a copy stopped: the source no longer holds the bytes that were
/// verified.
const CHANGED: &str = "segment changed during export";

/// Read the first `len` bytes of `src` once, front to back, writing the
/// `pieces` (ascending, disjoint) to `dst`. Everything read is hashed,
/// copied or not, and the hex SHA-256 is returned, so the caller can tell
/// whether the bytes it copied are the ones that were verified. The start
/// of the file must equal `init`, which was read earlier.
fn copy_fragments(
    src: &mut File,
    dst: &mut HashingWriter,
    len: u64,
    init: &[u8],
    pieces: &[Piece],
    buf: &mut [u8],
) -> anyhow::Result<String> {
    src.seek(SeekFrom::Start(0))?;
    let mut hasher = Sha256::new();
    let mut pos = 0u64;
    let mut next = 0usize;
    while pos < len {
        let n = (len - pos).min(buf.len() as u64) as usize;
        let chunk = &mut buf[..n];
        match src.read_exact(chunk) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => {
                anyhow::bail!("{CHANGED}: the file is shorter than the {len} bytes verified")
            }
            Err(e) => return Err(e.into()),
        }
        hasher.update(&*chunk);
        let chunk_end = pos + n as u64;
        if pos < init.len() as u64 {
            let have = &init[pos as usize..];
            let m = have.len().min(n);
            anyhow::ensure!(
                chunk[..m] == have[..m],
                "{CHANGED}: the init section differs"
            );
        }
        while let Some(p) = pieces.get(next) {
            let piece_end = p.offset.saturating_add(p.len);
            let (lo, hi) = (p.offset.max(pos), piece_end.min(chunk_end));
            if lo < hi {
                let part = &mut chunk[(lo - pos) as usize..(hi - pos) as usize];
                if let Some((at, bytes)) = p.patch {
                    for (i, b) in bytes.iter().enumerate() {
                        let Some(q) = at.checked_add(i as u64) else {
                            break;
                        };
                        if q >= lo && q < hi {
                            part[(q - lo) as usize] = *b;
                        }
                    }
                }
                dst.put(part)?;
            }
            if piece_end > chunk_end {
                break;
            }
            next += 1;
        }
        pos = chunk_end;
    }
    Ok(hex::encode(hasher.finalize()))
}

// ---------------------------------------------------------------------------
// Events
// ---------------------------------------------------------------------------

/// One input event, reduced to what the merge needs.
struct Event {
    t_hns: i64,
    /// `t_hns` on the video timescale, rounded exactly as the muxer rounds
    /// frame times, so an event stamped with a frame's time maps to it.
    tick: i64,
    kind: String,
    /// `"type":"...",` followed by the remaining fields in key order,
    /// without the surrounding braces.
    body: String,
}

impl Event {
    /// True for a `video_gap` event whose stretch without video overlaps
    /// `hole` (start and end of a hole between two segments, in HNS): the
    /// recorder's own statement that frames were dropped there.
    fn declares_video_gap(&self, hole: (i64, i64)) -> bool {
        if self.kind != "video_gap" {
            return false;
        }
        let Ok(fields) = serde_json::from_str::<serde_json::Value>(&format!("{{{}}}", self.body))
        else {
            return false;
        };
        let field = |name: &str| fields.get(name).and_then(serde_json::Value::as_i64);
        let (Some(start), Some(duration)) = (field("start_hns"), field("duration_hns")) else {
            return false;
        };
        start < hole.1 && start.saturating_add(duration) > hole.0
    }
}

/// Canonical JSON: object keys in byte order at every depth, so the output
/// does not depend on how serde_json happens to be configured.
fn write_canonical(out: &mut String, v: &serde_json::Value) {
    match v {
        serde_json::Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort_unstable();
            out.push('{');
            for (i, k) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::Value::from(k.as_str()).to_string());
                out.push(':');
                write_canonical(out, &map[k]);
            }
            out.push('}');
        }
        serde_json::Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_canonical(out, item);
            }
            out.push(']');
        }
        scalar => out.push_str(&scalar.to_string()),
    }
}

/// What the allowlist removed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Dropped {
    events: u64,
    fields: u64,
}

/// Replace the value of every key whose name contains "title", in any
/// letter case and at any depth, by an empty string. (serde_json limits
/// how deep a parsed value nests, so the recursion is bounded.)
fn blank_titles(v: &mut serde_json::Value) {
    match v {
        serde_json::Value::Object(map) => {
            for (k, child) in map.iter_mut() {
                if k.to_lowercase().contains("title") {
                    *child = serde_json::Value::String(String::new());
                } else {
                    blank_titles(child);
                }
            }
        }
        serde_json::Value::Array(items) => items.iter_mut().for_each(blank_titles),
        _ => {}
    }
}

const MODIFIER_FIELDS: [&str; 4] = ["alt", "ctrl", "shift", "win"];
/// Longest identifier (a monitor id, a device name) the allowlist keeps.
const MAX_IDENTIFIER_BYTES: usize = 260;
/// Longest short word (a capture method, an endpoint tag) it keeps.
const MAX_WORD_BYTES: usize = 32;

fn is_integer(v: &serde_json::Value) -> bool {
    v.is_i64() || v.is_u64()
}

/// A string the recorder takes from the system to name a device, not
/// from anything the person wrote: printable ASCII without a space. A
/// window title or a sentence does not have that shape. (An empty one is
/// what the recorder writes when the system gave no name.)
fn is_identifier(v: &serde_json::Value, max: usize) -> bool {
    v.as_str()
        .is_some_and(|s| s.len() <= max && s.bytes().all(|b| b.is_ascii_graphic()))
}

/// An audio mix format as the recorder writes it: `48000 Hz 2 ch F32`.
fn is_audio_format(v: &serde_json::Value) -> bool {
    let Some(s) = v.as_str() else {
        return false;
    };
    let parts: Vec<&str> = s.split(' ').collect();
    let digits = |p: &str, max: usize| {
        !p.is_empty() && p.len() <= max && p.bytes().all(|b| b.is_ascii_digit())
    };
    matches!(parts.as_slice(), [rate, "Hz", channels, "ch", sample]
        if digits(rate, 7)
            && digits(channels, 3)
            && !sample.is_empty()
            && sample.len() <= 16
            && sample.bytes().all(|b| b.is_ascii_alphanumeric()))
}

/// Keep of a `{left, top, width, height}` object what belongs in one.
/// False if `v` is not an object at all.
fn keep_rect(v: &mut serde_json::Value, dropped: &mut Dropped) -> bool {
    let serde_json::Value::Object(rect) = v else {
        return false;
    };
    let before = rect.len();
    rect.retain(|k, v| match k.as_str() {
        "left" | "top" => is_integer(v),
        "width" | "height" => v.is_u64(),
        _ => false,
    });
    dropped.fields += (before - rect.len()) as u64;
    true
}

/// Keep of a monitor list what belongs in one: objects with an id, a
/// name, a rectangle and the primary flag.
fn keep_topology(v: &mut serde_json::Value, dropped: &mut Dropped) -> bool {
    let serde_json::Value::Array(monitors) = v else {
        return false;
    };
    let before = monitors.len();
    monitors.retain(serde_json::Value::is_object);
    dropped.fields += (before - monitors.len()) as u64;
    for monitor in monitors.iter_mut().filter_map(|m| m.as_object_mut()) {
        let before = monitor.len();
        let mut inner = Dropped::default();
        monitor.retain(|k, v| match k.as_str() {
            "id" | "name" => is_identifier(v, MAX_IDENTIFIER_BYTES),
            "rect" => keep_rect(v, &mut inner),
            "primary" => v.is_boolean(),
            _ => false,
        });
        dropped.fields += inner.fields + (before - monitor.len()) as u64;
    }
    true
}

/// The allowlist used when anything is redacted: is `field` a field the
/// recorder writes for events of type `kind`, with a value of the kind
/// the recorder writes? Numbers, booleans and closed sets of words cannot
/// smuggle text; `app` and `title` are the only free strings, and device
/// identifiers must look like identifiers. Inside a value that is an
/// object or a list (`modifiers`, a rectangle, `topology`) the same
/// applies one level down: what does not belong is removed from it and
/// counted in `dropped`.
fn field_allowed(
    kind: &str,
    field: &str,
    v: &mut serde_json::Value,
    dropped: &mut Dropped,
) -> bool {
    match (kind, field) {
        ("mouse_move" | "mouse_button" | "mouse_wheel" | "pointer_monitor", "x" | "y") => {
            is_integer(v)
        }
        ("mouse_wheel", "delta") | ("key", "vk" | "scan") | ("focus_change", "pid") => {
            is_integer(v)
        }
        ("mouse_button" | "key", "down") => v.is_boolean(),
        ("mouse_button" | "mouse_wheel" | "key", "injected") => v.is_boolean(),
        ("mouse_wheel", "horizontal") | ("input_logging", "enabled") => v.is_boolean(),
        ("mouse_button", "button") => {
            matches!(v.as_str(), Some("left" | "right" | "middle" | "x1" | "x2"))
        }
        ("key", "modifiers") => {
            let serde_json::Value::Object(mods) = v else {
                return false;
            };
            let before = mods.len();
            mods.retain(|k, v| MODIFIER_FIELDS.contains(&k.as_str()) && v.is_boolean());
            dropped.fields += (before - mods.len()) as u64;
            true
        }
        ("focus_change", "app" | "title") => v.is_string(),
        ("focus_change", "rect") => keep_rect(v, dropped),
        ("focus_change" | "display_geometry", "monitor_id") => {
            is_identifier(v, MAX_IDENTIFIER_BYTES)
        }
        ("pointer_monitor", "on_captured") => v.is_boolean(),
        ("input_blind", "foreground_elevated") => v.is_boolean(),
        ("audio_endpoint", "state") => {
            matches!(
                v.as_str(),
                Some("opened" | "lost" | "restored" | "unavailable")
            )
        }
        ("audio_endpoint", "device") => is_identifier(v, MAX_WORD_BYTES),
        ("audio_endpoint", "format") => is_audio_format(v),
        ("video_gap" | "input_redacted", "start_hns" | "duration_hns") => is_integer(v),
        ("input_redacted", "keys" | "pointer") => v.is_u64(),
        ("redaction_started" | "redaction_ended", "reason") => matches!(
            v.as_str(),
            Some(
                "password_field"
                    | "blocked_app"
                    | "not_allowed_app"
                    | "secure_desktop"
                    | "unknown_app"
                    | "unknown_focus"
                    | "other"
            )
        ),
        ("redaction_started" | "redaction_ended", "scope") => {
            matches!(v.as_str(), Some("keys" | "all" | "other"))
        }
        ("redaction_started", "continued") => v.is_boolean(),
        ("video_gap", "dropped_frames") => v.is_u64(),
        ("video_gap", "cause") => {
            matches!(
                v.as_str(),
                Some("writer_backpressure" | "capture_stalled" | "encoder_dropped")
            )
        }
        ("display_geometry", "monitor_rect" | "content_rect") => keep_rect(v, dropped),
        (
            "display_geometry",
            "output_width" | "output_height" | "native_width" | "native_height"
            | "rotation_degrees",
        ) => v.is_u64(),
        ("display_geometry", "monitor_name") => is_identifier(v, MAX_IDENTIFIER_BYTES),
        ("display_geometry", "dpi_scale" | "refresh_hz") => v.is_number(),
        ("display_geometry", "hdr_active" | "cursor_in_video") => v.is_boolean(),
        ("display_geometry", "capture_method") => is_identifier(v, MAX_WORD_BYTES),
        ("display_geometry", "keyboard_layout") => v
            .as_str()
            .is_some_and(|s| s.len() == 8 && s.bytes().all(|b| b.is_ascii_hexdigit())),
        ("display_geometry", "utc_offset_minutes") => is_integer(v),
        ("display_geometry", "topology") => keep_topology(v, dropped),
        _ => false,
    }
}

/// Event types the allowlist keeps: the variants of `InputEventKind`
/// that the recorder writes.
const KNOWN_EVENT_TYPES: [&str; 17] = [
    "mouse_move",
    "mouse_button",
    "mouse_wheel",
    "key",
    "focus_change",
    "input_logging",
    "display_geometry",
    "pointer_monitor",
    "session_locked",
    "session_unlocked",
    "input_blind",
    "input_restored",
    "audio_endpoint",
    "video_gap",
    "redaction_started",
    "redaction_ended",
    "input_redacted",
];

/// Parse one sidecar line. `Ok(None)` means the event is redacted away.
fn parse_event(
    line: &[u8],
    opts: &ExportOptions,
    dropped: &mut Dropped,
) -> Result<Option<Event>, String> {
    let value: serde_json::Value = serde_json::from_slice(line).map_err(|e| e.to_string())?;
    let serde_json::Value::Object(mut map) = value else {
        return Err("not a JSON object".into());
    };
    let t_hns = map
        .get("t_hns")
        .and_then(serde_json::Value::as_i64)
        .ok_or("no integer t_hns")?;
    if !(MIN_EVENT_HNS..=MAX_EVENT_HNS).contains(&t_hns) {
        return Err(format!(
            "t_hns {t_hns} is outside the range of the session clock"
        ));
    }
    let kind = match map.get("type").and_then(serde_json::Value::as_str) {
        Some(k) if !k.is_empty() && k.len() <= MAX_EVENT_TYPE_BYTES => k.to_string(),
        _ => return Err("no usable type".into()),
    };
    if opts.no_keys && kind == "key" {
        return Ok(None);
    }
    map.retain(|k, _| !RESERVED_EVENT_FIELDS.contains(&k.as_str()));
    if opts.no_keys || opts.no_titles {
        // Redaction must not depend on the sidecar being well behaved, so
        // it keeps what is known instead of removing what is known.
        if !KNOWN_EVENT_TYPES.contains(&kind.as_str()) {
            dropped.events += 1;
            return Ok(None);
        }
        let before = map.len();
        map.retain(|k, v| field_allowed(&kind, k, v, dropped));
        dropped.fields += (before - map.len()) as u64;
    }
    if opts.no_titles {
        // The allowlist already leaves `title` as the only place a title
        // can be; this pass does not rely on that.
        map.values_mut().for_each(blank_titles);
        if let Some(title) = map.get_mut("title") {
            *title = serde_json::Value::String(String::new());
        }
    }
    let mut body = String::with_capacity(line.len());
    body.push_str("\"type\":");
    body.push_str(&serde_json::Value::from(kind.as_str()).to_string());
    let mut keys: Vec<&String> = map.keys().collect();
    keys.sort_unstable();
    for k in keys {
        body.push(',');
        body.push_str(&serde_json::Value::from(k.as_str()).to_string());
        body.push(':');
        write_canonical(&mut body, &map[k]);
    }
    Ok(Some(Event {
        t_hns,
        tick: fmp4::hns_to_ticks(t_hns, VIDEO_TIMESCALE),
        kind,
        body,
    }))
}

/// Read a sidecar, apply redaction and sort by time (stable, so events
/// with equal times keep their recorded order). An event later than
/// `latest_tick`, or outside [`MIN_EVENT_HNS`] to [`MAX_EVENT_HNS`],
/// makes the sidecar malformed.
fn load_events(
    path: &Path,
    latest_tick: i64,
    opts: &ExportOptions,
) -> anyhow::Result<Result<(Vec<Event>, Dropped), Problem>> {
    use GapReason::*;
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return problem(MissingEvents, format!("{} does not exist", path.display()));
        }
        Err(e) => return Err(e).with_context(|| format!("open {}", path.display())),
    };
    let len = file
        .metadata()
        .with_context(|| format!("stat {}", path.display()))?
        .len();
    if len > MAX_EVENTS_FILE_BYTES {
        return problem(MalformedEvents, format!("{len} bytes is too large"));
    }
    // The size check above is advisory (the file can grow after it); the
    // limit on what is actually read is this `take`.
    let mut reader = BufReader::with_capacity(64 * 1024, file.take(MAX_EVENTS_FILE_BYTES + 1));
    let mut events = Vec::new();
    let mut dropped = Dropped::default();
    let mut line = Vec::new();
    let mut number = 0u64;
    let mut total = 0u64;
    loop {
        line.clear();
        let n = (&mut reader)
            .take(MAX_EVENT_LINE_BYTES + 1)
            .read_until(b'\n', &mut line)
            .with_context(|| format!("read {}", path.display()))?;
        if n == 0 {
            break;
        }
        number += 1;
        total += n as u64;
        if total > MAX_EVENTS_FILE_BYTES {
            return problem(MalformedEvents, "the file is too large");
        }
        if line.len() as u64 > MAX_EVENT_LINE_BYTES {
            return problem(MalformedEvents, format!("line {number} is too long"));
        }
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        match parse_event(&line, opts, &mut dropped) {
            Ok(Some(e)) => {
                if e.tick > latest_tick {
                    return problem(
                        MalformedEvents,
                        format!(
                            "line {number}: t_hns {} is too long after the end of the \
                             segment (more than a segment's length, or for the last \
                             segment more than {} s if that is longer)",
                            e.t_hns,
                            MAX_TRAILING_EVENT_HNS / HNS_PER_SEC
                        ),
                    );
                }
                events.push(e);
            }
            Ok(None) => {}
            Err(why) => return problem(MalformedEvents, format!("line {number}: {why}")),
        }
    }
    events.sort_by_key(|e| e.t_hns);
    Ok(Ok((events, dropped)))
}

/// Merge two runs that are each ascending by time into one, `held` first
/// among equal times. Linear, and free when `new` simply continues `held`.
fn merge_events(held: &mut Vec<Event>, mut new: Vec<Event>) {
    let in_order = match (held.last(), new.first()) {
        (Some(last), Some(first)) => last.t_hns <= first.t_hns,
        _ => true,
    };
    if in_order {
        held.append(&mut new);
        return;
    }
    let old = std::mem::take(held);
    held.reserve(old.len() + new.len());
    let (mut a, mut b) = (old.into_iter().peekable(), new.into_iter().peekable());
    loop {
        let take_a = match (a.peek(), b.peek()) {
            (Some(x), Some(y)) => x.t_hns <= y.t_hns,
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (None, None) => break,
        };
        held.extend(if take_a { a.next() } else { b.next() });
    }
}

/// Remove from `new` (one sidecar, ascending by time) the events that an
/// earlier sidecar already brought and that are still waiting in `held`
/// (ascending by time): the same time, type and fields. Each waiting
/// event accounts for one copy, so a sidecar that really holds an event
/// twice where the earlier one held it once keeps one. Returns how many
/// were removed.
///
/// The recorder writes every event to one sidecar. The same event in two
/// means a queue was flushed twice around a segment boundary, and left in
/// it would become a click or a key press that never happened.
fn drop_duplicates(held: &[Event], new: &mut Vec<Event>) -> u64 {
    let (Some(last), Some(first)) = (held.last(), new.first()) else {
        return 0;
    };
    // Only where the two runs overlap in time can there be twins.
    let overlap = new.partition_point(|e| e.t_hns <= last.t_hns);
    if overlap == 0 {
        return 0;
    }
    let from = held.partition_point(|e| e.t_hns < first.t_hns);
    let mut waiting: HashMap<(i64, &str, &str), u64> = HashMap::new();
    for e in &held[from..] {
        *waiting.entry((e.t_hns, &e.kind, &e.body)).or_insert(0) += 1;
    }
    let keep: Vec<bool> = new[..overlap]
        .iter()
        .map(
            |e| match waiting.get_mut(&(e.t_hns, e.kind.as_str(), e.body.as_str())) {
                Some(copies) if *copies > 0 => {
                    *copies -= 1;
                    false
                }
                _ => true,
            },
        )
        .collect();
    let before = new.len();
    let mut at = 0;
    new.retain(|_| {
        at += 1;
        keep.get(at - 1).copied().unwrap_or(true)
    });
    (before - new.len()) as u64
}

// ---------------------------------------------------------------------------
// The build
// ---------------------------------------------------------------------------

/// The clip being written.
struct OpenClip {
    index: u32,
    writer: HashingWriter,
    init: Vec<u8>,
    width: u32,
    height: u32,
    has_audio: bool,
    first_segment: SegmentIndex,
    last_segment: SegmentIndex,
    starts_after: &'static str,
    fragments: u32,
    first_frame: u64,
    times: Vec<u64>,
    end: u64,
}

/// A run of unusable segments being collected.
struct OpenGap {
    start_hns: Option<i64>,
    end_hns: Option<i64>,
    segments: Vec<GapSegment>,
}

struct Builder<'a> {
    root: &'a Path,
    opts: &'a ExportOptions,
    files: Vec<FileEntry>,
    clips: Vec<Clip>,
    timelines: Vec<Timeline>,
    open: Option<OpenClip>,
    gaps: Vec<Gap>,
    gap: Option<OpenGap>,
    skipped: Vec<SegmentIndex>,
    /// True once something was left out since the last exported segment.
    hole: bool,
    /// End of the video exported so far, in ticks.
    exported_until: u64,
    /// Latest point on the session clock any segment is known to reach.
    known_until_hns: Option<i64>,
    frames: u64,
    totals: Totals,
    events_out: HashingWriter,
    segments_out: HashingWriter,
    /// Running hash over the checksums of the exported segments.
    chain: [u8; 32],
    /// Events not yet written, ascending by time.
    held: Vec<Event>,
    peak_held: usize,
    /// Every event type admitted so far, written or held.
    types: BTreeSet<String>,
    dropped: Dropped,
    last_written_hns: Option<i64>,
    buf: Vec<u8>,
}

fn clip_file(index: u32) -> String {
    format!("{VIDEO_DIR}/clip_{index:04}.mp4")
}

fn frames_file(index: u32) -> String {
    format!("{VIDEO_DIR}/clip_{index:04}.frames.jsonl")
}

impl Builder<'_> {
    fn lose(&mut self, row: &SegmentRow, p: Problem) -> anyhow::Result<()> {
        if !self.opts.include_lost_gaps {
            return Err(ExportError::Segment {
                index: row.index,
                reason: p.reason,
                detail: p.detail,
            }
            .into());
        }
        tracing::warn!(
            index = row.index,
            reason = p.reason.as_str(),
            detail = %p.detail,
            "segment left out of the export"
        );
        self.close_clip()?;
        self.hole = true;
        self.totals.segments_lost += 1;
        let journaled = row.info.as_ref().map(|i| {
            let end = i.start_hns.saturating_add(i.duration_hns);
            (i.start_hns, end)
        });
        let known = self.known_until_hns;
        let gap = self.gap.get_or_insert_with(|| OpenGap {
            start_hns: known.or(journaled.map(|j| j.0)),
            end_hns: None,
            segments: Vec::new(),
        });
        gap.segments.push(GapSegment {
            index: row.index,
            reason: p.reason,
        });
        if let Some((_, end)) = journaled {
            gap.end_hns = Some(gap.end_hns.map_or(end, |e| e.max(end)));
            self.known_until_hns = Some(known.map_or(end, |k| k.max(end)));
        }
        Ok(())
    }

    /// Finish the gap being collected; `next_start_hns` is where exported
    /// video resumes, if it does.
    fn close_gap(&mut self, next_start_hns: Option<i64>) {
        let Some(g) = self.gap.take() else {
            return;
        };
        let (Some(first), Some(last)) = (g.segments.first(), g.segments.last()) else {
            return;
        };
        let end = next_start_hns.or(g.end_hns);
        // Both ends can come from the journal, which vouches for nothing.
        let duration_hns = match (g.start_hns, end) {
            (Some(s), Some(e)) => e.checked_sub(s).filter(|d| *d >= 0),
            _ => None,
        };
        self.gaps.push(Gap {
            first_segment: first.index,
            last_segment: last.index,
            start_hns: g.start_hns,
            duration_hns,
            segments: g.segments,
        });
    }

    fn close_clip(&mut self) -> anyhow::Result<()> {
        let Some(c) = self.open.take() else {
            return Ok(());
        };
        let file = c.writer.finish()?;
        let Some(&start) = c.times.first() else {
            anyhow::bail!("internal error: clip {} has no frames", c.index);
        };
        let count = c.times.len() as u64;
        let step = constant_step(&c.times, c.end);
        let frames_file = match step {
            Some(_) => None,
            None => {
                let rel = frames_file(c.index);
                let mut w = HashingWriter::create(self.root, &rel)?;
                for (i, &t) in c.times.iter().enumerate() {
                    let next = c.times.get(i + 1).copied().unwrap_or(c.end);
                    let hns = ticks_to_hns(t);
                    let line = format!(
                        "{{\"clip\":{},\"clip_frame\":{i},\"frame\":{},\"pts_ticks\":{t},\
                         \"duration_ticks\":{},\"t_hns\":{hns},\"t_s\":{}}}\n",
                        c.index,
                        c.first_frame + i as u64,
                        next.saturating_sub(t),
                        seconds(hns),
                    );
                    w.put(line.as_bytes())?;
                }
                self.files.push(w.finish()?);
                Some(rel)
            }
        };
        let start_hns = ticks_to_hns(start);
        let duration_hns = ticks_to_hns(c.end).saturating_sub(start_hns);
        self.totals.duration_hns = self.totals.duration_hns.saturating_add(duration_hns);
        self.clips.push(Clip {
            index: c.index,
            file: file.path.clone(),
            first_segment: c.first_segment,
            last_segment: c.last_segment,
            starts_after: c.starts_after.to_string(),
            width: c.width,
            height: c.height,
            has_audio: c.has_audio,
            fragments: c.fragments,
            first_frame: c.first_frame,
            frame_count: count,
            start_ticks: start,
            start_hns,
            end_ticks: c.end,
            duration_hns,
            cfr: step.is_some(),
            frame_duration_ticks: step,
            frames_file,
        });
        self.files.push(file);
        self.timelines.push(Timeline {
            start,
            end: c.end,
            first_frame: c.first_frame,
            times: match step {
                Some(step) => FrameTimes::Constant { step, count },
                None => FrameTimes::Table(c.times),
            },
        });
        Ok(())
    }

    /// Whether `p`'s events can be merged with what earlier segments
    /// brought. Decided before any of `p` is written, so a sidecar that
    /// cannot be merged costs its own segment and nothing else.
    fn admit(&self, p: &Prepared) -> Result<(), Problem> {
        let malformed = |detail: String| Problem {
            reason: GapReason::MalformedEvents,
            detail,
        };
        if let (Some(first), Some(written)) = (p.events.first(), self.last_written_hns) {
            if first.t_hns < written {
                return Err(malformed(format!(
                    "an event at t_hns {} is older than events of earlier segments that are already merged (up to t_hns {written})",
                    first.t_hns
                )));
            }
        }
        let new_types: BTreeSet<&str> = p
            .events
            .iter()
            .map(|e| e.kind.as_str())
            .filter(|k| !self.types.contains(*k))
            .collect();
        if self.types.len() + new_types.len() > MAX_EVENT_TYPES {
            return Err(malformed(format!(
                "more than {MAX_EVENT_TYPES} distinct event types"
            )));
        }
        let start = p
            .times
            .first()
            .map_or(i64::MAX, |&t| i64::try_from(t).unwrap_or(i64::MAX));
        let waiting = |events: &[Event]| events.len() - events.partition_point(|e| e.tick < start);
        let held = waiting(&self.held) + waiting(&p.events);
        if held > MAX_HELD_EVENTS {
            return Err(malformed(format!(
                "{held} events would wait for later segments (limit {MAX_HELD_EVENTS})"
            )));
        }
        Ok(())
    }

    fn append(&mut self, row: &SegmentRow, mut p: Prepared) -> anyhow::Result<()> {
        let Some(&start) = p.times.first() else {
            anyhow::bail!("internal error: prepared segment without frames");
        };
        self.close_gap(Some(ticks_to_hns(start)));
        let reason = match &self.open {
            _ if self.hole => Some("gap"),
            None => Some("session_start"),
            // A hole in time between two segments that are both here is
            // never joined over, whatever else differs: frame indices
            // and times inside a clip must not skip.
            Some(c) if c.end != start => {
                let hole = (ticks_to_hns(c.end), ticks_to_hns(start));
                let declared = self
                    .held
                    .iter()
                    .chain(&p.events)
                    .any(|e| e.declares_video_gap(hole));
                Some(if declared {
                    "video_gap"
                } else {
                    "time_discontinuity"
                })
            }
            Some(c) if c.init != p.init => Some("init_change"),
            Some(_) => None,
        };
        if let Some(starts_after) = reason {
            self.close_clip()?;
            let index = u32::try_from(self.clips.len()).context("too many clips")?;
            let mut writer = HashingWriter::create(self.root, &clip_file(index))?;
            writer.put(&p.init)?;
            self.open = Some(OpenClip {
                index,
                writer,
                init: p.init.clone(),
                width: p.width,
                height: p.height,
                has_audio: p.has_audio,
                first_segment: row.index,
                last_segment: row.index,
                starts_after,
                fragments: 0,
                first_frame: self.frames,
                times: Vec::new(),
                end: start,
            });
        }
        self.hole = false;
        let Some(clip) = self.open.as_mut() else {
            anyhow::bail!("internal error: no open clip");
        };
        let mut pieces = Vec::with_capacity(p.fragments.len());
        for &(offset, len, sequence_at) in &p.fragments {
            clip.fragments = clip
                .fragments
                .checked_add(1)
                .context("too many fragments in one clip")?;
            let patch = sequence_at.map(|at| (at, clip.fragments.to_be_bytes()));
            pieces.push(Piece { offset, len, patch });
        }
        let copied = copy_fragments(
            &mut p.file,
            &mut clip.writer,
            p.source_bytes,
            &p.init,
            &pieces,
            &mut self.buf,
        )
        .with_context(|| format!("copy {}", row.path.display()))?;
        // The bytes just copied were read after the check in `prepare`.
        // They went into a clip already, so a difference cannot become a
        // gap any more: it fails the export.
        anyhow::ensure!(
            copied == p.sha256,
            "{CHANGED}: {} had sha256 {} when checked and {copied} when copied",
            row.path.display(),
            p.sha256
        );
        clip.last_segment = row.index;
        clip.end = p.end;
        self.frames += p.times.len() as u64;
        clip.times.append(&mut p.times);
        self.exported_until = p.end;
        let end_hns = ticks_to_hns(p.end);
        self.known_until_hns = Some(self.known_until_hns.map_or(end_hns, |k| k.max(end_hns)));
        self.totals.segments_exported += 1;
        self.totals.source_bytes = self.totals.source_bytes.saturating_add(p.source_bytes);
        let digest = hex::decode(&p.sha256).context("the journal's sha256 is not hex")?;
        let mut hasher = Sha256::new();
        hasher.update(self.chain);
        hasher.update(row.index.to_be_bytes());
        hasher.update(&digest);
        self.chain = hasher.finalize().into();
        let (start_hns, duration_hns) = row
            .info
            .as_ref()
            .map_or((0, 0), |i| (i.start_hns, i.duration_hns));
        let line = format!(
            "{{\"index\":{},\"clip\":{},\"start_hns\":{start_hns},\"duration_hns\":{duration_hns},\
             \"bytes\":{},\"sha256\":\"{}\"}}\n",
            row.index, clip.index, p.source_bytes, p.sha256
        );
        self.segments_out.put(line.as_bytes())?;

        // Merge this segment's events with the ones held back, then write
        // everything before this segment's first frame: nothing a later
        // segment brings can sort before that unless it is more than a
        // whole segment late, which `admit` turns into a gap.
        self.dropped.events += p.dropped.events;
        self.dropped.fields += p.dropped.fields;
        for e in &p.events {
            if !self.types.contains(&e.kind) {
                self.types.insert(e.kind.clone());
            }
        }
        self.totals.duplicate_events_dropped += drop_duplicates(&self.held, &mut p.events);
        merge_events(&mut self.held, std::mem::take(&mut p.events));
        let start = i64::try_from(start).unwrap_or(i64::MAX);
        let ready = self.held.partition_point(|e| e.tick < start);
        self.write_events(ready)?;
        self.peak_held = self.peak_held.max(self.held.len());
        Ok(())
    }

    /// The frame on screen at `tick`: clip index, frame index within the
    /// clip, session-wide index of the clip's first frame, and the frame's
    /// own start time.
    fn locate(&self, tick: i64) -> Option<(usize, u64, u64, u64)> {
        let tick = u64::try_from(tick).ok()?;
        if let Some(c) = &self.open {
            if c.times.first().is_some_and(|&s| tick >= s) {
                if tick >= c.end {
                    return None;
                }
                let k = frame_in_table(&c.times, tick);
                return Some((c.index as usize, k, c.first_frame, c.times[k as usize]));
            }
        }
        let i = self
            .timelines
            .partition_point(|t| t.start <= tick)
            .checked_sub(1)?;
        let t = &self.timelines[i];
        (tick < t.end).then(|| {
            let k = t.frame_at(tick);
            (i, k, t.first_frame, t.pts(k))
        })
    }

    /// Write the first `n` held events.
    fn write_events(&mut self, n: usize) -> anyhow::Result<()> {
        let events: Vec<Event> = self.held.drain(..n).collect();
        let mut line = String::new();
        for e in events {
            use std::fmt::Write as _;
            line.clear();
            let _ = write!(
                line,
                "{{\"i\":{},\"t_hns\":{},\"t_s\":{},",
                self.totals.events,
                e.t_hns,
                seconds(e.t_hns)
            );
            match self.locate(e.tick) {
                Some((clip, clip_frame, first, pts)) => {
                    // The last frame that started strictly before the
                    // event, in the same clip: the frame on screen, or the
                    // one before it when that frame starts on the event's
                    // own tick.
                    let before = if pts < e.tick as u64 {
                        Some(clip_frame)
                    } else {
                        clip_frame.checked_sub(1)
                    };
                    let _ = write!(line, "\"frame\":{},\"frame_before\":", first + clip_frame);
                    match before {
                        Some(k) => {
                            let _ = write!(line, "{}", first + k);
                        }
                        None => line.push_str("null"),
                    }
                    let _ = write!(line, ",\"clip\":{clip},\"clip_frame\":{clip_frame},");
                }
                None => {
                    line.push_str(
                        "\"frame\":null,\"frame_before\":null,\"clip\":null,\"clip_frame\":null,",
                    );
                    self.totals.events_without_frame += 1;
                }
            }
            line.push_str(&e.body);
            line.push_str("}\n");
            self.events_out.put(line.as_bytes())?;
            self.totals.events += 1;
            *self.totals.events_by_type.entry(e.kind).or_insert(0) += 1;
            self.last_written_hns = Some(e.t_hns);
        }
        Ok(())
    }
}

/// Reads back, line by line, a JSON Lines file this export wrote.
struct JsonlReader {
    path: PathBuf,
    reader: BufReader<File>,
    line: Vec<u8>,
}

impl JsonlReader {
    fn open(path: PathBuf) -> anyhow::Result<Self> {
        let file = File::open(&path).with_context(|| format!("open {}", path.display()))?;
        Ok(Self {
            path,
            reader: BufReader::with_capacity(256 * 1024, file),
            line: Vec::new(),
        })
    }

    fn next(&mut self) -> anyhow::Result<Option<serde_json::Value>> {
        self.line.clear();
        let n = self
            .reader
            .read_until(b'\n', &mut self.line)
            .with_context(|| format!("read {}", self.path.display()))?;
        if n == 0 {
            return Ok(None);
        }
        serde_json::from_slice(&self.line)
            .map(Some)
            .with_context(|| format!("internal error: bad line in {}", self.path.display()))
    }

    fn next_event(&mut self) -> anyhow::Result<Option<RawEvent>> {
        let Some(line) = self.next()? else {
            return Ok(None);
        };
        RawEvent::from_json(&line)
            .map(Some)
            .context("internal error: event without index")
    }
}

/// Ticks at which the video stops for a while: the end of every clip the
/// next one does not continue without a hole. With each, whether events
/// may be missing there as well (segments were left out, or the recorder
/// was stopped), which is not so for a hole the recorder declared with a
/// `video_gap` event.
fn video_breaks(clips: &[Clip]) -> (Vec<i64>, Vec<bool>) {
    clips
        .windows(2)
        .filter(|w| w[1].starts_after == "gap" || w[1].start_ticks != w[0].end_ticks)
        .map(|w| {
            let at = i64::try_from(w[0].end_ticks).unwrap_or(i64::MAX);
            (at, w[1].starts_after != "video_gap")
        })
        .unzip()
}

/// What the pass over the events that makes the actions also learns.
struct Derived {
    actions: FileEntry,
    primary_app: Option<String>,
    display: Option<Display>,
    capture_redaction: CaptureRedaction,
}

/// Reduce the finished `events.jsonl` to `actions.jsonl`.
fn derive_actions(
    root: &Path,
    clips: &[Clip],
    timelines: &[Timeline],
    opts: &ExportOptions,
    totals: &mut Totals,
) -> anyhow::Result<Derived> {
    let (breaks, events_lost) = video_breaks(clips);
    let frame_at_or_after = |clip: u32, tick: i64| {
        let t = timelines.get(clip as usize)?;
        let k = t.frame_at_or_after(u64::try_from(tick).unwrap_or(0))?;
        Some(t.first_frame + k)
    };
    let tick_of = |t_hns: i64| fmp4::hns_to_ticks(t_hns, VIDEO_TIMESCALE);
    let mut reducer = Reducer::new(
        ReducerOptions {
            reconstruct_text: opts.reconstruct_text,
            keys_removed: opts.no_keys,
            drag_path_tolerance_px: opts.drag_path_tolerance_px,
        },
        VideoContext {
            frame_at_or_after: &frame_at_or_after,
            breaks: &breaks,
            events_lost: &events_lost,
            tick_of: &tick_of,
        },
    );
    let mut out = HashingWriter::create(root, ACTIONS_FILE)?;
    let mut ready: Vec<Action> = Vec::new();
    let mut write = |ready: &mut Vec<Action>, totals: &mut Totals| -> anyhow::Result<()> {
        for a in ready.drain(..) {
            let mut line = serde_json::to_vec(&a)?;
            line.push(b'\n');
            out.put(&line)?;
            totals.actions += 1;
            *totals
                .actions_by_type
                .entry(a.kind.as_str().to_string())
                .or_insert(0) += 1;
        }
        Ok(())
    };
    let mut focus = FocusTotals::default();
    let mut display: Option<Display> = None;
    let mut redactions = RedactionScan::default();
    let mut events = JsonlReader::open(root.join(EVENTS_FILE))?;
    while let Some(e) = events.next_event()? {
        focus.event(&e);
        redactions.event(&e);
        if let Some(InputEventKind::DisplayGeometry(g)) = &e.kind {
            match &mut display {
                Some(d) => d.geometry_events += 1,
                None => display = Some(Display::new(e.i, g)),
            }
        }
        reducer.push(&e, &mut ready);
        write(&mut ready, totals)?;
    }
    reducer.finish(&mut ready);
    write(&mut ready, totals)?;
    Ok(Derived {
        actions: out.finish()?,
        primary_app: focus.primary(),
        display,
        capture_redaction: redactions.out,
    })
}

/// Fields every action has. What an action has beyond these (and its
/// modifiers and interruption) is its `params` in the steps table.
const STEP_COLUMNS_OF_ACTION: [&str; 10] = [
    "a",
    "type",
    "t_hns",
    "t_end_hns",
    "events",
    "clip",
    "frame_before",
    "frame_after",
    "app",
    "injected",
];

/// The steps row of one line of `actions.jsonl`.
fn step_of(action: &serde_json::Value, episode: u64) -> Option<Step> {
    let map = action.as_object()?;
    let mut params = serde_json::Map::new();
    for (k, v) in map {
        if !STEP_COLUMNS_OF_ACTION.contains(&k.as_str()) {
            params.insert(k.clone(), v.clone());
        }
    }
    let mut text = String::new();
    write_canonical(&mut text, &serde_json::Value::Object(params));
    let long = |k: &str| map.get(k).and_then(serde_json::Value::as_i64);
    Some(Step {
        episode: i64::try_from(episode).ok()?,
        action: long("a")?,
        kind: map.get("type")?.as_str()?.to_string(),
        params: text,
        t_hns: long("t_hns")?,
        t_end_hns: long("t_end_hns")?,
        clip: long("clip").and_then(|c| i32::try_from(c).ok()),
        frame_before: long("frame_before"),
        frame_after: long("frame_after"),
        app: map.get("app").and_then(|a| a.as_str()).map(str::to_string),
        injected: map.get("injected")?.as_str()?.to_string(),
    })
}

/// Cut the session into `episodes.jsonl`, from the finished events and
/// actions, and write the steps table, which needs both.
fn derive_episodes(
    root: &Path,
    clips: &[Clip],
    timelines: &[Timeline],
    gaps: &[Gap],
    opts: &ExportOptions,
    primary: Option<&str>,
    totals: &mut Totals,
) -> anyhow::Result<[FileEntry; 2]> {
    let episode_clips: Vec<EpisodeClip> = clips
        .iter()
        .enumerate()
        .map(|(n, c)| EpisodeClip {
            start_hns: c.start_hns,
            end_hns: c.start_hns.saturating_add(c.duration_hns),
            after_gap: c.starts_after == "gap",
            after_hole: n > 0 && clips[n - 1].end_ticks != c.start_ticks,
            after_video_gap: c.starts_after == "video_gap",
        })
        .collect();
    let trailing_gap = match (gaps.last(), clips.last()) {
        (Some(g), Some(c)) => g.first_segment > c.last_segment,
        _ => false,
    };
    // First and last frame of a span: the frame on screen when it starts,
    // and the last one that starts before it ends.
    let frames = |clip: u32, start_hns: i64, end_hns: i64| {
        let Some(t) = timelines.get(clip as usize) else {
            return (0, 0);
        };
        let tick = |hns: i64| u64::try_from(fmp4::hns_to_ticks(hns, VIDEO_TIMESCALE)).unwrap_or(0);
        let last_tick = t.end.saturating_sub(1).max(t.start);
        let first = tick(start_hns).clamp(t.start, last_tick);
        let last = tick(end_hns).saturating_sub(1).clamp(first, last_tick);
        (
            t.first_frame + t.frame_at(first),
            t.first_frame + t.frame_at(last),
        )
    };
    let mut segmenter = Segmenter::new(
        opts.idle_gap_hns,
        &episode_clips,
        trailing_gap,
        primary,
        &frames,
    );
    let mut out = HashingWriter::create(root, EPISODES_FILE)?;
    let mut steps = StepsWriter::new(HashingWriter::create(root, STEPS_FILE)?)?;
    let mut ready: Vec<Episode> = Vec::new();
    let mut write = |ready: &mut Vec<Episode>| -> anyhow::Result<()> {
        for e in ready.drain(..) {
            let mut line = serde_json::to_vec(&e)?;
            line.push(b'\n');
            out.put(&line)?;
        }
        Ok(())
    };
    let mut events = JsonlReader::open(root.join(EVENTS_FILE))?;
    let mut actions = JsonlReader::open(root.join(ACTIONS_FILE))?;
    let mut action = actions.next()?;
    // An action belongs to the span that is open right after its first
    // event, so it is counted before the next event is looked at.
    let mut count_until = |segmenter: &mut Segmenter, before: u64| -> anyhow::Result<()> {
        while let Some(a) = &action {
            let first = a["events"][0].as_u64();
            let kind = a["type"].as_str().and_then(ActionKind::parse);
            let injected = a["injected"].as_str().and_then(Injected::parse);
            let (Some(first), Some(kind), Some(injected)) = (first, kind, injected) else {
                anyhow::bail!("internal error: bad line in {ACTIONS_FILE}");
            };
            if first >= before {
                break;
            }
            let episode = segmenter.action(ActionFacts {
                kind,
                injected,
                off_screen: a["on_screen"] == false,
            });
            let step = step_of(a, episode)
                .with_context(|| format!("internal error: bad line in {ACTIONS_FILE}"))?;
            steps.push(step)?;
            action = actions.next()?;
        }
        Ok(())
    };
    while let Some(e) = events.next_event()? {
        count_until(&mut segmenter, e.i)?;
        segmenter.event(&e, &mut ready);
        write(&mut ready)?;
    }
    count_until(&mut segmenter, u64::MAX)?;
    let by_kind = segmenter.finish(&mut ready);
    write(&mut ready)?;
    for (kind, n) in by_kind {
        totals.episodes += n;
        totals.episodes_by_kind.insert(kind.to_string(), n);
    }
    let (steps, rows) = steps.finish()?;
    totals.steps = rows;
    Ok([out.finish()?, steps.finish()?])
}

fn build(
    root: &Path,
    meta: &SessionMeta,
    state: &str,
    segments: &[SegmentRow],
    opts: &ExportOptions,
) -> anyhow::Result<(Manifest, ExportStats)> {
    let video_dir = root.join(VIDEO_DIR);
    std::fs::create_dir(&video_dir).with_context(|| format!("create {}", video_dir.display()))?;

    let mut b = Builder {
        root,
        opts,
        files: Vec::new(),
        clips: Vec::new(),
        timelines: Vec::new(),
        open: None,
        gaps: Vec::new(),
        gap: None,
        skipped: Vec::new(),
        hole: false,
        exported_until: 0,
        known_until_hns: None,
        frames: 0,
        totals: Totals::default(),
        events_out: HashingWriter::create(root, EVENTS_FILE)?,
        segments_out: HashingWriter::create(root, SEGMENTS_FILE)?,
        chain: [0u8; 32],
        held: Vec::new(),
        peak_held: 0,
        types: BTreeSet::new(),
        dropped: Dropped::default(),
        last_written_hns: None,
        buf: vec![0u8; COPY_BUFFER_BYTES],
    };
    for (n, row) in segments.iter().enumerate() {
        if row.state == SegmentState::Recording {
            // Still being written: not data yet, and not a loss either.
            b.close_clip()?;
            b.hole = true;
            b.skipped.push(row.index);
            continue;
        }
        let is_last = n + 1 == segments.len();
        match prepare(row, b.exported_until, is_last, opts)? {
            Ok(p) => match b.admit(&p) {
                Ok(()) => b.append(row, p)?,
                Err(problem) => b.lose(row, problem)?,
            },
            Err(p) => b.lose(row, p)?,
        }
    }
    b.close_clip()?;
    b.close_gap(None);
    let rest = b.held.len();
    b.write_events(rest)?;
    if b.clips.is_empty() {
        return Err(ExportError::NothingToExport(meta.session_id).into());
    }

    let Builder {
        mut files,
        clips,
        timelines,
        gaps,
        skipped,
        frames,
        mut totals,
        events_out,
        segments_out,
        chain,
        peak_held,
        dropped,
        ..
    } = b;
    files.push(events_out.finish()?);
    files.push(segments_out.finish()?);
    let Derived {
        actions,
        primary_app,
        display,
        capture_redaction,
    } = derive_actions(root, &clips, &timelines, opts, &mut totals)?;
    files.push(actions);
    files.extend(derive_episodes(
        root,
        &clips,
        &timelines,
        &gaps,
        opts,
        primary_app.as_deref(),
        &mut totals,
    )?);
    files.push(write_small(root, README_FILE, readme().as_bytes())?);
    totals.clips = clips.len() as u32;
    totals.gaps = gaps.len() as u32;
    totals.frames = frames;

    let mut manifest = Manifest {
        schema_version: SCHEMA_VERSION,
        format: "segcap-dataset".into(),
        complete: gaps.is_empty() && skipped.is_empty(),
        session: ManifestSession {
            session_id: meta.session_id,
            started_at: meta.started_at.clone(),
            state: state.to_string(),
            width: meta.width,
            height: meta.height,
            fps: meta.fps,
            video_codec: meta.video_codec,
            audio: meta.audio,
            input_events: meta.input_events,
            encoder_name: meta.encoder_name.clone(),
            hardware_encoder: meta.hardware_encoder,
            os_version: meta.os_version.clone(),
        },
        display,
        clock: ManifestClock {
            unit: "hns".into(),
            hns_per_second: HNS_PER_SEC,
            origin: "session start; video, audio and events share this clock".into(),
            video_timescale: VIDEO_TIMESCALE,
            video_timestamps: "session_absolute".into(),
            hns_to_seconds: "t_s = t_hns / 10000000".into(),
            hns_to_ticks: "tick = round_half_away_from_zero(t_hns * 9 / 1000)".into(),
            time_to_frame: "the frame on screen at a time is the last frame with \
                            pts_ticks <= tick: take the clip with \
                            start_ticks <= tick < end_ticks, if any; in it clip_frame = \
                            min(floor((tick - start_ticks) / frame_duration_ticks), \
                            frame_count - 1) when cfr, else the index of the last line of \
                            frames_file with pts_ticks <= tick; \
                            frame = first_frame + clip_frame"
                .into(),
            frame_before: "the last frame that starts strictly before the event, in the \
                           same clip: with pts_ticks = start_ticks + clip_frame * \
                           frame_duration_ticks (or the frames_file line), it is clip_frame \
                           if pts_ticks < tick, else clip_frame - 1; null if that is below \
                           0 or the event has no frame; frame_before = first_frame + that"
                .into(),
        },
        redaction: Redaction {
            keys_removed: opts.no_keys,
            titles_removed: opts.no_titles,
            allowlist: opts.no_keys || opts.no_titles,
            events_dropped_unknown: dropped.events,
            fields_dropped_unknown: dropped.fields,
        },
        capture_redaction,
        derivation: Derivation {
            reconstruct_text: opts.reconstruct_text,
            action_thresholds: ActionThresholds::current(opts.drag_path_tolerance_px),
            episode_thresholds: EpisodeThresholds::current(opts.idle_gap_hns),
            primary_app,
            steps_schema: STEPS_SCHEMA.to_string(),
        },
        provenance: Provenance {
            segments: totals.segments_exported,
            segment_chain_sha256: hex::encode(chain),
            segment_chain_rule: SEGMENT_CHAIN_RULE.to_string(),
            contributor_id: opts.contributor_id.clone(),
            consent_version: opts.consent_version.clone(),
            content_license: opts.content_license.clone(),
        },
        clips,
        gaps,
        skipped_recording_segments: skipped,
        totals,
        files: Vec::new(),
    };
    // The card is written from the manifest, and is itself a file of the
    // export, so it comes last and says nothing about files.
    files.push(write_small(
        root,
        CARD_FILE,
        dataset_card(&manifest).as_bytes(),
    )?);
    files.sort_by(|a, b| a.path.cmp(&b.path));
    manifest.totals.bytes = files.iter().map(|f| f.bytes).sum();
    manifest.files = files;
    let mut json = serde_json::to_vec_pretty(&manifest)?;
    json.push(b'\n');
    write_small(root, MANIFEST_FILE, &json)?;
    if opts.keyframes {
        extract_keyframes(root, &manifest.clips, opts.max_keyframes)?;
    }
    let stats = ExportStats {
        peak_held_events: peak_held,
    };
    Ok((manifest, stats))
}

// ---------------------------------------------------------------------------
// Keyframes
// ---------------------------------------------------------------------------

const FFMPEG: &str = "ffmpeg";

/// Fail with a message a person can act on if ffmpeg cannot be run.
fn require_ffmpeg() -> anyhow::Result<()> {
    use std::process::{Command, Stdio};
    let status = Command::new(FFMPEG)
        .arg("-version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    match status {
        Ok(s) if s.success() => Ok(()),
        Ok(s) => anyhow::bail!("keyframes need ffmpeg, and `ffmpeg -version` failed ({s})"),
        Err(e) if e.kind() == ErrorKind::NotFound => anyhow::bail!(
            "keyframes need an ffmpeg binary on PATH and none was found; \
             install ffmpeg or export without --keyframes"
        ),
        Err(e) => Err(e).context("keyframes need ffmpeg, and it could not be started"),
    }
}

/// Action types whose pre-action frame is extracted.
const KEYFRAME_TYPES: [&str; 6] = [
    "click",
    "double_click",
    "right_click",
    "middle_click",
    "drag",
    "hotkey",
];

/// Distinct frames decoded by one ffmpeg run. It keeps the command line
/// (which lists them) a few kilobytes long and the selection expression
/// shallow (see `select_expr`).
const KEYFRAMES_PER_RUN: usize = 128;

/// A keyframe to write: action `action` wants frame `clip_frame` of clip
/// `clip`, which is session frame `frame`.
struct Keyframe {
    action: u64,
    frame: u64,
    clip: usize,
    clip_frame: u64,
}

/// Append the `select` filter expression that is true for exactly the
/// frame indices in `wanted`, which must not be empty.
///
/// The terms are summed as a balanced tree of parenthesised pairs, not as
/// one flat chain: ffmpeg limits how deep an expression may nest, and a
/// chain of N terms is N levels deep while the tree is about log2(N).
/// The commas are escaped for the filter graph parser.
fn select_expr(wanted: &[u64], out: &mut String) {
    use std::fmt::Write as _;
    match wanted {
        [] => out.push('0'),
        [k] => {
            let _ = write!(out, "eq(n\\,{k})");
        }
        _ => {
            let (left, right) = wanted.split_at(wanted.len() / 2);
            out.push('(');
            select_expr(left, out);
            out.push_str(")+(");
            select_expr(right, out);
            out.push(')');
        }
    }
}

/// Decode the frames `wanted` (ascending, distinct indices into the video
/// stream of `clip_file`) with one ffmpeg run, into `frames/batch_NNNNN.png`
/// in that order. Returns the paths, relative to `root`.
///
/// Frames are picked by counting decoded frames, never by timestamp:
/// what a time seek lands on depends on the other streams of the file
/// (ffmpeg measures `-ss` from the earliest timestamp of any stream, and
/// audio can start before the first video frame) and on the ffmpeg
/// version. The count does not. The price is that every run decodes the
/// clip from its start up to the last frame it wants.
///
/// ffmpeg runs inside `root` and is only given paths relative to it that
/// this exporter made up, so nothing in the destination path (a `%`, a
/// `:`) can be taken for a pattern or a protocol.
fn decode_frames(root: &Path, clip_file: &str, wanted: &[u64]) -> anyhow::Result<Vec<String>> {
    use std::process::{Command, Stdio};
    let mut select = String::from("select=");
    select_expr(wanted, &mut select);
    // The selected frames are restamped one second apart and written at
    // one frame per second, so that ffmpeg's frame rate conversion has
    // nothing to duplicate or drop, whatever its defaults are.
    select.push_str(",setpts=N/TB");
    let names: Vec<String> = (0..wanted.len())
        .map(|n| format!("{FRAMES_DIR}/batch_{n:05}.png"))
        .collect();
    let run = Command::new(FFMPEG)
        .current_dir(root)
        .args(["-nostdin", "-v", "error", "-y", "-i", clip_file])
        .args(["-map", "0:v:0", "-an", "-vf", &select, "-r", "1"])
        .args(["-frames:v", &wanted.len().to_string()])
        .args(["-f", "image2", "-c:v", "png", "-start_number", "0"])
        .arg(format!("{FRAMES_DIR}/batch_%05d.png"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .output()
        .context("run ffmpeg")?;
    let complete = names.iter().all(|name| {
        std::fs::metadata(root.join(name))
            .map(|m| m.len() > 0)
            .unwrap_or(false)
    });
    anyhow::ensure!(
        run.status.success() && complete,
        "ffmpeg could not extract frames {:?} to {:?} of {clip_file} ({}): {}",
        wanted.first(),
        wanted.last(),
        run.status,
        String::from_utf8_lossy(&run.stderr).trim()
    );
    Ok(names)
}

/// Extract the pre-action frame of the first `max` clicks, drags and
/// hotkeys into `frames/`, with an index. The frames of a clip are
/// decoded [`KEYFRAMES_PER_RUN`] at a time; actions on the same frame
/// share the decode.
fn extract_keyframes(root: &Path, clips: &[Clip], max: u32) -> anyhow::Result<()> {
    let dir = root.join(FRAMES_DIR);
    std::fs::create_dir(&dir).with_context(|| format!("create {}", dir.display()))?;
    let mut actions = JsonlReader::open(root.join(ACTIONS_FILE))?;
    let mut keyframes: Vec<Keyframe> = Vec::new();
    while let Some(a) = actions.next()? {
        if keyframes.len() >= max as usize {
            break;
        }
        let wanted = a["type"]
            .as_str()
            .is_some_and(|t| KEYFRAME_TYPES.contains(&t));
        let (Some(n), Some(frame), Some(clip)) = (
            a["a"].as_u64(),
            a["frame_before"].as_u64(),
            a["clip"].as_u64(),
        ) else {
            continue;
        };
        if !wanted {
            continue;
        }
        let Some((clip, c)) = usize::try_from(clip)
            .ok()
            .and_then(|i| Some((i, clips.get(i)?)))
        else {
            anyhow::bail!("internal error: action {n} names clip {clip}");
        };
        let clip_frame = frame
            .checked_sub(c.first_frame)
            .filter(|k| *k < c.frame_count)
            .with_context(|| format!("internal error: action {n} names frame {frame}"))?;
        keyframes.push(Keyframe {
            action: n,
            frame,
            clip,
            clip_frame,
        });
    }

    // Which actions want which frame, by clip and by frame within it.
    let mut by_frame: BTreeMap<(usize, u64), Vec<u64>> = BTreeMap::new();
    for k in &keyframes {
        by_frame
            .entry((k.clip, k.clip_frame))
            .or_default()
            .push(k.action);
    }
    let action_file = |action: u64| format!("{FRAMES_DIR}/action_{action:08}.png");
    let mut written: BTreeMap<(usize, u64), FileEntry> = BTreeMap::new();
    let distinct: Vec<(usize, u64)> = by_frame.keys().copied().collect();
    for run in distinct.chunk_by(|a, b| a.0 == b.0) {
        let Some(c) = run.first().and_then(|first| clips.get(first.0)) else {
            continue;
        };
        for batch in run.chunks(KEYFRAMES_PER_RUN) {
            let wanted: Vec<u64> = batch.iter().map(|key| key.1).collect();
            let decoded = decode_frames(root, &c.file, &wanted)?;
            for (key, name) in batch.iter().zip(&decoded) {
                let users = by_frame.get(key).map_or(&[][..], Vec::as_slice);
                let Some((&first, others)) = users.split_first() else {
                    continue;
                };
                let rel = action_file(first);
                let path = root.join(&rel);
                std::fs::rename(root.join(name), &path)
                    .with_context(|| format!("write {}", path.display()))?;
                for &other in others {
                    let copy = root.join(action_file(other));
                    std::fs::copy(&path, &copy)
                        .with_context(|| format!("write {}", copy.display()))?;
                }
                let mut file =
                    File::open(&path).with_context(|| format!("open {}", path.display()))?;
                let bytes = file
                    .metadata()
                    .with_context(|| format!("stat {}", path.display()))?
                    .len();
                let sha256 = fsutil::sha256_reader(&mut file)
                    .with_context(|| format!("read {}", path.display()))?;
                written.insert(
                    *key,
                    FileEntry {
                        path: rel,
                        bytes,
                        sha256,
                    },
                );
            }
        }
    }

    let mut index = HashingWriter::create(root, FRAMES_INDEX_FILE)?;
    for k in &keyframes {
        let entry = written
            .get(&(k.clip, k.clip_frame))
            .with_context(|| format!("internal error: no picture for action {}", k.action))?;
        let line = format!(
            "{{\"action\":{},\"file\":\"{}\",\"frame\":{},\"clip\":{},\
             \"clip_frame\":{},\"bytes\":{},\"sha256\":\"{}\"}}\n",
            k.action,
            action_file(k.action),
            k.frame,
            k.clip,
            k.clip_frame,
            entry.bytes,
            entry.sha256
        );
        index.put(line.as_bytes())?;
    }
    index.finish()?;
    Ok(())
}

/// The README written into every export.
const README: &str = include_str!("export_readme.md");

/// The README text with Unix line ends, whatever line ends the source
/// file had when this crate was built (a Windows checkout may convert
/// them), so that an export is the same bytes from every build.
fn readme() -> String {
    README.replace("\r\n", "\n")
}

/// A value from outside (an application name, a caller's label) made
/// safe to sit in a Markdown table cell.
fn cell(value: &str) -> String {
    let clean: String = value
        .chars()
        .map(|c| match c {
            '|' => '/',
            '`' => '\'',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect();
    format!("`{clean}`")
}

fn optional(value: &Option<String>) -> String {
    value.as_deref().map_or("null (not supplied)".into(), cell)
}

fn counts(by: &BTreeMap<String, u64>) -> String {
    if by.is_empty() {
        return "none".into();
    }
    let parts: Vec<String> = by.iter().map(|(k, n)| format!("{} {n}", cell(k))).collect();
    parts.join(", ")
}

fn yes_no(b: bool) -> &'static str {
    if b {
        "yes"
    } else {
        "no"
    }
}

/// `DATASET_CARD.md`: what this particular export contains and what it
/// cannot tell, generated from its manifest alone.
fn dataset_card(m: &Manifest) -> String {
    use std::fmt::Write as _;
    let t = &m.totals;
    let s = &m.session;
    let hours = t.duration_hns as f64 / (3600.0 * HNS_PER_SEC as f64);
    let lost: usize = m.gaps.iter().map(|g| g.segments.len()).sum();
    let mut c = String::new();
    let _ = write!(
        c,
        "# Dataset card\n\n\
         Generated by the exporter from `manifest.json`. It describes this export only.\n\
         `README.md` explains the format.\n\n\
         ## Contents\n\n\
         | | |\n| --- | --- |\n\
         | Format | `{}`, schema version {} |\n\
         | Session | `{}`, started {}, state `{}` |\n\
         | Complete | {} |\n\
         | Video | {hours:.4} hours ({} s); clips: {}; frames: {} |\n\
         | Picture | {} x {}, {} fps nominal, `{}`, audio: {} |\n\
         | Gaps | {} ({lost} segments), plus {} segments not yet sealed |\n\
         | Events | {}: {} |\n\
         | Duplicate events dropped | {} |\n\
         | Actions | {}: {} |\n\
         | Episodes | {}: {} |\n\
         | Steps | {} rows |\n\
         | Primary application | {} |\n\n",
        m.format,
        m.schema_version,
        s.session_id,
        cell(&s.started_at),
        s.state,
        if m.complete {
            "yes"
        } else {
            "no: see `gaps` and `skipped_recording_segments` in the manifest"
        },
        seconds(t.duration_hns),
        t.clips,
        t.frames,
        s.width,
        s.height,
        s.fps,
        serde_json::to_value(s.video_codec)
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_default(),
        yes_no(s.audio),
        t.gaps,
        m.skipped_recording_segments.len(),
        t.events,
        counts(&t.events_by_type),
        t.duplicate_events_dropped,
        t.actions,
        counts(&t.actions_by_type),
        t.episodes,
        counts(&t.episodes_by_kind),
        t.steps,
        m.derivation
            .primary_app
            .as_deref()
            .map_or("not known (focus was never reported)".into(), cell),
    );
    c.push_str(&card_display(m.display.as_ref()));
    let settle = m.derivation.action_thresholds.post_action_settle_hns;
    let _ = write!(
        c,
        "## Alignment\n\n\
         Video, audio and events share one clock, the session clock. An event at `t_hns` is on\n\
         video tick `round_half_away(t_hns * 9 / 1000)` (1/{} s per tick), the rounding the\n\
         recorder applied to frame times. `frame` is the last frame that starts at or before\n\
         that tick. `frame_before`, which actions use as their pre-action frame, is the last\n\
         frame that starts strictly before it, within the same clip. `frame_after` is the first\n\
         frame at least {} s after the action's last event, in that event's clip.\n\n\
         Tolerance: the mapping from time to frame is exact arithmetic, up to the rounding of\n\
         event times to one tick (at most half a tick, about 5.6 microseconds). It does not\n\
         include the recorder's own latency: how long after an input reached the system the\n\
         frame showing its effect was captured is not measured and not recorded. Events\n\
         without a frame (outside every clip): {}.\n\n",
        m.clock.video_timescale,
        seconds(settle),
        t.events_without_frame,
    );
    let r = &m.redaction;
    let _ = write!(
        c,
        "## Redaction\n\n\
         | | |\n| --- | --- |\n\
         | Key events removed (`--no-keys`) | {} |\n\
         | Window titles blanked (`--no-titles`) | {} |\n\
         | Allowlist of event types and fields applied | {} |\n\
         | Unknown events dropped | {} |\n\
         | Unknown fields dropped | {} |\n\
         | Typed text reconstructed (`--reconstruct-text`) | {} |\n\n\
         Redaction by the export applies to the event-derived files only. The video and audio\n\
         are copied unchanged and still show window titles, typed text and anything else that\n\
         was on screen. Application names, process ids and the session start time are kept.\n\n",
        yes_no(r.keys_removed),
        yes_no(r.titles_removed),
        yes_no(r.allowlist),
        r.events_dropped_unknown,
        r.fields_dropped_unknown,
        yes_no(m.derivation.reconstruct_text),
    );
    let cr = &m.capture_redaction;
    let _ = write!(
        c,
        "### Redacted while recording\n\n\
         | | |\n| --- | --- |\n\
         | Redacted spans | {}{} |\n\
         | Time with video black and audio silent (scope `all`) | {} s |\n\
         | Time with only key identities left out (scope `keys`) | {} s |\n\
         | Key presses counted, not recorded | {} |\n\
         | Mouse presses and wheel steps counted, not recorded | {} |\n\n\
         The recorder itself leaves out password fields, blocked applications and the secure\n\
         desktop. These spans are `redacted` episodes, are listed in `capture_redaction` in the\n\
         manifest, and no action is reduced from them. The times count spans whose end is in\n\
         the export.\n\n",
        cr.spans,
        if cr.spans == 0 {
            String::new()
        } else {
            format!(" ({})", counts(&cr.spans_by_reason))
        },
        seconds(cr.all_hns),
        seconds(cr.keys_hns),
        cr.keys_redacted,
        cr.pointer_redacted,
    );
    c.push_str(&card_limitations(m.display.as_ref()));
    let p = &m.provenance;
    let _ = write!(
        c,
        "## Provenance\n\n\
         | | |\n| --- | --- |\n\
         | Source segments | {} (`segments.jsonl`), {} bytes |\n\
         | Segment chain SHA-256 | `{}` |\n\
         | Encoder | {} ({}) |\n\
         | Operating system | {} |\n\
         | `contributor_id` | {} |\n\
         | `consent_version` | {} |\n\
         | `content_license` | {} |\n\n\
         Every source segment was checked against the SHA-256 the recorder journaled when it\n\
         sealed the file. The chain is one hash over those checksums in order:\n\
         {}.\n\
         `manifest.json` lists the size and SHA-256 of every file of the export, this one\n\
         included; the SHA-256 of `manifest.json` identifies the export.\n",
        p.segments,
        t.source_bytes,
        p.segment_chain_sha256,
        cell(&s.encoder_name),
        if s.hardware_encoder {
            "hardware"
        } else {
            "software"
        },
        cell(&s.os_version),
        optional(&p.contributor_id),
        optional(&p.consent_version),
        optional(&p.content_license),
        p.segment_chain_rule,
    );
    c
}

fn rect(r: &PixelRect) -> String {
    format!("{} x {} at ({}, {})", r.width, r.height, r.left, r.top)
}

/// The card's section on the recorded monitor.
fn card_display(display: Option<&Display>) -> String {
    use std::fmt::Write as _;
    let mut c = String::from("## Display\n\n");
    let Some(d) = display else {
        c.push_str(
            "The session has no `display_geometry` event: which monitor was recorded, how it\n\
             maps onto the video, whether the cursor is in the frames and which keyboard layout\n\
             was in use are not known (`display` in the manifest is `null`).\n\n",
        );
        return c;
    };
    let number = |v: Option<f32>| v.map_or("not recorded".to_string(), |v| v.to_string());
    let text = |v: &Option<String>| v.as_deref().map_or("not recorded".to_string(), cell);
    let _ = write!(
        c,
        "From the first `display_geometry` event (`display` in the manifest).\n\n\
         | | |\n| --- | --- |\n\
         | Recorded monitor | {} in virtual-desktop physical pixels, the space of `x` and `y` |\n\
         | Video frame | {} x {} |\n\
         | Monitor image inside the frame | {} |\n\
         | Display scaling | {} |\n\
         | Rotation, refresh rate | {} degrees, {} Hz |\n\
         | Capture method | {} |\n\
         | Cursor drawn into the frames | {} |\n\
         | Keyboard layout at the start | {} |\n\
         | `display_geometry` events | {} |\n\n",
        rect(&d.monitor_rect),
        d.output_width,
        d.output_height,
        d.content_rect.as_ref().map_or(
            "not recorded: coordinates cannot be mapped".to_string(),
            rect
        ),
        number(d.dpi_scale),
        d.rotation_degrees,
        number(d.refresh_hz),
        text(&d.capture_method),
        yes_no(d.cursor_in_video),
        text(&d.keyboard_layout),
        d.geometry_events,
    );
    if d.geometry_events > 1 {
        c.push_str(
            "The geometry changed during the session. The table is the first state; each\n\
             later `display_geometry` event in `events.jsonl` holds from its time on, and the\n\
             mapped coordinates of actions (`x_video`, `y_video`) follow them.\n\n",
        );
    }
    c
}

/// The card's limitations. Three of them only hold for a session whose
/// display geometry was not recorded.
fn card_limitations(display: Option<&Display>) -> String {
    let mut c = String::from("## Known limitations\n\n");
    c.push_str(
        "- **One monitor.** The video is one monitor. Input on other monitors is in the events,\n  \
         with coordinates outside the picture, and has no matching pixels. Actions there have\n  \
         `on_screen: false` where the recording says which monitor the pointer was on.\n",
    );
    match display {
        None => c.push_str(
            "- **The cursor may or may not be in the pixels.** Whether the capture method draws the\n  \
             pointer into the frames depends on how the session was recorded, and this session\n  \
             does not record which. Check a frame before relying on either.\n\
             - **Coordinates are virtual-desktop physical pixels.** Monitor position, size and\n  \
             scaling were not recorded for this session. A mouse coordinate maps exactly onto a\n  \
             pixel of the video only for a single monitor at the origin, captured without scaling.\n\
             - **Key codes depend on the keyboard layout, which is not recorded.** `vk` and `scan` are\n  \
             what the system reported. Key names and reconstructed text assume a US layout.\n",
        ),
        Some(d) => {
            if d.content_rect.is_none() {
                c.push_str(
                    "- **Coordinates cannot be mapped to video pixels.** The recorded geometry names the\n  \
                     monitor but not where its image sits in the frame; `x` and `y` are virtual-desktop\n  \
                     physical pixels and no action has `x_video`, `y_video`.\n",
                );
            }
            c.push_str(
                "- **Key names assume a US layout.** `vk` and `scan` are what the system reported. The\n  \
                 layout above is a snapshot from when the geometry was recorded; the person can\n  \
                 switch layouts at any time, and key names and reconstructed text ignore it.\n",
            );
        }
    }
    c.push_str(CARD_LIMITATIONS_COMMON);
    c
}

const CARD_LIMITATIONS_COMMON: &str = "\
- **Pixel thresholds are not scaled.** Drag and double-click distances are measured in the
  pixels of the raw events, whatever the display scaling.
- **Injected input is flagged, not removed.** Events synthesised by software carry
  `injected: true`, and every action says whether none, some or all of its input was.
  Nothing is filtered on it and the quality score ignores it.
- **Input is not always observable.** While the workstation is locked (`locked` episodes)
  or an elevated window has the focus (`input_blind` episodes) the recorder receives no
  input; the video continues.
- **A blocked application is only hidden while it is in the foreground.** The recorder
  blacks out the whole frame while a blocked application (or, in allow-list mode, any
  unlisted one) has the focus. A window of such an application that is visible beside or
  behind the focused window, or on the recorded monitor while the focus is on another, is
  in the pixels.
- **Idle means no input.** An `idle` episode may be a render or a playback review with the
  screen changing throughout. The export does not look at pixels.
- **Typing and single keys are told apart by timing only**, and actions by fixed thresholds
  (`derivation` in the manifest). The raw events are kept so this can be redone.
- **Lost video is lost.** Gaps are listed, never filled; events of a lost segment are not
  exported either. Where the recorder dropped frames for up to two seconds, the frame
  before the hole is held for that long inside the clip; a `video_gap` event says where.
- **Timestamps are session relative.** The wall-clock start time is for display only.

";

#[cfg(test)]
mod tests {
    #[test]
    fn select_expression_is_a_shallow_tree_over_every_frame() {
        let mut one = String::new();
        select_expr(&[7], &mut one);
        assert_eq!(one, "eq(n\\,7)");
        let mut three = String::new();
        select_expr(&[1, 2, 3], &mut three);
        assert_eq!(three, "(eq(n\\,1))+((eq(n\\,2))+(eq(n\\,3)))");

        let wanted: Vec<u64> = (0..KEYFRAMES_PER_RUN as u64).map(|k| k * 3).collect();
        let mut expr = String::new();
        select_expr(&wanted, &mut expr);
        for k in &wanted {
            assert_eq!(expr.matches(&format!("eq(n\\,{k})")).count(), 1);
        }
        let (mut depth, mut deepest) = (0usize, 0usize);
        for c in expr.chars() {
            match c {
                '(' => {
                    depth += 1;
                    deepest = deepest.max(depth);
                }
                ')' => depth -= 1,
                _ => {}
            }
        }
        assert_eq!(depth, 0);
        // log2(128) pair levels, plus the parenthesis of `eq(...)`.
        assert!(deepest <= 8, "nesting depth {deepest}");
    }

    /// The rules are one-line prose written into every manifest. A line
    /// continuation without its backslash leaves the source indentation
    /// in the text.
    #[test]
    fn manifest_rules_are_single_spaced_prose() {
        for (name, rule) in [
            ("segment chain", SEGMENT_CHAIN_RULE),
            ("display mapping", DISPLAY_MAPPING_RULE),
        ] {
            assert!(!rule.contains("  "), "{name}: {rule:?}");
            assert!(!rule.contains(|c: char| c.is_control()), "{name}: {rule:?}");
            assert_eq!(rule.trim(), rule, "{name}");
        }
        assert!(DISPLAY_MAPPING_RULE.contains("video; otherwise x_video"));
        assert!(DISPLAY_MAPPING_RULE.contains("monitor_rect.left) * content_rect.width"));
        assert!(DISPLAY_MAPPING_RULE.contains("for y with top and height"));
    }

    #[test]
    fn readme_has_unix_line_ends() {
        assert!(!readme().contains('\r'));
        assert!(readme().contains('\n'));
    }

    use super::*;

    #[test]
    fn seconds_are_exact() {
        assert_eq!(seconds(0), "0.0000000");
        assert_eq!(seconds(333_333), "0.0333333");
        assert_eq!(seconds(123_456_789_012), "12345.6789012");
        assert_eq!(seconds(-1), "-0.0000001");
        assert_eq!(seconds(i64::MIN), "-922337203685.4775808");
    }

    #[test]
    fn constant_step_detection() {
        assert_eq!(constant_step(&[], 10), None);
        assert_eq!(constant_step(&[5], 8), Some(3));
        assert_eq!(constant_step(&[0, 3000, 6000], 9000), Some(3000));
        // The last frame's own length does not matter, only frame starts.
        assert_eq!(constant_step(&[0, 3000, 6000], 6001), Some(3000));
        assert_eq!(constant_step(&[0, 3000, 6001], 9000), None);
    }

    #[test]
    fn frame_lookup() {
        let t = Timeline {
            start: 100,
            end: 400,
            first_frame: 7,
            times: FrameTimes::Constant {
                step: 100,
                count: 3,
            },
        };
        assert_eq!(t.frame_at(100), 0);
        assert_eq!(t.frame_at(199), 0);
        assert_eq!(t.frame_at(200), 1);
        assert_eq!(t.frame_at(399), 2);
        let table = [100, 150, 390];
        assert_eq!(frame_in_table(&table, 100), 0);
        assert_eq!(frame_in_table(&table, 149), 0);
        assert_eq!(frame_in_table(&table, 150), 1);
        assert_eq!(frame_in_table(&table, 389), 1);
        assert_eq!(frame_in_table(&table, 399), 2);
    }

    #[test]
    fn events_are_canonical_and_redacted() {
        let line = br#"{"type":"key","t_hns":5,"vk":65,"scan":30,"down":true,"modifiers":{"shift":true,"ctrl":false,"alt":false,"win":false},"frame":99}"#;
        let mut dropped = Dropped::default();
        let e = parse_event(line, &ExportOptions::default(), &mut dropped)
            .unwrap()
            .unwrap();
        assert_eq!((e.t_hns, e.kind.as_str()), (5, "key"));
        assert_eq!(
            e.body,
            r#""type":"key","down":true,"modifiers":{"alt":false,"ctrl":false,"shift":true,"win":false},"scan":30,"vk":65"#
        );
        let no_keys = ExportOptions {
            no_keys: true,
            ..Default::default()
        };
        assert!(parse_event(line, &no_keys, &mut dropped).unwrap().is_none());

        let focus =
            br#"{"t_hns":9,"type":"focus_change","app":"Resolve.exe","title":"secret.drp","pid":4}"#;
        let no_titles = ExportOptions {
            no_titles: true,
            ..Default::default()
        };
        let e = parse_event(focus, &no_titles, &mut dropped)
            .unwrap()
            .unwrap();
        assert_eq!(
            e.body,
            r#""type":"focus_change","app":"Resolve.exe","pid":4,"title":"""#
        );
        for bad in [
            &b"[]"[..],
            b"{\"type\":\"key\"}",
            b"{\"t_hns\":1}",
            b"{\"t_hns\":1.5,\"type\":\"key\"}",
            b"{\"t_hns\":1,\"type\":7}",
            b"{\"t_hns\":1,\"type\":\"\"}",
            b"\xff\xfe",
        ] {
            assert!(parse_event(bad, &ExportOptions::default(), &mut dropped).is_err());
        }
        assert_eq!(dropped, Dropped::default());
    }

    #[test]
    fn redaction_is_an_allowlist() {
        let no_titles = ExportOptions {
            no_titles: true,
            ..Default::default()
        };
        let no_keys = ExportOptions {
            no_keys: true,
            ..Default::default()
        };
        let parse = |line: &str, opts: &ExportOptions| {
            let mut dropped = Dropped::default();
            let e = parse_event(line.as_bytes(), opts, &mut dropped).unwrap();
            (e.map(|e| e.body), dropped)
        };
        // Titles under other names, nested, or in another letter case.
        let crafted = r#"{"t_hns":1,"type":"focus_change","app":"a.exe","pid":4,"title":"T1","Title":"T2","window_title":"T3","extra":{"title":"T4","deep":[{"TITLE":"T5"}]},"note":"T6"}"#;
        for opts in [&no_titles, &no_keys] {
            let (body, dropped) = parse(crafted, opts);
            let body = body.unwrap();
            for secret in ["T2", "T3", "T4", "T5", "T6"] {
                assert!(!body.contains(secret), "{body}");
            }
            assert_eq!(body.contains("T1"), !opts.no_titles);
            assert_eq!(
                dropped,
                Dropped {
                    events: 0,
                    fields: 4
                }
            );
        }
        assert_eq!(
            parse(crafted, &no_titles).0.unwrap(),
            r#""type":"focus_change","app":"a.exe","pid":4,"title":"""#
        );
        // Unknown event types are dropped whole, and counted.
        let unknown = r#"{"t_hns":2,"type":"clipboard","text":"typed secret"}"#;
        for opts in [&no_titles, &no_keys] {
            assert_eq!(
                parse(unknown, opts),
                (
                    None,
                    Dropped {
                        events: 1,
                        fields: 0
                    }
                )
            );
        }
        // A key event hidden under another type name does not survive
        // --no-keys, and text cannot ride in a field that should be a number.
        let disguised = r#"{"t_hns":3,"type":"mouse_move","x":"secret","y":2,"vk":65,"scan":30}"#;
        let (body, dropped) = parse(disguised, &no_keys);
        assert_eq!(body.unwrap(), r#""type":"mouse_move","y":2"#);
        assert_eq!(
            dropped,
            Dropped {
                events: 0,
                fields: 3
            }
        );
        // Modifiers keep only their four flags.
        let key = r#"{"t_hns":4,"type":"key","vk":65,"scan":30,"down":true,"modifiers":{"ctrl":true,"shift":false,"alt":false,"win":false,"title":"T7","text":"T8"}}"#;
        let (body, dropped) = parse(key, &no_titles);
        assert_eq!(
            body.unwrap(),
            r#""type":"key","down":true,"modifiers":{"alt":false,"ctrl":true,"shift":false,"win":false},"scan":30,"vk":65"#
        );
        assert_eq!(
            dropped,
            Dropped {
                events: 0,
                fields: 2
            }
        );
        // Without a redaction flag everything passes through untouched.
        let (body, dropped) = parse(unknown, &ExportOptions::default());
        assert!(body.unwrap().contains("typed secret"));
        assert_eq!(dropped, Dropped::default());
        // The defence in depth pass on its own.
        let mut v: serde_json::Value = serde_json::from_str(
            r#"{"a":{"Window_Title":"x","b":[{"tItLe":{"c":1}}]},"title":7,"keep":"y"}"#,
        )
        .unwrap();
        blank_titles(&mut v);
        assert_eq!(
            v.to_string(),
            r#"{"a":{"Window_Title":"","b":[{"tItLe":""}]},"keep":"y","title":""}"#
        );
    }

    #[test]
    fn the_allowlist_knows_the_context_events_and_their_fields() {
        let redact = ExportOptions {
            no_titles: true,
            no_keys: true,
            ..Default::default()
        };
        let parse = |line: &str, opts: &ExportOptions| {
            let mut dropped = Dropped::default();
            let e = parse_event(line.as_bytes(), opts, &mut dropped).unwrap();
            (e.map(|e| e.body), dropped)
        };
        // What the recorder writes survives redaction field for field.
        let geometry = InputEventKind::DisplayGeometry(Box::new(DisplayGeometry {
            monitor_id:
                r"\\?\DISPLAY#DELA0EC#5&2d8f2a3&0&UID4357#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}"
                    .into(),
            monitor_rect: PixelRect {
                left: -1280,
                top: 0,
                width: 1280,
                height: 1024,
            },
            output_width: 1920,
            output_height: 1080,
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
            rotation_degrees: 0,
            refresh_hz: Some(59.94),
            hdr_active: Some(false),
            capture_method: "wgc".into(),
            cursor_in_video: true,
            keyboard_layout: Some("04090409".into()),
            utc_offset_minutes: Some(-480),
            topology: vec![crate::model::MonitorDesc {
                id: "MON-B".into(),
                name: r"\\.\DISPLAY2".into(),
                rect: PixelRect::default(),
                primary: true,
            }],
        }));
        use crate::model::{AudioEndpointState, InputEvent, Modifiers, MouseButton};
        let honest = [
            geometry,
            InputEventKind::PointerMonitor {
                on_captured: false,
                x: -5,
                y: 7,
            },
            InputEventKind::SessionLocked,
            InputEventKind::SessionUnlocked,
            InputEventKind::InputBlind {
                foreground_elevated: Some(true),
            },
            InputEventKind::InputRestored,
            InputEventKind::AudioEndpoint {
                state: AudioEndpointState::Restored,
                device: Some("ep-0a1b2c3d".into()),
                format: Some("48000 Hz 2 ch F32".into()),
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
            InputEventKind::MouseWheel {
                x: 1,
                y: 2,
                delta: -120,
                horizontal: false,
                injected: true,
            },
            InputEventKind::FocusChange {
                app: "a.exe".into(),
                title: String::new(),
                pid: 4,
                rect: Some(PixelRect {
                    left: -8,
                    top: -8,
                    width: 1936,
                    height: 1056,
                }),
                monitor_id: Some("MON-A".into()),
            },
        ];
        for kind in honest {
            let line = serde_json::to_string(&InputEvent { t_hns: 7, kind }).unwrap();
            let (plain, _) = parse(&line, &ExportOptions::default());
            let (redacted, dropped) = parse(&line, &redact);
            assert_eq!(redacted, plain, "{line}");
            assert_eq!(dropped, Dropped::default(), "{line}");
        }
        // `injected` is a signal about the input, not key content: it is
        // on the key events that --no-titles keeps.
        let key = InputEventKind::Key {
            vk: 65,
            scan: 30,
            down: true,
            modifiers: Modifiers::default(),
            injected: true,
        };
        let line = serde_json::to_string(&InputEvent {
            t_hns: 7,
            kind: key,
        })
        .unwrap();
        let no_titles = ExportOptions {
            no_titles: true,
            ..Default::default()
        };
        let (body, dropped) = parse(&line, &no_titles);
        assert!(body.unwrap().contains("\"injected\":true"));
        assert_eq!(dropped, Dropped::default());

        // Text does not ride in the new fields: wrong kinds of value,
        // strings that are not identifiers, and fields nobody writes go.
        let crafted = r#"{"t_hns":1,"type":"display_geometry","monitor_id":"Secret Project.drp","monitor_rect":{"left":0,"top":0,"width":10,"height":10,"note":"T1"},"output_width":"T2","output_height":10,"content_rect":"T3","monitor_name":"two words","dpi_scale":"T4","capture_method":"a long sentence, with spaces","keyboard_layout":"not hex!","utc_offset_minutes":1.5,"topology":[{"id":"ok","name":"T 5","rect":{"left":1,"width":-1},"primary":"T6","caption":"T7"},"T8",{"id":7}],"comment":"T9","cursor_in_video":true}"#;
        let (body, dropped) = parse(crafted, &redact);
        assert_eq!(
            body.unwrap(),
            r#""type":"display_geometry","cursor_in_video":true,"monitor_rect":{"height":10,"left":0,"top":0,"width":10},"output_height":10,"topology":[{"id":"ok","rect":{"left":1}},{}]"#
        );
        // monitor_id, output_width, content_rect, monitor_name, dpi_scale,
        // capture_method, keyboard_layout, utc_offset_minutes, comment;
        // note; "T8"; name, primary, caption and the rect's width; id.
        assert_eq!(
            dropped,
            Dropped {
                events: 0,
                fields: 9 + 1 + 1 + 4 + 1
            }
        );
        for (line, kept, fields) in [
            (
                r#"{"t_hns":1,"type":"audio_endpoint","state":"T1","device":"Anna's AirPods","format":"48000 Hz 2 ch my secret"}"#,
                r#""type":"audio_endpoint""#,
                3,
            ),
            (
                r#"{"t_hns":1,"type":"video_gap","start_hns":"T1","duration_hns":5,"dropped_frames":-1,"cause":"T2"}"#,
                r#""type":"video_gap","duration_hns":5"#,
                3,
            ),
            (
                r#"{"t_hns":1,"type":"video_gap","start_hns":1,"duration_hns":5,"dropped_frames":2,"cause":"capture_stalled"}"#,
                r#""type":"video_gap","cause":"capture_stalled","dropped_frames":2,"duration_hns":5,"start_hns":1"#,
                0,
            ),
            (
                r#"{"t_hns":1,"type":"video_gap","start_hns":1,"duration_hns":5,"dropped_frames":2,"cause":"encoder_dropped"}"#,
                r#""type":"video_gap","cause":"encoder_dropped","dropped_frames":2,"duration_hns":5,"start_hns":1"#,
                0,
            ),
            (
                r#"{"t_hns":1,"type":"session_locked","user":"T1"}"#,
                r#""type":"session_locked""#,
                1,
            ),
            (
                r#"{"t_hns":1,"type":"input_blind","foreground_elevated":"T1","window":"T2"}"#,
                r#""type":"input_blind""#,
                2,
            ),
            (
                r#"{"t_hns":1,"type":"pointer_monitor","on_captured":"T1","x":1,"y":2.5}"#,
                r#""type":"pointer_monitor","x":1"#,
                2,
            ),
            (
                r#"{"t_hns":1,"type":"mouse_button","x":1,"y":2,"button":"left","down":true,"injected":"T1"}"#,
                r#""type":"mouse_button","button":"left","down":true,"x":1,"y":2"#,
                1,
            ),
            (
                r#"{"t_hns":1,"type":"focus_change","app":"a.exe","title":"","pid":1,"rect":[1,2],"monitor_id":"has a space"}"#,
                r#""type":"focus_change","app":"a.exe","pid":1,"title":"""#,
                2,
            ),
        ] {
            let (body, dropped) = parse(line, &redact);
            assert_eq!(body.unwrap(), kept, "{line}");
            assert_eq!(dropped, Dropped { events: 0, fields }, "{line}");
        }
        // `unknown` is what a reader calls a kind it does not know; no
        // recorder writes it, and under redaction it is unknown too.
        let (body, dropped) = parse(r#"{"t_hns":1,"type":"unknown","x":"T1"}"#, &redact);
        assert_eq!((body, dropped.events), (None, 1));
    }

    #[test]
    fn a_video_gap_event_names_the_hole_it_overlaps() {
        let gap = |start: i64, duration: i64| {
            let line = format!(
                "{{\"t_hns\":{},\"type\":\"video_gap\",\"start_hns\":{start},\"duration_hns\":{duration},\"dropped_frames\":1}}",
                start.saturating_add(duration).clamp(MIN_EVENT_HNS, MAX_EVENT_HNS)
            );
            let mut dropped = Dropped::default();
            parse_event(line.as_bytes(), &ExportOptions::default(), &mut dropped)
                .unwrap()
                .unwrap()
        };
        let hole = (100, 200);
        assert!(gap(100, 100).declares_video_gap(hole));
        assert!(gap(150, 10).declares_video_gap(hole));
        assert!(gap(0, 101).declares_video_gap(hole));
        assert!(!gap(0, 100).declares_video_gap(hole));
        assert!(!gap(200, 50).declares_video_gap(hole));
        // Values nobody vouches for do not overflow.
        assert!(gap(-5, i64::MAX).declares_video_gap(hole));
        assert!(!gap(i64::MIN, i64::MAX).declares_video_gap(hole));
        assert!(!gap(i64::MAX, i64::MAX).declares_video_gap(hole));
        assert!(!gap(i64::MIN, i64::MIN).declares_video_gap(hole));
        assert!(!event(150, "\"type\":\"video_gap\",\"start_hns\":\"x\"").declares_video_gap(hole));
        assert!(!event(
            150,
            "\"type\":\"mouse_move\",\"start_hns\":100,\"duration_hns\":100"
        )
        .declares_video_gap(hole));
    }

    #[test]
    fn event_times_outside_the_clock_are_refused() {
        let line = |t: i64| format!("{{\"t_hns\":{t},\"type\":\"mouse_move\",\"x\":1,\"y\":2}}");
        let parse = |t: i64| {
            let mut dropped = Dropped::default();
            parse_event(line(t).as_bytes(), &ExportOptions::default(), &mut dropped)
        };
        for t in [MIN_EVENT_HNS, -1, 0, MAX_EVENT_HNS] {
            assert_eq!(parse(t).unwrap().unwrap().t_hns, t);
        }
        for t in [i64::MIN, MIN_EVENT_HNS - 1, MAX_EVENT_HNS + 1, i64::MAX] {
            let why = parse(t).err().unwrap();
            assert!(why.contains("outside the range"), "{why}");
        }
        // The difference of any two accepted times fits.
        assert!(MAX_EVENT_HNS.checked_sub(MIN_EVENT_HNS).is_some());
    }

    #[test]
    fn frame_arithmetic_saturates() {
        let t = Timeline {
            start: u64::MAX - 10,
            end: u64::MAX,
            first_frame: 0,
            times: FrameTimes::Constant {
                step: u64::MAX,
                count: 2,
            },
        };
        assert_eq!(t.frame_at(0), 0);
        assert_eq!(t.pts(1), u64::MAX);
        assert_eq!(t.frame_at_or_after(0), Some(0));
        // Times that do not increase are not a constant step, and not a panic.
        assert_eq!(constant_step(&[5, 3, 1], 9), None);
        assert_eq!(constant_step(&[5, 3], 9), None);
    }

    #[test]
    fn duplicates_of_waiting_events_are_dropped() {
        let texts = |events: &[Event]| -> Vec<(i64, String)> {
            events.iter().map(|e| (e.t_hns, e.body.clone())).collect()
        };
        let held = vec![event(1, "a"), event(5, "b"), event(5, "b"), event(5, "c")];
        // One "b" too many, a "c", an "a" at another time, and news.
        let mut new = vec![
            event(5, "a"),
            event(5, "b"),
            event(5, "b"),
            event(5, "b"),
            event(5, "c"),
            event(6, "b"),
        ];
        assert_eq!(drop_duplicates(&held, &mut new), 3);
        let left = [(5, "a"), (5, "b"), (6, "b")];
        assert_eq!(texts(&new), left.map(|(t, b)| (t, b.to_string())).to_vec());
        // Nothing waiting, nothing new, or no overlap in time: untouched.
        let mut new = vec![event(5, "b")];
        assert_eq!(drop_duplicates(&[], &mut new), 0);
        assert_eq!(drop_duplicates(&held, &mut Vec::new()), 0);
        let mut new = vec![event(6, "b"), event(7, "c")];
        assert_eq!(drop_duplicates(&held, &mut new), 0);
        assert_eq!(new.len(), 2);
        // The type is part of what makes two events the same.
        let mut other = event(5, "c");
        other.kind = "other".into();
        let mut new = vec![other];
        assert_eq!(drop_duplicates(&held, &mut new), 0);
    }

    #[test]
    fn scratch_is_removed_on_error_and_on_panic_but_not_when_published() {
        let dir = tempfile::tempdir().unwrap();
        let name = std::ffi::OsStr::new("out");
        let hidden = |parent: &Path| -> Vec<PathBuf> {
            std::fs::read_dir(parent)
                .unwrap()
                .map(|e| e.unwrap().path())
                .collect()
        };

        // Dropped without being published: the directory goes, and so do
        // the parents that were made for it, but not one that was there.
        let parent = dir.path().join("a").join("b");
        let scratch = Scratch::create(&parent, name).unwrap();
        let tmp = scratch.tmp.clone();
        assert!(tmp.is_dir() && tmp.parent() == Some(parent.as_path()));
        std::fs::write(tmp.join("partial"), b"x").unwrap();
        drop(scratch);
        assert!(!dir.path().join("a").exists());
        assert!(dir.path().exists());

        // A panic while the export is being built unwinds through it.
        let parent = dir.path().join("c").join("d");
        let caught = std::panic::catch_unwind(|| {
            let scratch = Scratch::create(&parent, name).unwrap();
            std::fs::create_dir(scratch.tmp.join(VIDEO_DIR)).unwrap();
            assert!(
                !scratch.tmp.is_dir(),
                "stands in for a bug somewhere in the export"
            );
        });
        assert!(caught.is_err());
        assert!(!dir.path().join("c").exists());

        // A parent that something else uses by then stays, without ours.
        let parent = dir.path().join("e");
        let scratch = Scratch::create(&parent, name).unwrap();
        std::fs::write(parent.join("theirs"), b"x").unwrap();
        drop(scratch);
        assert_eq!(hidden(&parent), [parent.join("theirs")]);

        // Two exports to the same place never share a directory, and a
        // published one is left alone.
        let parent = dir.path().join("f");
        let mut one = Scratch::create(&parent, name).unwrap();
        let two = Scratch::create(&parent, name).unwrap();
        assert_ne!(one.tmp, two.tmp);
        one.published = true;
        let kept = one.tmp.clone();
        drop(one);
        drop(two);
        assert_eq!(hidden(&parent), [kept]);
    }

    fn event(t_hns: i64, body: &str) -> Event {
        Event {
            t_hns,
            tick: fmp4::hns_to_ticks(t_hns, VIDEO_TIMESCALE),
            kind: "k".into(),
            body: body.into(),
        }
    }

    #[test]
    fn merge_is_stable_and_ordered() {
        let order = |held: &[Event]| -> Vec<(i64, String)> {
            held.iter().map(|e| (e.t_hns, e.body.clone())).collect()
        };
        let mut held = vec![event(1, "a"), event(5, "b"), event(5, "c"), event(9, "d")];
        merge_events(
            &mut held,
            vec![event(0, "e"), event(5, "f"), event(7, "g"), event(12, "h")],
        );
        let want = [
            (0, "e"),
            (1, "a"),
            (5, "b"),
            (5, "c"),
            (5, "f"),
            (7, "g"),
            (9, "d"),
            (12, "h"),
        ];
        assert_eq!(order(&held), want.map(|(t, b)| (t, b.to_string())).to_vec());
        // The common case appends.
        let mut held = vec![event(1, "a")];
        merge_events(&mut held, vec![event(1, "b"), event(2, "c")]);
        assert_eq!(held.len(), 3);
        assert_eq!(held[1].body, "b");
        let mut held = Vec::new();
        merge_events(&mut held, vec![event(3, "x")]);
        merge_events(&mut held, Vec::new());
        assert_eq!(held.len(), 1);
    }

    #[test]
    fn copy_reads_everything_and_writes_only_the_pieces() {
        let dir = tempfile::tempdir().unwrap();
        let src_path = dir.path().join("src");
        let data: Vec<u8> = (0..=99).collect();
        std::fs::write(&src_path, &data).unwrap();
        let init = &data[..10];
        let pieces = || {
            vec![
                // The patch at 26..30 straddles the chunks [21, 28) and [28, 35).
                Piece {
                    offset: 20,
                    len: 30,
                    patch: Some((26, [1, 2, 3, 4])),
                },
                // A patch outside the piece changes nothing.
                Piece {
                    offset: 60,
                    len: 5,
                    patch: Some((90, [9; 4])),
                },
                Piece {
                    offset: 65,
                    len: 35,
                    patch: None,
                },
            ]
        };
        let mut want: Vec<u8> = (20..50).collect();
        want[6..10].copy_from_slice(&[1, 2, 3, 4]);
        want.extend(60..100);
        for (n, buf_len) in [1usize, 7, 64, 1024].into_iter().enumerate() {
            let mut src = File::open(&src_path).unwrap();
            let name = format!("dst{n}");
            let mut w = HashingWriter::create(dir.path(), &name).unwrap();
            let mut buf = vec![0u8; buf_len];
            let sha = copy_fragments(&mut src, &mut w, 100, init, &pieces(), &mut buf).unwrap();
            // The hash is of the source as read, not of what was written.
            assert_eq!(sha, hex::encode(Sha256::digest(&data)));
            let entry = w.finish().unwrap();
            assert_eq!(std::fs::read(dir.path().join(&name)).unwrap(), want);
            assert_eq!(entry.bytes, want.len() as u64);
            assert_eq!(entry.sha256, hex::encode(Sha256::digest(&want)));
        }
        // A source that lost bytes, or whose init section is not the one
        // read earlier, stops the copy.
        let mut buf = [0u8; 16];
        let mut src = File::open(&src_path).unwrap();
        let mut w = HashingWriter::create(dir.path(), "short").unwrap();
        let err = copy_fragments(&mut src, &mut w, 101, init, &pieces(), &mut buf).unwrap_err();
        assert!(err.to_string().contains(CHANGED), "{err}");
        let mut src = File::open(&src_path).unwrap();
        let mut w = HashingWriter::create(dir.path(), "init").unwrap();
        let err =
            copy_fragments(&mut src, &mut w, 100, &[0, 1, 2, 9], &pieces(), &mut buf).unwrap_err();
        assert!(err.to_string().contains(CHANGED), "{err}");
    }
}
