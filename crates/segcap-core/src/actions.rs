//! Action reduction: turns the raw input events of an export into the
//! small vocabulary a model is trained on (click, drag, scroll, hotkey,
//! ...), each paired with the frame to observe before it and after it.
//! The format and the reasons for every rule are in `docs/dataset.md`.
//!
//! The reducer is a streaming state machine. It is fed the events of
//! `events.jsonl` in order and hands back finished actions ordered by the
//! index of their first event. Nothing here looks at pixels, at the wall
//! clock or at anything outside the event stream, so the same events give
//! the same actions.
//!
//! # Memory
//!
//! An action can only be handed back once every action that started
//! before it is finished, so finished actions wait behind the oldest one
//! that is still open. Three limits bound what is held, whatever the
//! events are:
//!
//! - an action stays open for at most [`MAX_ACTION_HOLD_HNS`]; a button or
//!   key held longer is cut there and marked `interrupted: "timeout"`;
//! - at most [`MAX_HELD_ACTIONS`] finished actions, with at most
//!   [`MAX_HELD_PATH_POINTS`] drag path points between them, wait at any
//!   time; when either is exceeded the oldest open action is cut (also
//!   `"timeout"`) until the rest can be handed back;
//! - a drag keeps at most [`MAX_DRAG_PATH_POINTS`] points.
//!
//! # Arithmetic
//!
//! Event times and coordinates come from files nobody vouches for. Every
//! operation on them here saturates or is widened first, so no stream of
//! events can make the reducer panic.

use crate::model::{
    DisplayGeometry, Hns, InputEventKind, MouseButton, PixelRect, HNS_PER_MS, HNS_PER_SEC,
};
use crate::redaction::RedactionScope;
use serde::Serialize;
use std::collections::BTreeMap;

/// A second left press this soon after the first one went down (the rule
/// Windows uses, at its default setting) can make a double click.
pub const DOUBLE_CLICK_INTERVAL_HNS: Hns = 500 * HNS_PER_MS;
/// ... if it is also no further than this from the first, on each axis.
pub const DOUBLE_CLICK_DISTANCE_PX: i32 = 4;
/// A press is a drag once the pointer has been further than this from
/// where the button went down, on either axis, at any point before the
/// release. Hand jitter during a click stays below it.
pub const DRAG_MIN_DISTANCE_PX: i32 = 4;
/// Wheel events on the same axis, in the same direction, no further apart
/// than this are one scroll.
pub const SCROLL_COALESCE_GAP_HNS: Hns = 300 * HNS_PER_MS;
/// Character keys no further apart than this are one typing run.
pub const TYPING_MAX_GAP_HNS: Hns = 1500 * HNS_PER_MS;
/// The post-action frame is the first frame that starts at least this
/// long after the action's last event.
pub const POST_ACTION_SETTLE_HNS: Hns = 500 * HNS_PER_MS;
/// A button, key, scroll or typing run open for longer than this is cut.
pub const MAX_ACTION_HOLD_HNS: Hns = 600 * HNS_PER_SEC;
/// Points kept for one drag; a longer path is cut short and flagged.
pub const MAX_DRAG_PATH_POINTS: usize = 50_000;
/// Non-modifier keys tracked as held at the same time. One more cuts the
/// one held longest (`interrupted: "timeout"`).
pub const MAX_KEYS_DOWN: usize = 16;
/// A key-down for a key that is already down is an auto-repeat only if it
/// comes this soon after the previous down of that key. Keyboards repeat
/// every few tens of milliseconds after an initial delay of at most one
/// second, so a longer silence means the release was lost: the earlier
/// press is closed (`interrupted: "missing_release"`) and a new one starts.
pub const KEY_REPEAT_MAX_GAP_HNS: Hns = 2 * HNS_PER_SEC;
/// Finished actions that may wait behind one that is still open.
pub const MAX_HELD_ACTIONS: usize = 4096;
/// Drag path points those waiting actions may hold between them.
pub const MAX_HELD_PATH_POINTS: usize = 200_000;
/// Application names are cut to this many characters in derived files.
pub const MAX_APP_CHARS: usize = 128;

/// The thresholds an export was made with, as recorded in its manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct ActionThresholds {
    pub double_click_interval_hns: Hns,
    pub double_click_distance_px: i32,
    pub drag_min_distance_px: i32,
    pub drag_path_tolerance_px: u32,
    pub scroll_coalesce_gap_hns: Hns,
    pub typing_max_gap_hns: Hns,
    pub post_action_settle_hns: Hns,
    pub max_action_hold_hns: Hns,
    pub max_drag_path_points: u64,
    pub key_repeat_max_gap_hns: Hns,
    pub max_keys_down: u64,
    pub max_held_actions: u64,
    pub max_held_path_points: u64,
}

impl ActionThresholds {
    pub fn current(drag_path_tolerance_px: u32) -> Self {
        Self {
            double_click_interval_hns: DOUBLE_CLICK_INTERVAL_HNS,
            double_click_distance_px: DOUBLE_CLICK_DISTANCE_PX,
            drag_min_distance_px: DRAG_MIN_DISTANCE_PX,
            drag_path_tolerance_px,
            scroll_coalesce_gap_hns: SCROLL_COALESCE_GAP_HNS,
            typing_max_gap_hns: TYPING_MAX_GAP_HNS,
            post_action_settle_hns: POST_ACTION_SETTLE_HNS,
            max_action_hold_hns: MAX_ACTION_HOLD_HNS,
            max_drag_path_points: MAX_DRAG_PATH_POINTS as u64,
            key_repeat_max_gap_hns: KEY_REPEAT_MAX_GAP_HNS,
            max_keys_down: MAX_KEYS_DOWN as u64,
            max_held_actions: MAX_HELD_ACTIONS as u64,
            max_held_path_points: MAX_HELD_PATH_POINTS as u64,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionKind {
    Click,
    DoubleClick,
    RightClick,
    MiddleClick,
    Drag,
    Scroll,
    Hotkey,
    KeyPress,
    Typing,
    Type,
}

impl ActionKind {
    pub const ALL: [Self; 10] = [
        Self::Click,
        Self::DoubleClick,
        Self::RightClick,
        Self::MiddleClick,
        Self::Drag,
        Self::Scroll,
        Self::Hotkey,
        Self::KeyPress,
        Self::Typing,
        Self::Type,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Click => "click",
            Self::DoubleClick => "double_click",
            Self::RightClick => "right_click",
            Self::MiddleClick => "middle_click",
            Self::Drag => "drag",
            Self::Scroll => "scroll",
            Self::Hotkey => "hotkey",
            Self::KeyPress => "key_press",
            Self::Typing => "typing",
            Self::Type => "type",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.as_str() == s)
    }

    /// True for the kinds that exist only because key events do.
    pub fn from_keys(self) -> bool {
        matches!(
            self,
            Self::Hotkey | Self::KeyPress | Self::Typing | Self::Type
        )
    }
}

/// What an action did, by type. Absent fields are not serialized.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Params {
    /// Pointer position: of the press for clicks and drags, of the first
    /// wheel event for a scroll.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub x: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub y: Option<i32>,
    /// `left`, `right`, `middle`, `x1` or `x2`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub button: Option<&'static str>,
    /// Where a drag was released.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub x_end: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub y_end: Option<i32>,
    /// A drag's pointer path as `[t_hns, x, y]`, press and release included.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<Vec<[i64; 3]>>,
    /// Points recorded for the drag, before any downsampling.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path_points_recorded: Option<u64>,
    /// Present (and true) if the path hit [`MAX_DRAG_PATH_POINTS`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path_truncated: Option<bool>,
    /// Sum of the wheel deltas of a scroll (120 per notch on most mice).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delta: Option<i64>,
    /// `up`, `down`, `left` or `right`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub direction: Option<&'static str>,
    /// Wheel events coalesced into the scroll.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wheel_events: Option<u64>,
    /// A hotkey's combination: modifiers in the order ctrl, shift, alt,
    /// win, then the key.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keys: Option<Vec<String>>,
    /// Virtual-key and scan code of the key of a hotkey or key press.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vk: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scan: Option<u32>,
    /// Name of that key (see `key_name`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// Auto-repeats while the key was held.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repeats: Option<u64>,
    /// Key presses in a typing run, repeats and backspaces included.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub count: Option<u64>,
    /// Only for `type`: the run's text, read off a US keyboard layout.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// For actions with a pointer position: whether `x`, `y` is on the
    /// recorded monitor, and so in the video. Absent when not known (no
    /// `display_geometry` and no `pointer_monitor` event says).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub on_screen: Option<bool>,
    /// `x`, `y` as a pixel of the video frame, when the display geometry
    /// in force says how to map it and the point is on the recorded
    /// monitor.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub x_video: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub y_video: Option<u32>,
    /// The same for `x_end`, `y_end` of a drag.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub x_end_video: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub y_end_video: Option<u32>,
}

/// How much of an action's input was synthesised by software.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Injected {
    /// None of the action's button, wheel or key events is flagged.
    None,
    /// At least one is, and at least one is not.
    Some,
    /// Every one is.
    All,
}

impl Injected {
    pub const ALL: [Self; 3] = [Self::None, Self::Some, Self::All];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Some => "some",
            Self::All => "all",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.as_str() == s)
    }
}

/// One reduced action: a line of `actions.jsonl`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Action {
    /// Position in `actions.jsonl`, from 0.
    pub a: u64,
    #[serde(rename = "type")]
    pub kind: ActionKind,
    /// Time of the first and the last raw event of the action.
    pub t_hns: Hns,
    pub t_end_hns: Hns,
    /// `i` of the first and the last raw event the action was made from.
    /// Events of other actions (and mouse movement) may lie in between.
    pub events: [u64; 2],
    /// Clip of the first event, if it has a frame.
    pub clip: Option<u32>,
    /// `frame_before` of the first event: the last frame that starts
    /// strictly before the action does.
    pub frame_before: Option<u64>,
    /// First frame that starts at least [`POST_ACTION_SETTLE_HNS`] after
    /// the last event, in that event's clip (which is `clip` unless the
    /// action runs across a seamless clip change). `None` if that clip
    /// ends first or the last event has no frame.
    pub frame_after: Option<u64>,
    /// Focused application when the action started, if known.
    pub app: Option<String>,
    /// Modifiers held when the action started (`ctrl`, `shift`, `alt`,
    /// `win`). `null` when they are not known: key events were removed
    /// from the export, or the action started after a hole in the video
    /// or a pause of input logging and before the next key event.
    pub modifiers: Option<Vec<&'static str>>,
    /// Whether the button, wheel and key events the action was made from
    /// carry the recorder's `injected` flag (input synthesised by
    /// software): none of them, some, or all. Pointer movement carries no
    /// flag and is not counted; nor are the modifier keys held during a
    /// hotkey, only the key that makes it.
    pub injected: Injected,
    /// Why the action has no proper end, if it has none: `gap`,
    /// `input_paused`, `input_blind`, `session_locked`, `timeout` (cut by
    /// one of the reducer's limits), `missing_release` or `end`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interrupted: Option<&'static str>,
    #[serde(flatten)]
    pub params: Params,
}

/// One event of `events.jsonl`, as the reducer needs it.
#[derive(Debug, Clone, PartialEq)]
pub struct RawEvent {
    pub i: u64,
    pub t_hns: Hns,
    pub clip: Option<u32>,
    pub frame_before: Option<u64>,
    /// `None` for an event type the reducer does not know.
    pub kind: Option<InputEventKind>,
}

impl RawEvent {
    /// Read one parsed line of `events.jsonl`.
    pub fn from_json(v: &serde_json::Value) -> Option<Self> {
        use serde::Deserialize as _;
        Some(Self {
            i: v.get("i")?.as_u64()?,
            t_hns: v.get("t_hns")?.as_i64()?,
            clip: v
                .get("clip")
                .and_then(serde_json::Value::as_u64)
                .and_then(|c| u32::try_from(c).ok()),
            frame_before: v.get("frame_before").and_then(serde_json::Value::as_u64),
            // A type this build does not know reads as `Unknown`; a
            // known type whose fields do not fit does not read at all.
            // Neither is anything the reducer can use.
            kind: InputEventKind::deserialize(v)
                .ok()
                .filter(|kind| *kind != InputEventKind::Unknown),
        })
    }
}

/// What the reducer needs to know about the video.
pub struct VideoContext<'a> {
    /// Session-wide index of the first frame of clip `.0` that starts at
    /// or after tick `.1`, if the clip has one.
    pub frame_at_or_after: &'a dyn Fn(u32, i64) -> Option<u64>,
    /// Ticks at which the video stops for a while (the end of every clip
    /// that the next clip does not continue seamlessly), ascending.
    pub breaks: &'a [i64],
    /// For every entry of `breaks`: whether events may be missing there
    /// too, because segments are not in the export or the recorder was
    /// not running. False only for a hole the recorder declared with a
    /// `video_gap` event: it kept running and only frames are missing.
    /// A break without an entry counts as lossy.
    pub events_lost: &'a [bool],
    /// `t_hns` to video ticks.
    pub tick_of: &'a dyn Fn(Hns) -> i64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReducerOptions {
    /// Emit `type` actions with reconstructed text instead of `typing`.
    pub reconstruct_text: bool,
    /// Key events were removed: report `modifiers` as unknown.
    pub keys_removed: bool,
    /// Drop drag path points closer than this to the line between the
    /// points kept around them (0 keeps every point).
    pub drag_path_tolerance_px: u32,
}

// ---------------------------------------------------------------------------
// Keys
// ---------------------------------------------------------------------------

const MOD_NAMES: [&str; 4] = ["ctrl", "shift", "alt", "win"];
const CTRL: usize = 0;
const SHIFT: usize = 1;
const ALT: usize = 2;
const WIN: usize = 3;

fn modifier_of(vk: u32) -> Option<usize> {
    match vk {
        0x11 | 0xA2 | 0xA3 => Some(CTRL),
        0x10 | 0xA0 | 0xA1 => Some(SHIFT),
        0x12 | 0xA4 | 0xA5 => Some(ALT),
        0x5B | 0x5C => Some(WIN),
        _ => None,
    }
}

/// US-layout legends of the keys that produce a character: unshifted and
/// shifted.
fn us_legend(vk: u32) -> Option<(char, char)> {
    Some(match vk {
        0x20 => (' ', ' '),
        0x30 => ('0', ')'),
        0x31 => ('1', '!'),
        0x32 => ('2', '@'),
        0x33 => ('3', '#'),
        0x34 => ('4', '$'),
        0x35 => ('5', '%'),
        0x36 => ('6', '^'),
        0x37 => ('7', '&'),
        0x38 => ('8', '*'),
        0x39 => ('9', '('),
        0x41..=0x5A => {
            let c = char::from(b'a' + (vk - 0x41) as u8);
            (c, c.to_ascii_uppercase())
        }
        0x60..=0x69 => {
            let c = char::from(b'0' + (vk - 0x60) as u8);
            (c, c)
        }
        0x6A => ('*', '*'),
        0x6B => ('+', '+'),
        0x6D => ('-', '-'),
        0x6E => ('.', '.'),
        0x6F => ('/', '/'),
        0xBA => (';', ':'),
        0xBB => ('=', '+'),
        0xBC => (',', '<'),
        0xBD => ('-', '_'),
        0xBE => ('.', '>'),
        0xBF => ('/', '?'),
        0xC0 => ('`', '~'),
        0xDB => ('[', '{'),
        0xDC => ('\\', '|'),
        0xDD => (']', '}'),
        0xDE => ('\'', '"'),
        _ => return None,
    })
}

const VK_BACKSPACE: u32 = 0x08;

/// A stable name for a virtual-key code: the key's legend on a US layout
/// for keys that have one, a word for the others, `vk_0xNN` for the rest.
pub fn key_name(vk: u32) -> String {
    let word = match vk {
        0x08 => "backspace",
        0x09 => "tab",
        0x0D => "enter",
        0x13 => "pause",
        0x14 => "caps_lock",
        0x1B => "escape",
        0x20 => "space",
        0x21 => "page_up",
        0x22 => "page_down",
        0x23 => "end",
        0x24 => "home",
        0x25 => "left",
        0x26 => "up",
        0x27 => "right",
        0x28 => "down",
        0x2C => "print_screen",
        0x2D => "insert",
        0x2E => "delete",
        0x5D => "menu",
        0x90 => "num_lock",
        0x91 => "scroll_lock",
        0x60..=0x69 => return format!("numpad{}", vk - 0x60),
        0x6A => "numpad_multiply",
        0x6B => "numpad_add",
        0x6D => "numpad_subtract",
        0x6E => "numpad_decimal",
        0x6F => "numpad_divide",
        0x70..=0x87 => return format!("f{}", vk - 0x6F),
        _ => "",
    };
    if !word.is_empty() {
        return word.to_string();
    }
    if let Some(m) = modifier_of(vk) {
        return MOD_NAMES[m].to_string();
    }
    match us_legend(vk) {
        Some((c, _)) => c.to_string(),
        None => format!("vk_0x{vk:02X}"),
    }
}

// ---------------------------------------------------------------------------
// Open actions
// ---------------------------------------------------------------------------

/// What every action records about how it started and where it is now.
#[derive(Debug, Clone)]
struct Span {
    first_i: u64,
    last_i: u64,
    t0: Hns,
    t_last: Hns,
    clip: Option<u32>,
    last_clip: Option<u32>,
    frame_before: Option<u64>,
    app: Option<String>,
    mods: [bool; 4],
    /// False if `mods` is a guess: nothing has reported the modifiers
    /// since the last hole in the input.
    mods_known: bool,
    /// Button, wheel and key events the action was made from, and how
    /// many of them were flagged as injected.
    inputs: u64,
    injected: u64,
}

impl Span {
    fn touch(&mut self, e: &RawEvent) {
        self.last_i = e.i;
        self.t_last = e.t_hns;
        self.last_clip = e.clip;
    }

    /// Count one button, wheel or key event of the action.
    fn input(&mut self, injected: bool) {
        self.inputs = self.inputs.saturating_add(1);
        self.injected = self.injected.saturating_add(u64::from(injected));
    }

    fn injected(&self) -> Injected {
        match self.injected {
            0 => Injected::None,
            n if n >= self.inputs => Injected::All,
            _ => Injected::Some,
        }
    }
}

/// Where a pointer position is in the video.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Place {
    on_screen: Option<bool>,
    video: Option<(u32, u32)>,
}

/// What the reducer keeps of the latest `display_geometry`: enough to
/// map a point, and nothing whose size the event decides.
#[derive(Debug, Clone, Copy)]
struct Mapping {
    monitor_rect: PixelRect,
    content_rect: PixelRect,
    output_width: u32,
    output_height: u32,
}

impl Mapping {
    fn of(g: &DisplayGeometry) -> Self {
        Self {
            monitor_rect: g.monitor_rect,
            content_rect: g.content_rect,
            output_width: g.output_width,
            output_height: g.output_height,
        }
    }

    fn place(&self, x: i32, y: i32) -> Place {
        if self.content_rect.width == 0 || self.content_rect.height == 0 {
            // A geometry that names the monitor but not where its image
            // sits in the frame: on or off is known, the pixel is not.
            return Place {
                on_screen: Some(self.monitor_rect.contains(x, y)),
                video: None,
            };
        }
        let g = DisplayGeometry {
            monitor_rect: self.monitor_rect,
            content_rect: self.content_rect,
            output_width: self.output_width,
            output_height: self.output_height,
            ..DisplayGeometry::default()
        };
        let video = g.map_point(x, y);
        Place {
            on_screen: Some(video.is_some()),
            video,
        }
    }
}

#[derive(Debug)]
struct Press {
    span: Span,
    button: MouseButton,
    x: i32,
    y: i32,
    x_last: i32,
    y_last: i32,
    /// Where the press is in the video.
    place: Place,
    /// Furthest the pointer got from the press, on either axis.
    reach: i64,
    path: Vec<[i64; 3]>,
    recorded: u64,
    /// The click this press would turn into a double click.
    first_click: Option<Box<Done>>,
}

#[derive(Debug)]
struct Burst {
    span: Span,
    x: i32,
    y: i32,
    place: Place,
    horizontal: bool,
    delta: i64,
    events: u64,
}

#[derive(Debug)]
struct Run {
    span: Span,
    count: u64,
    text: String,
    /// Key of a run of one, which is reported as a key press.
    vk: u32,
    scan: u32,
    /// Keys of the run that are still down.
    down: Vec<u32>,
}

#[derive(Debug)]
struct KeyHold {
    span: Span,
    vk: u32,
    scan: u32,
    hotkey: bool,
    repeats: u64,
}

#[derive(Debug)]
struct ModHold {
    span: Span,
    vk: u32,
    scan: u32,
}

/// A finished action waiting for its turn in the output.
#[derive(Debug)]
struct Done {
    kind: ActionKind,
    span: Span,
    interrupted: Option<&'static str>,
    params: Params,
}

fn button_name(b: MouseButton) -> &'static str {
    match b {
        MouseButton::Left => "left",
        MouseButton::Right => "right",
        MouseButton::Middle => "middle",
        MouseButton::X1 => "x1",
        MouseButton::X2 => "x2",
    }
}

fn button_slot(b: MouseButton) -> usize {
    match b {
        MouseButton::Left => 0,
        MouseButton::Right => 1,
        MouseButton::Middle => 2,
        MouseButton::X1 => 3,
        MouseButton::X2 => 4,
    }
}

fn reach(x0: i32, y0: i32, x: i32, y: i32) -> i64 {
    let dx = (i64::from(x) - i64::from(x0)).abs();
    let dy = (i64::from(y) - i64::from(y0)).abs();
    dx.max(dy)
}

/// Ramer-Douglas-Peucker on the x, y of `path`, in integer arithmetic:
/// keeps the first and last point and every point further than `tol`
/// pixels from the line between the kept points around it.
fn simplify_path(path: &[[i64; 3]], tol: u32) -> Vec<[i64; 3]> {
    if tol == 0 || path.len() < 3 {
        return path.to_vec();
    }
    // Coordinates are i32, so differences fit in 34 bits and every
    // product below fits in i128 except the last squares, which saturate:
    // only for points billions of pixels apart, where it no longer
    // matters which of them is kept.
    let tol2 = i128::from(tol) * i128::from(tol);
    let mut keep = vec![false; path.len()];
    keep[0] = true;
    keep[path.len() - 1] = true;
    let mut stack = vec![(0usize, path.len() - 1)];
    while let Some((a, b)) = stack.pop() {
        if b <= a + 1 {
            continue;
        }
        let (ax, ay) = (i128::from(path[a][1]), i128::from(path[a][2]));
        let (bx, by) = (i128::from(path[b][1]), i128::from(path[b][2]));
        let (dx, dy) = (bx - ax, by - ay);
        let len2 = dx * dx + dy * dy;
        // Compare squared distances scaled by len2, so nothing is divided.
        let mut worst = (0i128, a);
        for (k, p) in path.iter().enumerate().take(b).skip(a + 1) {
            let (px, py) = (i128::from(p[1]) - ax, i128::from(p[2]) - ay);
            let scaled = if len2 == 0 {
                px * px + py * py
            } else {
                let cross = dx * py - dy * px;
                cross.saturating_mul(cross)
            };
            if scaled > worst.0 {
                worst = (scaled, k);
            }
        }
        let limit = if len2 == 0 {
            tol2
        } else {
            tol2.saturating_mul(len2)
        };
        if worst.0 > limit {
            keep[worst.1] = true;
            stack.push((a, worst.1));
            stack.push((worst.1, b));
        }
    }
    path.iter()
        .zip(&keep)
        .filter_map(|(p, &k)| k.then_some(*p))
        .collect()
}

// ---------------------------------------------------------------------------
// The reducer
// ---------------------------------------------------------------------------

pub struct Reducer<'a> {
    opts: ReducerOptions,
    video: VideoContext<'a>,
    next_break: usize,
    app: Option<String>,
    mods: [bool; 4],
    /// False from a hole in the input (lost video, a pause of input
    /// logging) until a key event reports the modifiers again.
    mods_known: bool,
    /// From the latest `display_geometry`; `None` before the first one
    /// and after a hole in which one may have been lost.
    mapping: Option<Mapping>,
    /// From the latest `pointer_monitor`; `None` when not known.
    pointer_on_captured: Option<bool>,
    /// Whether the event being pushed carries the `injected` flag.
    injected_now: bool,
    presses: [Option<Press>; 5],
    pending_click: Option<Done>,
    burst: Option<Burst>,
    run: Option<Run>,
    keys: Vec<KeyHold>,
    mod_holds: [Option<ModHold>; 4],
    /// Finished actions by the index of their first event.
    done: BTreeMap<u64, Done>,
    /// Drag path points held in `done`.
    held_points: usize,
    emitted: u64,
}

impl<'a> Reducer<'a> {
    pub fn new(opts: ReducerOptions, video: VideoContext<'a>) -> Self {
        Self {
            opts,
            video,
            next_break: 0,
            app: None,
            mods: [false; 4],
            // Nothing is known at the start either, but a recording
            // starts with the person's hands off the keyboard far more
            // often than not, and calling every action before the first
            // key event unknown would cost more than it tells.
            mods_known: true,
            mapping: None,
            pointer_on_captured: None,
            injected_now: false,
            presses: Default::default(),
            pending_click: None,
            burst: None,
            run: None,
            keys: Vec::new(),
            mod_holds: Default::default(),
            done: BTreeMap::new(),
            held_points: 0,
            emitted: 0,
        }
    }

    fn span(&self, e: &RawEvent) -> Span {
        Span {
            first_i: e.i,
            last_i: e.i,
            t0: e.t_hns,
            t_last: e.t_hns,
            clip: e.clip,
            last_clip: e.clip,
            frame_before: e.frame_before,
            app: self.app.clone(),
            mods: self.mods,
            mods_known: self.mods_known,
            inputs: 0,
            injected: 0,
        }
    }

    /// A span that starts with the event being pushed, which is one of
    /// the action's inputs.
    fn input_span(&self, e: &RawEvent) -> Span {
        let mut span = self.span(e);
        span.input(self.injected_now);
        span
    }

    /// Where the point `x`, `y` is in the video, as far as is known: from
    /// the display geometry in force, else from the last `pointer_monitor`
    /// (which speaks of where the pointer is now, and every position the
    /// reducer asks about is the pointer's at the event being pushed).
    fn place(&self, x: i32, y: i32) -> Place {
        match &self.mapping {
            Some(m) => m.place(x, y),
            None => Place {
                on_screen: self.pointer_on_captured,
                video: None,
            },
        }
    }

    fn finish_done(&mut self, d: Done) {
        self.held_points += d.params.path.as_ref().map_or(0, Vec::len);
        if let Some(replaced) = self.done.insert(d.span.first_i, d) {
            // Two actions never start on the same event; if a caller
            // feeds duplicate indices, the earlier one gives way.
            let points = replaced.params.path.as_ref().map_or(0, Vec::len);
            self.held_points = self.held_points.saturating_sub(points);
        }
    }

    // -- closing open actions ------------------------------------------------

    fn close_press(&mut self, slot: usize, interrupted: Option<&'static str>) {
        let Some(mut p) = self.presses[slot].take() else {
            return;
        };
        let first = p.first_click.take();
        if p.reach > i64::from(DRAG_MIN_DISTANCE_PX) {
            if let Some(first) = first {
                self.finish_done(*first);
            }
            let path = simplify_path(&p.path, self.opts.drag_path_tolerance_px);
            let truncated = p.recorded > p.path.len() as u64;
            // The release, under the geometry in force now.
            let end = self.mapping.and_then(|m| m.place(p.x_last, p.y_last).video);
            self.finish_done(Done {
                kind: ActionKind::Drag,
                span: p.span,
                interrupted,
                params: Params {
                    x: Some(p.x),
                    y: Some(p.y),
                    button: Some(button_name(p.button)),
                    x_end: Some(p.x_last),
                    y_end: Some(p.y_last),
                    path: Some(path),
                    path_points_recorded: Some(p.recorded),
                    path_truncated: truncated.then_some(true),
                    on_screen: p.place.on_screen,
                    x_video: p.place.video.map(|v| v.0),
                    y_video: p.place.video.map(|v| v.1),
                    x_end_video: end.map(|v| v.0),
                    y_end_video: end.map(|v| v.1),
                    ..Params::default()
                },
            });
            return;
        }
        let click = |kind, span: Span, interrupted| Done {
            kind,
            span,
            interrupted,
            params: Params {
                x: Some(p.x),
                y: Some(p.y),
                button: Some(button_name(p.button)),
                on_screen: p.place.on_screen,
                x_video: p.place.video.map(|v| v.0),
                y_video: p.place.video.map(|v| v.1),
                ..Params::default()
            },
        };
        match (first, interrupted) {
            (Some(first), None) => {
                // Two clicks close together: one double click, spanning both.
                let mut span = first.span;
                span.last_i = p.span.last_i;
                span.t_last = p.span.t_last;
                span.last_clip = p.span.last_clip;
                span.inputs = span.inputs.saturating_add(p.span.inputs);
                span.injected = span.injected.saturating_add(p.span.injected);
                let mut d = click(ActionKind::DoubleClick, span, None);
                // Where the first click was, in every sense.
                d.params.x = first.params.x;
                d.params.y = first.params.y;
                d.params.on_screen = first.params.on_screen;
                d.params.x_video = first.params.x_video;
                d.params.y_video = first.params.y_video;
                self.finish_done(d);
            }
            (first, interrupted) => {
                if let Some(first) = first {
                    self.finish_done(*first);
                }
                let kind = match p.button {
                    MouseButton::Right => ActionKind::RightClick,
                    MouseButton::Middle => ActionKind::MiddleClick,
                    _ => ActionKind::Click,
                };
                let d = click(kind, p.span.clone(), interrupted);
                if p.button == MouseButton::Left && interrupted.is_none() {
                    // It may still become the first half of a double click.
                    self.flush_pending_click();
                    self.pending_click = Some(d);
                } else {
                    self.finish_done(d);
                }
            }
        }
    }

    fn flush_pending_click(&mut self) {
        if let Some(d) = self.pending_click.take() {
            self.finish_done(d);
        }
    }

    fn close_burst(&mut self) {
        let Some(b) = self.burst.take() else {
            return;
        };
        let direction = match (b.horizontal, b.delta > 0) {
            (false, true) => "up",
            (false, false) => "down",
            (true, true) => "right",
            (true, false) => "left",
        };
        self.finish_done(Done {
            kind: ActionKind::Scroll,
            span: b.span,
            interrupted: None,
            params: Params {
                x: Some(b.x),
                y: Some(b.y),
                delta: Some(b.delta),
                direction: Some(direction),
                wheel_events: Some(b.events),
                on_screen: b.place.on_screen,
                x_video: b.place.video.map(|v| v.0),
                y_video: b.place.video.map(|v| v.1),
                ..Params::default()
            },
        });
    }

    fn close_run(&mut self) {
        let Some(r) = self.run.take() else {
            return;
        };
        let params = if r.count == 1 {
            Params {
                vk: Some(r.vk),
                scan: Some(r.scan),
                key: Some(key_name(r.vk)),
                ..Params::default()
            }
        } else if self.opts.reconstruct_text {
            Params {
                count: Some(r.count),
                text: Some(r.text),
                ..Params::default()
            }
        } else {
            Params {
                count: Some(r.count),
                ..Params::default()
            }
        };
        let kind = match (r.count, self.opts.reconstruct_text) {
            (1, _) => ActionKind::KeyPress,
            (_, true) => ActionKind::Type,
            (_, false) => ActionKind::Typing,
        };
        self.finish_done(Done {
            kind,
            span: r.span,
            interrupted: None,
            params,
        });
    }

    fn close_key(&mut self, at: usize, interrupted: Option<&'static str>) {
        let k = self.keys.remove(at);
        let name = key_name(k.vk);
        let mut params = Params {
            vk: Some(k.vk),
            scan: Some(k.scan),
            key: Some(name.clone()),
            repeats: (k.repeats > 0).then_some(k.repeats),
            ..Params::default()
        };
        if k.hotkey {
            let mut keys: Vec<String> = MOD_NAMES
                .iter()
                .zip(k.span.mods)
                .filter(|(_, held)| *held)
                .map(|(n, _)| n.to_string())
                .collect();
            keys.push(name);
            params.keys = Some(keys);
        }
        self.finish_done(Done {
            kind: if k.hotkey {
                ActionKind::Hotkey
            } else {
                ActionKind::KeyPress
            },
            span: k.span,
            interrupted,
            params,
        });
    }

    /// End everything that is open because the input stream has a hole
    /// here (`reason`), or simply ends.
    fn interrupt(&mut self, reason: &'static str) {
        for slot in 0..self.presses.len() {
            self.close_press(slot, Some(reason));
        }
        self.flush_pending_click();
        self.close_burst();
        self.close_run();
        while !self.keys.is_empty() {
            self.close_key(0, Some(reason));
        }
        // A modifier that was down and did nothing is not an action.
        self.mod_holds = Default::default();
        // Keys can go down or up while nothing is recorded: until a key
        // event reports the modifiers again they are not known.
        self.mods = [false; 4];
        self.mods_known = false;
    }

    /// A modifier is doing something: it is not a lone tap any more.
    fn use_modifiers(&mut self) {
        self.mod_holds = Default::default();
    }

    /// Close what time alone has ended by `t`.
    fn expire(&mut self, t: Hns) {
        if self
            .pending_click
            .as_ref()
            .is_some_and(|c| t.saturating_sub(c.span.t0) > DOUBLE_CLICK_INTERVAL_HNS)
        {
            self.flush_pending_click();
        }
        if self
            .burst
            .as_ref()
            .is_some_and(|b| t.saturating_sub(b.span.t_last) > SCROLL_COALESCE_GAP_HNS)
        {
            self.close_burst();
        }
        if self.run.as_ref().is_some_and(|r| {
            t.saturating_sub(r.span.t_last) > TYPING_MAX_GAP_HNS && r.down.is_empty()
        }) {
            self.close_run();
        }
        let old = |s: &Span| t.saturating_sub(s.t0) > MAX_ACTION_HOLD_HNS;
        for slot in 0..self.presses.len() {
            if self.presses[slot].as_ref().is_some_and(|p| old(&p.span)) {
                self.close_press(slot, Some("timeout"));
            }
        }
        while let Some(at) = self.keys.iter().position(|k| old(&k.span)) {
            self.close_key(at, Some("timeout"));
        }
        if self.burst.as_ref().is_some_and(|b| old(&b.span)) {
            self.close_burst();
        }
        if self.run.as_ref().is_some_and(|r| old(&r.span)) {
            self.close_run();
        }
        for hold in &mut self.mod_holds {
            if hold.as_ref().is_some_and(|h| old(&h.span)) {
                *hold = None;
            }
        }
    }

    // -- events ---------------------------------------------------------------

    /// Feed the next event. Actions that are finished and cannot be
    /// preceded by one still open are appended to `out`.
    pub fn push(&mut self, e: &RawEvent, out: &mut Vec<Action>) {
        let tick = (self.video.tick_of)(e.t_hns);
        let mut broke = false;
        let mut lossy = false;
        while self
            .video
            .breaks
            .get(self.next_break)
            .is_some_and(|&b| tick >= b)
        {
            lossy |= self
                .video
                .events_lost
                .get(self.next_break)
                .copied()
                .unwrap_or(true);
            self.next_break += 1;
            broke = true;
        }
        if broke {
            self.interrupt("gap");
            if lossy {
                // Focus may have moved while nothing was recorded, the
                // display may have changed and the pointer may be on
                // another monitor: the events that would say so are not
                // there. Where only frames were dropped, they are.
                self.app = None;
                self.mapping = None;
                self.pointer_on_captured = None;
            }
        }
        self.expire(e.t_hns);
        self.injected_now = matches!(
            &e.kind,
            Some(
                InputEventKind::MouseButton { injected: true, .. }
                    | InputEventKind::MouseWheel { injected: true, .. }
                    | InputEventKind::Key { injected: true, .. }
            )
        );
        match &e.kind {
            Some(InputEventKind::MouseMove { x, y }) => self.pointer_moved(e, *x, *y),
            Some(InputEventKind::MouseButton {
                x,
                y,
                button,
                down,
                injected: _,
            }) => {
                if *down {
                    // A second press without a release: the release was
                    // lost, and where the pointer is now says nothing
                    // about the first press.
                    self.close_press(button_slot(*button), Some("missing_release"));
                }
                self.pointer_moved(e, *x, *y);
                if *down {
                    self.button_down(e, *x, *y, *button);
                } else {
                    let slot = button_slot(*button);
                    if let Some(p) = &mut self.presses[slot] {
                        p.span.input(self.injected_now);
                    }
                    self.close_press(slot, None);
                }
            }
            Some(InputEventKind::MouseWheel {
                x,
                y,
                delta,
                horizontal,
                injected: _,
            }) => self.wheel(e, *x, *y, *delta, *horizontal),
            Some(InputEventKind::Key {
                vk,
                scan,
                down,
                modifiers,
                injected: _,
            }) => {
                let reported = [
                    modifiers.ctrl,
                    modifiers.shift,
                    modifiers.alt,
                    modifiers.win,
                ];
                self.key(e, *vk, *scan, *down, reported);
            }
            Some(InputEventKind::FocusChange { app, .. }) => {
                let app: String = app.chars().take(MAX_APP_CHARS).collect();
                if self.app.as_deref() != Some(app.as_str()) {
                    self.close_run();
                    self.close_burst();
                    self.app = Some(app);
                }
            }
            Some(InputEventKind::InputLogging { .. }) => {
                // Paused: what was open cannot be completed. Resumed: the
                // keyboard state is unknown again. Either way, start clean.
                self.interrupt("input_paused");
                // The pointer may have changed monitors unrecorded.
                self.pointer_on_captured = None;
            }
            Some(InputEventKind::InputBlind { .. } | InputEventKind::InputRestored) => {
                // The hooks see nothing between the two: like a pause,
                // only not one the person chose.
                self.interrupt("input_blind");
                self.pointer_on_captured = None;
            }
            Some(InputEventKind::SessionLocked | InputEventKind::SessionUnlocked) => {
                // The lock screen takes the input. Win+L itself never
                // gets its releases.
                self.interrupt("session_locked");
                self.pointer_on_captured = None;
            }
            // A redaction that was already open, said again at the start
            // of a segment: nothing changes here. (When the segment with
            // the real start was lost, the hole has already interrupted
            // what was open.)
            Some(InputEventKind::RedactionStarted {
                continued: true, ..
            }) => {}
            Some(
                InputEventKind::RedactionStarted { scope, .. }
                | InputEventKind::RedactionEnded { scope, .. },
            ) => {
                // The recorder leaves input out between the two: keys
                // (and with scope `all` the mouse as well) go down and up
                // unrecorded. Nothing that is open can be completed, and
                // nothing is reduced from what is not there.
                self.interrupt("redacted");
                if *scope != RedactionScope::Keys {
                    self.pointer_on_captured = None;
                }
            }
            Some(InputEventKind::DisplayGeometry(g)) => self.mapping = Some(Mapping::of(g)),
            Some(InputEventKind::PointerMonitor { on_captured, .. }) => {
                self.pointer_on_captured = Some(*on_captured);
            }
            // Context that changes nothing about an action: the audio
            // device, a hole in the video (the clips already say where the
            // video stops), a count of input that was redacted (it is not
            // input a reader can see), and kinds this build does not know.
            Some(
                InputEventKind::AudioEndpoint { .. }
                | InputEventKind::VideoGap { .. }
                | InputEventKind::InputRedacted { .. }
                | InputEventKind::Unknown,
            )
            | None => {}
        }
        self.release(out);
        // What is left in `done` waits behind an open action. If that is
        // too much, the open action is what gives way.
        while self.done.len() > MAX_HELD_ACTIONS || self.held_points > MAX_HELD_PATH_POINTS {
            if !self.close_oldest_open() {
                break;
            }
            self.release(out);
        }
    }

    /// The stream has ended: close everything and hand back the rest.
    pub fn finish(mut self, out: &mut Vec<Action>) {
        self.interrupt("end");
        self.release(out);
    }

    fn pointer_moved(&mut self, e: &RawEvent, x: i32, y: i32) {
        for p in self.presses.iter_mut().flatten() {
            p.span.touch(e);
            p.reach = p.reach.max(reach(p.x, p.y, x, y));
            p.x_last = x;
            p.y_last = y;
            p.recorded += 1;
            if p.path.len() < MAX_DRAG_PATH_POINTS {
                p.path.push([e.t_hns, i64::from(x), i64::from(y)]);
            }
        }
    }

    fn button_down(&mut self, e: &RawEvent, x: i32, y: i32, button: MouseButton) {
        let slot = button_slot(button);
        self.close_run();
        self.close_burst();
        self.use_modifiers();
        let first_click = match self.pending_click.take() {
            Some(c)
                if button == MouseButton::Left
                    && e.t_hns.saturating_sub(c.span.t0) <= DOUBLE_CLICK_INTERVAL_HNS
                    && c.params.x.zip(c.params.y).is_some_and(|(cx, cy)| {
                        reach(cx, cy, x, y) <= i64::from(DOUBLE_CLICK_DISTANCE_PX)
                    }) =>
            {
                Some(Box::new(c))
            }
            other => {
                // Any other press ends the wait for a second click.
                self.pending_click = other;
                self.flush_pending_click();
                None
            }
        };
        self.presses[slot] = Some(Press {
            span: self.input_span(e),
            button,
            x,
            y,
            x_last: x,
            y_last: y,
            place: self.place(x, y),
            reach: 0,
            path: vec![[e.t_hns, i64::from(x), i64::from(y)]],
            recorded: 1,
            first_click,
        });
    }

    fn wheel(&mut self, e: &RawEvent, x: i32, y: i32, delta: i32, horizontal: bool) {
        if delta == 0 {
            return;
        }
        self.close_run();
        self.use_modifiers();
        let continues = self.burst.as_ref().is_some_and(|b| {
            b.horizontal == horizontal && (b.delta > 0) == (delta > 0) && b.span.mods == self.mods
        });
        if !continues {
            self.close_burst();
            self.burst = Some(Burst {
                span: self.span(e),
                x,
                y,
                place: self.place(x, y),
                horizontal,
                delta: 0,
                events: 0,
            });
        }
        if let Some(b) = &mut self.burst {
            b.span.touch(e);
            b.span.input(self.injected_now);
            b.delta = b.delta.saturating_add(i64::from(delta));
            b.events += 1;
        }
    }

    fn key(&mut self, e: &RawEvent, vk: u32, scan: u32, down: bool, reported: [bool; 4]) {
        if let Some(m) = modifier_of(vk) {
            // The recorder reports the modifiers held after each key
            // event, left and right keys combined, so its flags are the
            // state; this only has to notice the edges.
            let was_down = self.mods[m];
            self.mods = reported;
            self.mods_known = true;
            if down && !was_down {
                // Pressing a second modifier: neither is a lone tap.
                let alone = self.mods.iter().filter(|&&held| held).count() == 1;
                self.use_modifiers();
                if alone {
                    self.mod_holds[m] = Some(ModHold {
                        span: self.input_span(e),
                        vk,
                        scan,
                    });
                }
            } else if was_down && !self.mods[m] {
                if let Some(mut hold) = self.mod_holds[m].take() {
                    hold.span.touch(e);
                    hold.span.input(self.injected_now);
                    hold.span.mods = [false; 4];
                    self.finish_done(Done {
                        kind: ActionKind::Hotkey,
                        span: hold.span,
                        interrupted: None,
                        params: Params {
                            keys: Some(vec![MOD_NAMES[m].to_string()]),
                            vk: Some(hold.vk),
                            scan: Some(hold.scan),
                            key: Some(MOD_NAMES[m].to_string()),
                            ..Params::default()
                        },
                    });
                }
            }
            return;
        }
        self.mods = reported;
        self.mods_known = true;
        if !down {
            let injected = self.injected_now;
            if let Some(at) = self.keys.iter().position(|k| k.vk == vk) {
                self.keys[at].span.touch(e);
                self.keys[at].span.input(injected);
                self.close_key(at, None);
            } else if let Some(r) = &mut self.run {
                if let Some(at) = r.down.iter().position(|&v| v == vk) {
                    r.down.swap_remove(at);
                    r.span.touch(e);
                    r.span.input(injected);
                }
            }
            return;
        }
        self.use_modifiers();
        if let Some(at) = self.keys.iter().position(|k| k.vk == vk) {
            let k = &mut self.keys[at];
            if e.t_hns.saturating_sub(k.span.t_last) <= KEY_REPEAT_MAX_GAP_HNS {
                // Auto-repeat of a held key.
                k.span.touch(e);
                k.span.input(self.injected_now);
                k.repeats += 1;
                return;
            }
            // Too long after the last down to be a repeat: the release
            // was lost, and this is a new press.
            self.close_key(at, Some("missing_release"));
        }
        let command = self.mods[CTRL] || self.mods[ALT] || self.mods[WIN];
        let legend = us_legend(vk);
        let in_run = self.run.is_some();
        let types = !command && (legend.is_some() || (vk == VK_BACKSPACE && in_run));
        if types {
            self.close_burst();
            let continues = self
                .run
                .as_ref()
                .is_some_and(|r| e.t_hns.saturating_sub(r.span.t_last) <= TYPING_MAX_GAP_HNS);
            if !continues {
                self.close_run();
                self.run = Some(Run {
                    span: self.span(e),
                    count: 0,
                    text: String::new(),
                    vk,
                    scan,
                    down: Vec::new(),
                });
            }
            let shift = self.mods[SHIFT];
            let keep_text = self.opts.reconstruct_text;
            let injected = self.injected_now;
            if let Some(r) = &mut self.run {
                r.span.touch(e);
                r.span.input(injected);
                r.count += 1;
                if !r.down.contains(&vk) && r.down.len() < MAX_KEYS_DOWN {
                    r.down.push(vk);
                }
                if keep_text {
                    match legend {
                        Some((plain, shifted)) => r.text.push(if shift { shifted } else { plain }),
                        None => {
                            r.text.pop();
                        }
                    }
                }
            }
            return;
        }
        // A key that types nothing: a key press, or a hotkey if a
        // modifier is held (shift included: shift+delete, shift+f5).
        self.close_run();
        self.close_burst();
        if self.keys.len() >= MAX_KEYS_DOWN {
            // More keys than a keyboard reports at once: releases were
            // lost. The one held longest gives way.
            self.close_key(0, Some("timeout"));
        }
        self.keys.push(KeyHold {
            span: self.input_span(e),
            vk,
            scan,
            hotkey: self.mods.contains(&true),
            repeats: 0,
        });
    }

    // -- output ---------------------------------------------------------------

    /// Index of the first event of the oldest action still open.
    fn oldest_open(&self) -> Option<u64> {
        let presses = self.presses.iter().flatten().map(|p| {
            p.first_click
                .as_ref()
                .map_or(p.span.first_i, |c| c.span.first_i)
        });
        presses
            .chain(self.pending_click.iter().map(|c| c.span.first_i))
            .chain(self.burst.iter().map(|b| b.span.first_i))
            .chain(self.run.iter().map(|r| r.span.first_i))
            .chain(self.keys.iter().map(|k| k.span.first_i))
            .chain(self.mod_holds.iter().flatten().map(|h| h.span.first_i))
            .min()
    }

    /// Cut the open action that started first, so that what waits behind
    /// it can be handed back. False if nothing is open.
    fn close_oldest_open(&mut self) -> bool {
        enum Open {
            Press(usize),
            PendingClick,
            Burst,
            Run,
            Key(usize),
            ModHold(usize),
        }
        let mut oldest: Option<(u64, Open)> = None;
        let mut consider = |first_i: u64, open: Open| {
            if oldest.as_ref().is_none_or(|(i, _)| first_i < *i) {
                oldest = Some((first_i, open));
            }
        };
        for (slot, p) in self.presses.iter().enumerate() {
            if let Some(p) = p {
                let first = p.first_click.as_ref().map_or(&p.span, |c| &c.span);
                consider(first.first_i, Open::Press(slot));
            }
        }
        if let Some(c) = &self.pending_click {
            consider(c.span.first_i, Open::PendingClick);
        }
        if let Some(b) = &self.burst {
            consider(b.span.first_i, Open::Burst);
        }
        if let Some(r) = &self.run {
            consider(r.span.first_i, Open::Run);
        }
        for (at, k) in self.keys.iter().enumerate() {
            consider(k.span.first_i, Open::Key(at));
        }
        for (m, h) in self.mod_holds.iter().enumerate() {
            if let Some(h) = h {
                consider(h.span.first_i, Open::ModHold(m));
            }
        }
        match oldest {
            Some((_, Open::Press(slot))) => self.close_press(slot, Some("timeout")),
            Some((_, Open::PendingClick)) => self.flush_pending_click(),
            Some((_, Open::Burst)) => self.close_burst(),
            Some((_, Open::Run)) => self.close_run(),
            Some((_, Open::Key(at))) => self.close_key(at, Some("timeout")),
            Some((_, Open::ModHold(m))) => self.mod_holds[m] = None,
            None => return false,
        }
        true
    }

    fn release(&mut self, out: &mut Vec<Action>) {
        let limit = self.oldest_open();
        while let Some(entry) = self.done.first_entry() {
            if limit.is_some_and(|l| *entry.key() > l) {
                break;
            }
            let d = entry.remove();
            let points = d.params.path.as_ref().map_or(0, Vec::len);
            self.held_points = self.held_points.saturating_sub(points);
            let settled =
                (self.video.tick_of)(d.span.t_last.saturating_add(POST_ACTION_SETTLE_HNS));
            let frame_after = d
                .span
                .last_clip
                .and_then(|clip| (self.video.frame_at_or_after)(clip, settled));
            let modifiers = (!self.opts.keys_removed && d.span.mods_known).then(|| {
                MOD_NAMES
                    .iter()
                    .zip(d.span.mods)
                    .filter_map(|(n, held)| held.then_some(*n))
                    .collect()
            });
            out.push(Action {
                a: self.emitted,
                kind: d.kind,
                t_hns: d.span.t0,
                t_end_hns: d.span.t_last,
                events: [d.span.first_i, d.span.last_i],
                clip: d.span.clip,
                frame_before: d.span.frame_before,
                frame_after,
                injected: d.span.injected(),
                app: d.span.app,
                modifiers,
                interrupted: d.interrupted,
                params: d.params,
            });
            self.emitted += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Modifiers;

    const MS: Hns = HNS_PER_MS;
    /// Frames of the test video: 30 per second, on the 90 kHz timescale.
    const STEP: i64 = 3000;

    fn tick_of(t: Hns) -> i64 {
        (t * 9 + 500) / 1000
    }

    /// A synthetic event stream over clips given as (start, end) seconds.
    struct Stream {
        clips: Vec<(i64, i64)>,
        events: Vec<RawEvent>,
        /// Modifier keys that are down, by virtual-key code.
        held: Vec<u32>,
        /// Per hole between clips: whether events were lost in it. Holes
        /// without an entry lose them.
        events_lost: Vec<bool>,
    }

    impl Stream {
        fn new() -> Self {
            Self::with_clips(&[(0, 3600)])
        }

        fn with_clips(clips: &[(i64, i64)]) -> Self {
            Self {
                clips: clips.to_vec(),
                events: Vec::new(),
                held: Vec::new(),
                events_lost: Vec::new(),
            }
        }

        /// (start tick, end tick, first frame) of every clip.
        fn spans(&self) -> Vec<(i64, i64, u64)> {
            let mut first = 0u64;
            self.clips
                .iter()
                .map(|&(s, e)| {
                    let span = (s * 90_000, e * 90_000, first);
                    first += ((e - s) * 30) as u64;
                    span
                })
                .collect()
        }

        fn push(&mut self, t: Hns, kind: InputEventKind) -> &mut Self {
            let tick = tick_of(t);
            let hit = self
                .spans()
                .into_iter()
                .enumerate()
                .find(|(_, (s, e, _))| *s <= tick && tick < *e);
            // The export's rule for the frame strictly before an event.
            let (clip, frame_before) = match hit {
                Some((c, (start, _, first))) => {
                    let k = (tick - start) / STEP;
                    let prev = if start + k * STEP < tick { k } else { k - 1 };
                    (Some(c as u32), (prev >= 0).then(|| first + prev as u64))
                }
                None => (None, None),
            };
            self.events.push(RawEvent {
                i: self.events.len() as u64,
                t_hns: t,
                clip,
                frame_before,
                kind: Some(kind),
            });
            self
        }

        fn mv(&mut self, t: Hns, x: i32, y: i32) -> &mut Self {
            self.push(t, InputEventKind::MouseMove { x, y })
        }

        fn button(&mut self, t: Hns, b: MouseButton, down: bool, x: i32, y: i32) -> &mut Self {
            let button = b;
            self.push(
                t,
                InputEventKind::MouseButton {
                    x,
                    y,
                    button,
                    down,
                    injected: false,
                },
            )
        }

        /// A full left click at `t`, released 80 ms later.
        fn click(&mut self, t: Hns, x: i32, y: i32) -> &mut Self {
            self.button(t, MouseButton::Left, true, x, y).button(
                t + 80 * MS,
                MouseButton::Left,
                false,
                x,
                y,
            )
        }

        fn wheel(&mut self, t: Hns, delta: i32, horizontal: bool) -> &mut Self {
            let (x, y) = (500, 400);
            self.push(
                t,
                InputEventKind::MouseWheel {
                    x,
                    y,
                    delta,
                    horizontal,
                    injected: false,
                },
            )
        }

        fn key(&mut self, t: Hns, vk: u32, down: bool) -> &mut Self {
            // Like the recorder: the flags are the state after the event,
            // left and right keys combined.
            if modifier_of(vk).is_some() {
                self.held.retain(|&v| v != vk);
                if down {
                    self.held.push(vk);
                }
            }
            let has = |m: usize| self.held.iter().any(|&v| modifier_of(v) == Some(m));
            let modifiers = Modifiers {
                ctrl: has(CTRL),
                shift: has(SHIFT),
                alt: has(ALT),
                win: has(WIN),
            };
            let scan = vk + 1000;
            self.push(
                t,
                InputEventKind::Key {
                    vk,
                    scan,
                    down,
                    modifiers,
                    injected: false,
                },
            )
        }

        /// Press and release `vk`, 60 ms apart.
        fn tap(&mut self, t: Hns, vk: u32) -> &mut Self {
            self.key(t, vk, true).key(t + 60 * MS, vk, false)
        }

        fn focus(&mut self, t: Hns, app: &str) -> &mut Self {
            self.push(
                t,
                InputEventKind::FocusChange {
                    app: app.into(),
                    title: "a title".into(),
                    pid: 1,
                    rect: None,
                    monitor_id: None,
                },
            )
        }

        fn logging(&mut self, t: Hns, enabled: bool) -> &mut Self {
            self.push(t, InputEventKind::InputLogging { enabled })
        }

        fn reduce_with(&self, opts: ReducerOptions) -> Vec<Action> {
            let spans = self.spans();
            let after = |clip: u32, tick: i64| {
                let (start, end, first) = *spans.get(clip as usize)?;
                let k = ((tick - start).max(0) + STEP - 1) / STEP;
                (start + k * STEP < end).then(|| first + k as u64)
            };
            // Every clip but the last is followed by a hole.
            let breaks: Vec<i64> = spans[..spans.len() - 1].iter().map(|s| s.1).collect();
            let mut r = Reducer::new(
                opts,
                VideoContext {
                    frame_at_or_after: &after,
                    breaks: &breaks,
                    events_lost: &self.events_lost,
                    tick_of: &tick_of,
                },
            );
            let mut out = Vec::new();
            for e in &self.events {
                r.push(e, &mut out);
            }
            r.finish(&mut out);
            // Invariants of every reduction.
            for (n, a) in out.iter().enumerate() {
                assert_eq!(a.a, n as u64);
                assert!(a.events[0] <= a.events[1] && a.t_hns <= a.t_end_hns);
                assert_eq!(self.events[a.events[0] as usize].t_hns, a.t_hns);
                assert_eq!(self.events[a.events[1] as usize].t_hns, a.t_end_hns);
                assert_eq!(
                    a.frame_before,
                    self.events[a.events[0] as usize].frame_before
                );
                if let (Some(before), Some(clip)) = (a.frame_before, a.clip) {
                    // Strictly before: the frame started before the action.
                    let (start, _, first) = spans[clip as usize];
                    let pts = start + (before - first) as i64 * STEP;
                    assert!(pts < tick_of(a.t_hns), "{a:?}");
                }
                if let (Some(before), Some(after)) = (a.frame_before, a.frame_after) {
                    assert!(after > before);
                }
            }
            assert!(out.windows(2).all(|w| w[0].events[0] < w[1].events[0]));
            out
        }

        fn reduce(&self) -> Vec<Action> {
            self.reduce_with(ReducerOptions::default())
        }
    }

    fn kinds(actions: &[Action]) -> Vec<&'static str> {
        actions.iter().map(|a| a.kind.as_str()).collect()
    }

    const S: Hns = HNS_PER_SEC;
    use MouseButton::{Left, Middle, Right, X1};

    #[test]
    fn clicks_by_button() {
        let mut s = Stream::new();
        s.click(S, 10, 20)
            .button(2 * S, Right, true, 30, 40)
            .button(2 * S + 50 * MS, Right, false, 30, 40)
            .button(3 * S, Middle, true, 50, 60)
            .button(3 * S + 50 * MS, Middle, false, 50, 60)
            .button(4 * S, X1, true, 70, 80)
            .button(4 * S + 50 * MS, X1, false, 70, 80);
        let a = s.reduce();
        assert_eq!(kinds(&a), ["click", "right_click", "middle_click", "click"]);
        assert_eq!((a[0].params.x, a[0].params.y), (Some(10), Some(20)));
        let buttons: Vec<_> = a.iter().map(|a| a.params.button.unwrap()).collect();
        assert_eq!(buttons, ["left", "right", "middle", "x1"]);
        assert_eq!(a[0].events, [0, 1]);
        assert_eq!((a[0].t_hns, a[0].t_end_hns), (S, S + 80 * MS));
        // Pre-action frame: the click at exactly 1 s is on frame 30's own
        // tick, so the frame before it is 29. Post-action: the first frame
        // at least 500 ms after the release at 1.08 s is frame 48 (1.6 s).
        assert_eq!(a[0].frame_before, Some(29));
        assert_eq!(a[0].frame_after, Some(48));
        assert_eq!(a[0].modifiers, Some(vec![]));
        assert_eq!(a[0].app, None);
        assert_eq!(a[0].interrupted, None);
        // A release nobody pressed is ignored.
        let mut s = Stream::new();
        s.button(S, Left, false, 1, 1);
        assert!(s.reduce().is_empty());
    }

    #[test]
    fn double_click_or_two_clicks() {
        // Second press 300 ms after the first, 3 px away: a double click.
        let mut s = Stream::new();
        s.click(S, 100, 100).click(S + 300 * MS, 103, 98);
        let a = s.reduce();
        assert_eq!(kinds(&a), ["double_click"]);
        assert_eq!(a[0].events, [0, 3]);
        assert_eq!((a[0].params.x, a[0].params.y), (Some(100), Some(100)));
        assert_eq!((a[0].t_hns, a[0].t_end_hns), (S, S + 380 * MS));
        // Exactly at the interval still counts; one tick of the clock more
        // does not.
        let mut s = Stream::new();
        s.click(S, 100, 100)
            .click(S + DOUBLE_CLICK_INTERVAL_HNS, 100, 100);
        assert_eq!(kinds(&s.reduce()), ["double_click"]);
        let mut s = Stream::new();
        s.click(S, 100, 100)
            .click(S + DOUBLE_CLICK_INTERVAL_HNS + 1, 100, 100);
        assert_eq!(kinds(&s.reduce()), ["click", "click"]);
        // Too far apart in space.
        let mut s = Stream::new();
        s.click(S, 100, 100).click(S + 200 * MS, 105, 100);
        assert_eq!(kinds(&s.reduce()), ["click", "click"]);
        // Three quick clicks: a double click, then a click.
        let mut s = Stream::new();
        s.click(S, 9, 9)
            .click(S + 200 * MS, 9, 9)
            .click(S + 400 * MS, 9, 9);
        assert_eq!(kinds(&s.reduce()), ["double_click", "click"]);
        // Another button in between breaks the pair.
        let mut s = Stream::new();
        s.click(S, 9, 9)
            .button(S + 100 * MS, Right, true, 9, 9)
            .button(S + 150 * MS, Right, false, 9, 9)
            .click(S + 200 * MS, 9, 9);
        assert_eq!(kinds(&s.reduce()), ["click", "right_click", "click"]);
        // A click followed at once by a drag is a click and a drag.
        let mut s = Stream::new();
        s.click(S, 9, 9)
            .button(S + 200 * MS, Left, true, 9, 9)
            .mv(S + 250 * MS, 60, 9)
            .button(S + 300 * MS, Left, false, 60, 9);
        assert_eq!(kinds(&s.reduce()), ["click", "drag"]);
    }

    #[test]
    fn drag_or_click_with_jitter() {
        // The hand moves up to 4 px while clicking: still a click.
        let mut s = Stream::new();
        s.button(S, Left, true, 200, 200)
            .mv(S + 20 * MS, 202, 199)
            .mv(S + 40 * MS, 204, 196)
            .button(S + 60 * MS, Left, false, 203, 197);
        let a = s.reduce();
        assert_eq!(kinds(&a), ["click"]);
        assert_eq!(a[0].params.path, None);
        assert_eq!(a[0].events, [0, 3]);
        // One pixel more at any point, even if it comes back: a drag,
        // with every point of the path.
        let mut s = Stream::new();
        s.button(S, Left, true, 200, 200)
            .mv(S + 20 * MS, 205, 200)
            .mv(S + 40 * MS, 300, 250)
            .mv(S + 60 * MS, 201, 200)
            .button(S + 80 * MS, Right, true, 201, 200)
            .button(S + 90 * MS, Left, false, 201, 200)
            .button(S + 95 * MS, Right, false, 201, 200);
        let a = s.reduce();
        assert_eq!(kinds(&a), ["drag", "right_click"]);
        let p = &a[0].params;
        assert_eq!(
            (p.x, p.y, p.x_end, p.y_end),
            (Some(200), Some(200), Some(201), Some(200))
        );
        assert_eq!(
            p.path.as_deref().unwrap(),
            [
                [S, 200, 200],
                [S + 20 * MS, 205, 200],
                [S + 40 * MS, 300, 250],
                [S + 60 * MS, 201, 200],
                // The other button going down is a pointer sample too.
                [S + 80 * MS, 201, 200],
                [S + 90 * MS, 201, 200],
            ]
        );
        assert_eq!(p.path_points_recorded, Some(6));
        assert_eq!(p.path_truncated, None);
        assert_eq!(p.button, Some("left"));
    }

    #[test]
    fn drag_paths_can_be_downsampled() {
        let mut s = Stream::new();
        s.button(S, Left, true, 0, 0);
        // A straight scrub to the right with one pixel of wobble, then a
        // corner and a run down.
        for k in 1..=50 {
            s.mv(S + k * 10 * MS, (k * 10) as i32, (k % 2) as i32);
        }
        for k in 1..=20 {
            s.mv(S + (50 + k) * 10 * MS, 500, (k * 10) as i32);
        }
        s.button(S + 800 * MS, Left, false, 500, 200);
        let full = s.reduce();
        assert_eq!(full[0].params.path.as_ref().unwrap().len(), 72);
        let opts = ReducerOptions {
            drag_path_tolerance_px: 2,
            ..Default::default()
        };
        let a = s.reduce_with(opts);
        let p = &a[0].params;
        let path = p.path.as_ref().unwrap();
        assert_eq!(p.path_points_recorded, Some(72));
        // Ends and the corner survive, with their own times.
        assert_eq!(path.first(), Some(&[S, 0, 0]));
        assert_eq!(path.last(), Some(&[S + 800 * MS, 500, 200]));
        assert!(path.len() <= 5, "{path:?}");
        assert!(path.iter().any(|p| p[1] == 500 && p[2] <= 1));
        // Every dropped point is within the tolerance of the kept line.
        assert!(full[0].params.path.as_ref().unwrap().iter().all(|p| {
            path.windows(2).any(|w| {
                let (ax, ay, bx, by) = (w[0][1], w[0][2], w[1][1], w[1][2]);
                let cross = ((bx - ax) * (p[2] - ay) - (by - ay) * (p[1] - ax)).abs() as f64;
                let len = (((bx - ax).pow(2) + (by - ay).pow(2)) as f64).sqrt();
                w[0][0] <= p[0] && p[0] <= w[1][0] && cross / len.max(1.0) <= 2.0
            })
        }));
        assert_eq!(
            simplify_path(&[[0, 0, 0], [1, 5, 5], [2, 0, 0]], 3).len(),
            3
        );
        assert_eq!(
            simplify_path(&[[0, 0, 0], [1, 2, 2], [2, 0, 0]], 3).len(),
            2
        );
    }

    #[test]
    fn scroll_bursts() {
        let mut s = Stream::new();
        // Three notches down, 100 ms apart ...
        s.wheel(S, -120, false)
            .wheel(S + 100 * MS, -120, false)
            .wheel(S + 200 * MS, -240, false)
            // ... a reversal ...
            .wheel(S + 300 * MS, 120, false)
            // ... the same direction again, but after too long a pause ...
            .wheel(S + 300 * MS + SCROLL_COALESCE_GAP_HNS + 1, 120, false)
            // ... exactly at the limit still joins ...
            .wheel(S + 300 * MS + 2 * SCROLL_COALESCE_GAP_HNS + 1, 120, false)
            // ... and the other axis is another scroll.
            .wheel(2 * S, 120, true)
            .wheel(2 * S + 50 * MS, 0, true)
            .wheel(2 * S + 100 * MS, -120, true);
        let a = s.reduce();
        assert_eq!(kinds(&a), ["scroll"; 5]);
        let got: Vec<_> = a
            .iter()
            .map(|a| {
                let p = &a.params;
                (
                    p.delta.unwrap(),
                    p.direction.unwrap(),
                    p.wheel_events.unwrap(),
                    a.events,
                )
            })
            .collect();
        assert_eq!(
            got,
            [
                (-480, "down", 3, [0, 2]),
                (120, "up", 1, [3, 3]),
                (240, "up", 2, [4, 5]),
                (120, "right", 1, [6, 6]),
                (-120, "left", 1, [8, 8]),
            ]
        );
        assert_eq!((a[0].params.x, a[0].params.y), (Some(500), Some(400)));
        // Holding ctrl turns a scroll into a zoom: a different action.
        let mut s = Stream::new();
        s.wheel(S, 120, false)
            .key(S + 50 * MS, 0xA2, true)
            .wheel(S + 100 * MS, 120, false)
            .key(S + 150 * MS, 0xA2, false);
        let a = s.reduce();
        assert_eq!(kinds(&a), ["scroll", "scroll"]);
        assert_eq!(a[0].modifiers, Some(vec![]));
        assert_eq!(a[1].modifiers, Some(vec!["ctrl"]));
    }

    const VK_K: u32 = 0x4B;
    const LCTRL: u32 = 0xA2;
    const LSHIFT: u32 = 0xA0;
    const RSHIFT: u32 = 0xA1;
    const LALT: u32 = 0xA4;
    const LWIN: u32 = 0x5B;
    const ENTER: u32 = 0x0D;
    const DELETE: u32 = 0x2E;

    #[test]
    fn hotkeys_whatever_the_release_order() {
        let combos: [&[(u32, bool)]; 4] = [
            // Released in reverse order of pressing.
            &[
                (LCTRL, true),
                (LSHIFT, true),
                (VK_K, true),
                (VK_K, false),
                (LSHIFT, false),
                (LCTRL, false),
            ],
            // Modifiers released first.
            &[
                (LCTRL, true),
                (LSHIFT, true),
                (VK_K, true),
                (LCTRL, false),
                (LSHIFT, false),
                (VK_K, false),
            ],
            // Modifiers pressed in the other order, released around the key.
            &[
                (LSHIFT, true),
                (LCTRL, true),
                (VK_K, true),
                (LSHIFT, false),
                (VK_K, false),
                (LCTRL, false),
            ],
            // Both shift keys: letting one go does not release shift.
            &[
                (RSHIFT, true),
                (LSHIFT, true),
                (RSHIFT, false),
                (LCTRL, true),
                (VK_K, true),
                (VK_K, false),
                (LCTRL, false),
                (LSHIFT, false),
            ],
        ];
        for combo in combos {
            let mut s = Stream::new();
            for (n, &(vk, down)) in combo.iter().enumerate() {
                s.key(S + n as i64 * 30 * MS, vk, down);
            }
            let a = s.reduce();
            assert_eq!(kinds(&a), ["hotkey"], "{combo:?}");
            let p = &a[0].params;
            assert_eq!(p.keys.as_deref().unwrap(), ["ctrl", "shift", "k"]);
            assert_eq!(
                (p.vk, p.scan, p.key.as_deref()),
                (Some(VK_K), Some(VK_K + 1000), Some("k"))
            );
            assert_eq!(a[0].modifiers, Some(vec!["ctrl", "shift"]));
            // From the key going down to the key coming up.
            let down = combo.iter().position(|&c| c == (VK_K, true)).unwrap() as u64;
            let up = combo.iter().position(|&c| c == (VK_K, false)).unwrap() as u64;
            assert_eq!(a[0].events, [down, up]);
        }
        // Two keys under one held modifier are two hotkeys.
        let mut s = Stream::new();
        s.key(S, LCTRL, true)
            .tap(S + 100 * MS, 0x43)
            .tap(S + 400 * MS, 0x56)
            .key(S + 600 * MS, LCTRL, false);
        let a = s.reduce();
        assert_eq!(kinds(&a), ["hotkey", "hotkey"]);
        assert_eq!(a[0].params.keys.as_deref().unwrap(), ["ctrl", "c"]);
        assert_eq!(a[1].params.keys.as_deref().unwrap(), ["ctrl", "v"]);
        // A key that types nothing is a hotkey with shift alone; alt and
        // win make a hotkey of anything; auto-repeat is counted.
        let mut s = Stream::new();
        s.key(S, LSHIFT, true)
            .tap(S + 50 * MS, DELETE)
            .key(S + 200 * MS, LSHIFT, false)
            .key(2 * S, LALT, true)
            .tap(2 * S + 50 * MS, 0x73)
            .key(2 * S + 200 * MS, LALT, false)
            .key(3 * S, LWIN, true)
            .tap(3 * S + 50 * MS, 0x44)
            .key(3 * S + 200 * MS, LWIN, false)
            .key(4 * S, LCTRL, true)
            .key(4 * S + 50 * MS, 0x5A, true)
            .key(4 * S + 550 * MS, 0x5A, true)
            .key(4 * S + 580 * MS, 0x5A, true)
            .key(4 * S + 600 * MS, 0x5A, false)
            .key(4 * S + 700 * MS, LCTRL, false);
        let a = s.reduce();
        let keys: Vec<_> = a
            .iter()
            .map(|a| a.params.keys.clone().unwrap().join("+"))
            .collect();
        assert_eq!(keys, ["shift+delete", "alt+f4", "win+d", "ctrl+z"]);
        assert_eq!(a[3].params.repeats, Some(2));
        assert_eq!(a[0].params.repeats, None);
    }

    #[test]
    fn a_modifier_alone() {
        // Tapped on its own it is an action (win opens the start menu).
        let mut s = Stream::new();
        s.tap(S, LWIN);
        let a = s.reduce();
        assert_eq!(kinds(&a), ["hotkey"]);
        assert_eq!(a[0].params.keys.as_deref().unwrap(), ["win"]);
        assert_eq!(a[0].modifiers, Some(vec![]));
        // Held for a click, a scroll or another key it is only a modifier.
        let mut s = Stream::new();
        s.key(S, LSHIFT, true)
            .click(S + 100 * MS, 5, 5)
            .key(S + 300 * MS, LSHIFT, false)
            .key(2 * S, LCTRL, true)
            .wheel(2 * S + 100 * MS, 120, false)
            .key(2 * S + 200 * MS, LCTRL, false)
            .key(3 * S, LCTRL, true)
            .key(3 * S + 10 * MS, LSHIFT, true)
            .key(3 * S + 20 * MS, LSHIFT, false)
            .key(3 * S + 30 * MS, LCTRL, false);
        let a = s.reduce();
        assert_eq!(kinds(&a), ["click", "scroll"]);
        assert_eq!(a[0].modifiers, Some(vec!["shift"]));
        assert_eq!(a[1].modifiers, Some(vec!["ctrl"]));
    }

    fn type_word(s: &mut Stream, t: Hns, word: &str) {
        for (n, c) in word.chars().enumerate() {
            let t = t + n as i64 * 120 * MS;
            let upper = c.is_ascii_uppercase();
            if upper {
                s.key(t - 10 * MS, LSHIFT, true);
            }
            let vk = match c {
                ' ' => 0x20,
                '<' => VK_BACKSPACE,
                c => c.to_ascii_uppercase() as u32,
            };
            s.tap(t, vk);
            if upper {
                s.key(t + 70 * MS, LSHIFT, false);
            }
        }
    }

    #[test]
    fn typing_runs_and_key_presses() {
        let mut s = Stream::new();
        type_word(&mut s, S, "Hello wirld<<<<orld");
        s.tap(4 * S, ENTER);
        // A single letter on its own (a transport key in an editor).
        s.tap(10 * S, VK_K);
        // Two letters further apart than a typing run allows.
        s.tap(20 * S, 0x4A)
            .tap(20 * S + 60 * MS + TYPING_MAX_GAP_HNS + 1, 0x4C);
        let a = s.reduce();
        assert_eq!(
            kinds(&a),
            ["typing", "key_press", "key_press", "key_press", "key_press"]
        );
        assert_eq!(a[0].params.count, Some(19));
        assert_eq!(a[0].params.text, None);
        assert_eq!(a[0].params.vk, None);
        assert_eq!(a[0].t_hns, S);
        assert_eq!(a[0].t_end_hns, S + 18 * 120 * MS + 60 * MS);
        // The run starts with shift held for the capital.
        assert_eq!(a[0].modifiers, Some(vec!["shift"]));
        let names: Vec<_> = a[1..]
            .iter()
            .map(|a| a.params.key.clone().unwrap())
            .collect();
        assert_eq!(names, ["enter", "k", "j", "l"]);
        assert_eq!(a[2].params.vk, Some(VK_K));
        assert_eq!((a[2].t_hns, a[2].t_end_hns), (10 * S, 10 * S + 60 * MS));
        // No characters anywhere unless asked for.
        let json = serde_json::to_string(&a).unwrap();
        assert!(!json.contains("\"text\""), "{json}");
        assert!(!json.contains("ello"), "{json}");

        let typed = s.reduce_with(ReducerOptions {
            reconstruct_text: true,
            ..Default::default()
        });
        assert_eq!(kinds(&typed)[0], "type");
        assert_eq!(typed[0].params.text.as_deref(), Some("Hello world"));
        assert_eq!(typed[0].params.count, Some(19));
        assert_eq!(typed[0].events, a[0].events);
        // Single keys stay key presses either way.
        assert_eq!(kinds(&typed)[1..], kinds(&a)[1..]);

        // A click, a hotkey or a change of application ends a run.
        let mut s = Stream::new();
        type_word(&mut s, S, "ab");
        s.click(S + 300 * MS, 1, 1);
        type_word(&mut s, S + 500 * MS, "cd");
        s.key(S + 800 * MS, LCTRL, true)
            .tap(S + 850 * MS, 0x53)
            .key(S + 950 * MS, LCTRL, false);
        type_word(&mut s, S + 1000 * MS, "ef");
        s.focus(S + 1300 * MS, "other.exe");
        type_word(&mut s, S + 1400 * MS, "gh");
        let a = s.reduce();
        assert_eq!(
            kinds(&a),
            ["typing", "click", "typing", "hotkey", "typing", "typing"]
        );
        assert!(a
            .iter()
            .all(|a| a.kind != ActionKind::Typing || a.params.count == Some(2)));
        assert_eq!(a[5].app.as_deref(), Some("other.exe"));
        assert_eq!(a[4].app, None);
    }

    #[test]
    fn key_names() {
        assert_eq!(key_name(0x41), "a");
        assert_eq!(key_name(0x35), "5");
        assert_eq!(key_name(0x70), "f1");
        assert_eq!(key_name(0x7B), "f12");
        assert_eq!(key_name(0x65), "numpad5");
        assert_eq!(key_name(0xBF), "/");
        assert_eq!(key_name(0x20), "space");
        assert_eq!(key_name(0xA3), "ctrl");
        assert_eq!(key_name(0xFF), "vk_0xFF");
        assert_eq!(key_name(0x1234), "vk_0x1234");
    }

    #[test]
    fn a_gap_interrupts_what_is_open() {
        // Video from 0 to 10 s and from 20 s on; nothing in between.
        let mut s = Stream::with_clips(&[(0, 10), (20, 60)]);
        s.focus(S, "editor.exe")
            // A drag that is still going when the video stops.
            .button(8 * S, Left, true, 100, 100)
            .mv(9 * S, 300, 100)
            // A key that goes down before the hole and up after it.
            .key(9 * S + 500 * MS, DELETE, true)
            .key(21 * S, DELETE, false)
            .button(21 * S + 100 * MS, Left, false, 600, 100)
            .click(22 * S, 5, 5);
        let a = s.reduce();
        assert_eq!(kinds(&a), ["drag", "key_press", "click"]);
        assert_eq!(a[0].interrupted, Some("gap"));
        assert_eq!(a[1].interrupted, Some("gap"));
        assert_eq!(a[2].interrupted, None);
        // The drag ends with the last thing seen of it.
        assert_eq!(a[0].events, [1, 2]);
        assert_eq!(a[0].t_end_hns, 9 * S);
        assert_eq!(
            (a[0].params.x_end, a[0].params.y_end),
            (Some(300), Some(100))
        );
        assert_eq!(a[0].clip, Some(0));
        // 9.5 s is still in the first clip; 10 s would not be.
        assert_eq!(a[0].frame_after, Some(285));
        assert_eq!(a[1].frame_after, None);
        // The releases after the hole belong to nothing.
        assert_eq!(a[2].events, [6, 7]);
        assert_eq!(a[2].clip, Some(1));
        // Focus is unknown after a hole until it is reported again.
        assert_eq!(a[0].app.as_deref(), Some("editor.exe"));
        assert_eq!(a[2].app, None);
        // An action that starts on a clip's first tick has no frame before.
        let mut s = Stream::with_clips(&[(0, 10), (20, 60)]);
        s.click(20 * S, 5, 5).click(59 * S + 800 * MS, 5, 5);
        let a = s.reduce();
        assert_eq!((a[0].clip, a[0].frame_before), (Some(1), None));
        assert_eq!(a[0].frame_after, Some(300 + 18));
        // Nothing left of the clip half a second after the last click.
        assert_eq!(
            (a[1].frame_before, a[1].frame_after),
            (Some(300 + 1193), None)
        );
    }

    #[test]
    fn pausing_input_logging_interrupts_what_is_open() {
        let mut s = Stream::new();
        s.key(S, LCTRL, true)
            .button(S + 100 * MS, Left, true, 10, 10)
            .logging(S + 200 * MS, false)
            .logging(5 * S, true)
            .button(5 * S + 100 * MS, Left, false, 10, 10)
            // Ctrl went up while nothing was logged.
            .click(6 * S, 20, 20);
        s.held.clear();
        type_word(&mut s, 7 * S, "ab");
        s.logging(7 * S + 200 * MS, false);
        let a = s.reduce();
        assert_eq!(kinds(&a), ["click", "click", "typing"]);
        assert_eq!(a[0].interrupted, Some("input_paused"));
        assert_eq!(a[0].events, [1, 1]);
        assert_eq!(a[0].modifiers, Some(vec!["ctrl"]));
        // After the pause the old modifier state is not trusted, and
        // nothing else is known until a key event reports it again.
        assert_eq!(a[1].modifiers, None);
        assert_eq!(a[1].interrupted, None);
        assert_eq!(a[2].modifiers, Some(vec![]));
        // A typing run is complete as far as it goes.
        assert_eq!(a[2].interrupted, None);
        assert_eq!(a[2].params.count, Some(2));
    }

    #[test]
    fn lost_releases_and_long_holds_are_cut() {
        let mut s = Stream::new();
        // A press whose release never arrives, then a real click.
        s.button(S, Left, true, 10, 10)
            .button(5 * S, Left, true, 50, 50)
            .button(5 * S + 50 * MS, Left, false, 50, 50)
            // A key held past the limit.
            .key(10 * S, DELETE, true)
            .mv(10 * S + MAX_ACTION_HOLD_HNS + 1, 0, 0)
            // A button still down when the stream ends.
            .button(700 * S, Right, true, 1, 1);
        let a = s.reduce();
        assert_eq!(kinds(&a), ["click", "click", "key_press", "right_click"]);
        let why: Vec<_> = a.iter().map(|a| a.interrupted).collect();
        assert_eq!(
            why,
            [Some("missing_release"), None, Some("timeout"), Some("end")]
        );
        assert_eq!(a[2].events, [3, 3]);
    }

    #[test]
    fn output_is_ordered_by_first_event_and_deterministic() {
        let mut s = Stream::new();
        s.focus(0, "editor.exe")
            // A long drag with a key press and a scroll inside it.
            .button(S, Left, true, 0, 0)
            .mv(S + 100 * MS, 50, 0)
            .tap(S + 200 * MS, ENTER)
            .wheel(S + 400 * MS, -120, false)
            .mv(S + 900 * MS, 90, 0)
            .button(2 * S, Left, false, 90, 0)
            .click(3 * S, 5, 5)
            .tap(3 * S + 100 * MS, ENTER);
        let a = s.reduce();
        // The drag started first, so it comes first although the key
        // press and the scroll finished long before it.
        assert_eq!(
            kinds(&a),
            ["drag", "key_press", "scroll", "click", "key_press"]
        );
        assert_eq!(a[0].events, [1, 7]);
        assert!(a.iter().all(|a| a.app.as_deref() == Some("editor.exe")));
        assert_eq!(a, s.reduce());
        assert_eq!(
            serde_json::to_string(&a).unwrap(),
            serde_json::to_string(&s.reduce()).unwrap()
        );
        // The serialized form: common fields first, in a fixed order.
        let line = serde_json::to_string(&a[3]).unwrap();
        assert_eq!(
            line,
            r#"{"a":3,"type":"click","t_hns":30000000,"t_end_hns":30800000,"events":[8,9],"clip":0,"frame_before":89,"frame_after":108,"app":"editor.exe","modifiers":[],"injected":"none","x":5,"y":5,"button":"left"}"#
        );
    }

    #[test]
    fn without_key_events_modifiers_are_unknown() {
        let mut s = Stream::new();
        s.click(S, 1, 1).wheel(2 * S, 120, false);
        let a = s.reduce_with(ReducerOptions {
            keys_removed: true,
            ..Default::default()
        });
        assert_eq!(kinds(&a), ["click", "scroll"]);
        assert!(a.iter().all(|a| a.modifiers.is_none()));
        assert!(a.iter().all(|a| !a.kind.from_keys()));
        assert!(serde_json::to_string(&a[0])
            .unwrap()
            .contains("\"modifiers\":null"));
    }

    #[test]
    fn events_parse_from_export_lines() {
        let line = r#"{"i":7,"t_hns":1334333,"t_s":0.1334333,"frame":4,"frame_before":3,"clip":0,"clip_frame":4,"type":"key","down":true,"modifiers":{"alt":false,"ctrl":false,"shift":true,"win":false},"scan":30,"vk":65}"#;
        let e = RawEvent::from_json(&serde_json::from_str(line).unwrap()).unwrap();
        assert_eq!(
            (e.i, e.t_hns, e.clip, e.frame_before),
            (7, 1_334_333, Some(0), Some(3))
        );
        assert!(matches!(
            e.kind,
            Some(InputEventKind::Key {
                vk: 65,
                down: true,
                ..
            })
        ));
        let line = r#"{"i":8,"t_hns":5,"t_s":0.0000005,"frame":null,"frame_before":null,"clip":null,"clip_frame":null,"type":"something_new","x":"y"}"#;
        let e = RawEvent::from_json(&serde_json::from_str(line).unwrap()).unwrap();
        assert_eq!((e.clip, e.frame_before, e.kind), (None, None, None));
    }

    /// Feed `events` straight to a reducer over one endless clip, with
    /// the exporter's own (clamping) tick conversion.
    fn reduce_raw(events: &[(Hns, InputEventKind)]) -> (Vec<Action>, usize) {
        let after = |_: u32, _: i64| None;
        let tick = |t: Hns| crate::fmp4::hns_to_ticks(t, 90_000);
        let mut r = Reducer::new(
            ReducerOptions {
                drag_path_tolerance_px: 3,
                ..Default::default()
            },
            VideoContext {
                frame_at_or_after: &after,
                breaks: &[0, 1_000_000],
                events_lost: &[],
                tick_of: &tick,
            },
        );
        let mut out = Vec::new();
        let mut most_waiting = 0;
        for (i, (t_hns, kind)) in events.iter().enumerate() {
            let e = RawEvent {
                i: i as u64,
                t_hns: *t_hns,
                clip: Some(0),
                frame_before: None,
                kind: Some(kind.clone()),
            };
            r.push(&e, &mut out);
            most_waiting = most_waiting.max(r.done.len());
        }
        r.finish(&mut out);
        (out, most_waiting)
    }

    #[test]
    fn extreme_times_and_coordinates_never_panic() {
        use InputEventKind::{Key, MouseButton as Button, MouseMove, MouseWheel};
        let button = |down| Button {
            x: 1,
            y: 1,
            button: Left,
            down,
            injected: false,
        };
        let wheel = MouseWheel {
            x: 0,
            y: 0,
            delta: i32::MAX,
            horizontal: false,
            injected: false,
        };
        let key = |vk, down| Key {
            vk,
            scan: 1,
            down,
            modifiers: Modifiers::default(),
            injected: false,
        };
        let (lo, hi) = (i64::MIN, i64::MAX);
        let cases: Vec<Vec<(Hns, InputEventKind)>> = vec![
            // A press at one end of the clock, anything at the other.
            vec![(lo, button(true)), (hi, MouseMove { x: 1, y: 2 })],
            vec![(lo, wheel.clone()), (hi, wheel.clone())],
            vec![(lo, key(DELETE, true)), (hi, key(DELETE, true))],
            vec![(lo, key(0x41, true)), (hi, key(0x42, true))],
            // A finished click, then a press at the far end.
            vec![(lo, button(true)), (lo, button(false)), (hi, button(true))],
            // The same, running backwards.
            vec![(hi, button(true)), (hi, button(false)), (lo, button(true))],
            vec![(hi, key(0x41, true)), (lo, key(0x41, true))],
            vec![(hi, wheel.clone()), (lo, wheel.clone()), (0, wheel)],
            // A drag across the whole coordinate space, thinned.
            vec![
                (0, button(true)),
                (
                    1,
                    MouseMove {
                        x: i32::MIN,
                        y: i32::MIN,
                    },
                ),
                (
                    2,
                    MouseMove {
                        x: i32::MAX,
                        y: i32::MIN,
                    },
                ),
                (
                    3,
                    MouseMove {
                        x: i32::MIN,
                        y: i32::MAX,
                    },
                ),
                (
                    4,
                    MouseMove {
                        x: i32::MAX,
                        y: i32::MAX,
                    },
                ),
                (5, button(false)),
            ],
        ];
        for events in cases {
            let (out, _) = reduce_raw(&events);
            assert!(!out.is_empty(), "{events:?}");
        }
        let far = [
            [0, i64::from(i32::MIN), i64::from(i32::MIN)],
            [1, i64::from(i32::MAX), i64::from(i32::MIN)],
            [2, i64::from(i32::MIN), i64::from(i32::MAX)],
            [3, i64::from(i32::MAX), i64::from(i32::MAX)],
        ];
        for tol in [1, 1000, u32::MAX] {
            let kept = simplify_path(&far, tol);
            assert_eq!((kept[0], kept[kept.len() - 1]), (far[0], far[3]));
        }
    }

    #[test]
    fn the_backlog_behind_an_open_action_is_bounded() {
        use InputEventKind::{Key, MouseButton as Button, MouseMove};
        let key = |down| Key {
            vk: DELETE,
            scan: 1,
            down,
            modifiers: Modifiers::default(),
            injected: false,
        };
        let right = |x, down| Button {
            x,
            y: 0,
            button: Right,
            down,
            injected: false,
        };
        // A key goes down and stays down (its release is lost) while
        // thousands of clicks are made, all inside the ten minutes a key
        // may be held. Every click is finished at once but has to wait
        // behind the key.
        let clicks = 3 * MAX_HELD_ACTIONS;
        let mut events = vec![(0, key(true))];
        for n in 0..clicks as i64 {
            events.push((1000 + n * 20_000, right(0, true)));
            events.push((1000 + n * 20_000 + 5_000, right(0, false)));
        }
        assert!(events[events.len() - 1].0 < MAX_ACTION_HOLD_HNS);
        let (out, most_waiting) = reduce_raw(&events);
        assert_eq!(out.len(), clicks + 1);
        assert!(
            most_waiting <= MAX_HELD_ACTIONS + 1,
            "{most_waiting} actions waited"
        );
        // The key gave way, and says so; nothing else was touched.
        assert_eq!(out[0].kind, ActionKind::KeyPress);
        assert_eq!(out[0].interrupted, Some("timeout"));
        assert!(out[1..]
            .iter()
            .all(|a| a.kind == ActionKind::RightClick && a.interrupted.is_none()));
        assert!(out.windows(2).all(|w| w[0].events[0] < w[1].events[0]));

        // The same with few actions that are large: drags of 1000 points.
        let points = 1000;
        let drags = 2 * MAX_HELD_PATH_POINTS / points;
        let mut events = vec![(0, key(true))];
        let mut t = 1000;
        for _ in 0..drags {
            events.push((t, right(0, true)));
            for k in 1..points as i32 - 1 {
                t += 10;
                // A zigzag, so that thinning the path keeps every point.
                let y = if k % 2 == 0 { 0 } else { 100 };
                events.push((t, MouseMove { x: k * 10, y }));
            }
            t += 10;
            events.push((t, right(points as i32 * 10, false)));
            t += 10;
        }
        assert!(t < MAX_ACTION_HOLD_HNS);
        let (out, most_waiting) = reduce_raw(&events);
        assert_eq!(out.len(), drags + 1);
        assert!(drags < MAX_HELD_ACTIONS);
        assert!(
            most_waiting <= MAX_HELD_PATH_POINTS / points + 1,
            "{most_waiting} drags waited"
        );
        assert_eq!(out[0].interrupted, Some("timeout"));
        assert!(out[1..].iter().all(|a| {
            a.kind == ActionKind::Drag
                && a.interrupted.is_none()
                && a.params.path.as_ref().is_some_and(|p| p.len() == points)
        }));

        // Below the limits nothing is cut.
        let mut s = Stream::new();
        s.key(S, DELETE, true);
        for n in 0..100 {
            s.click(2 * S + n * 600 * MS, 5, 5);
        }
        s.key(100 * S, DELETE, false);
        let a = s.reduce();
        assert_eq!(a.len(), 101);
        assert!(a.iter().all(|a| a.interrupted.is_none()));
    }

    #[test]
    fn a_key_down_long_after_the_last_is_a_new_press() {
        // Held with auto-repeat: one press.
        let mut s = Stream::new();
        s.key(S, DELETE, true);
        for n in 0..20 {
            s.key(S + 500 * MS + n * 33 * MS, DELETE, true);
        }
        s.key(3 * S, DELETE, false);
        let a = s.reduce();
        assert_eq!(kinds(&a), ["key_press"]);
        assert_eq!(a[0].params.repeats, Some(20));
        assert_eq!((a[0].t_hns, a[0].t_end_hns), (S, 3 * S));
        assert_eq!(a[0].interrupted, None);

        // The release at 1 s is lost. The next press of the key, a minute
        // later, is not an auto-repeat of the first.
        let mut s = Stream::new();
        s.key(S, DELETE, true)
            .key(61 * S, DELETE, true)
            .key(61 * S + 80 * MS, DELETE, false);
        let a = s.reduce();
        assert_eq!(kinds(&a), ["key_press", "key_press"]);
        assert_eq!(a[0].interrupted, Some("missing_release"));
        assert_eq!((a[0].t_hns, a[0].t_end_hns), (S, S));
        assert_eq!(a[0].params.repeats, None);
        assert_eq!(a[1].interrupted, None);
        assert_eq!((a[1].t_hns, a[1].t_end_hns), (61 * S, 61 * S + 80 * MS));
        assert_eq!(a[1].params.repeats, None);

        // The limit is on the silence between two downs, not on the hold.
        let mut s = Stream::new();
        s.key(S, DELETE, true)
            .key(S + KEY_REPEAT_MAX_GAP_HNS, DELETE, true)
            .key(S + 2 * KEY_REPEAT_MAX_GAP_HNS + 1, DELETE, true)
            .key(10 * S, DELETE, false);
        let a = s.reduce();
        assert_eq!(kinds(&a), ["key_press", "key_press"]);
        assert_eq!(a[0].params.repeats, Some(1));
        assert_eq!(a[0].interrupted, Some("missing_release"));
        assert_eq!(a[1].interrupted, None);

        // A hotkey with a lost release does not swallow the next one.
        let mut s = Stream::new();
        s.key(S, LCTRL, true)
            .key(S + 100 * MS, 0x53, true)
            .key(30 * S, 0x53, true)
            .key(30 * S + 50 * MS, 0x53, false)
            .key(31 * S, LCTRL, false);
        let a = s.reduce();
        assert_eq!(kinds(&a), ["hotkey", "hotkey"]);
        assert_eq!(a[0].interrupted, Some("missing_release"));
        assert_eq!(a[0].t_end_hns, S + 100 * MS);
        assert_eq!(a[1].interrupted, None);
    }

    #[test]
    fn modifiers_are_unknown_after_a_hole_until_a_key_event() {
        // Shift goes down, then the video stops for ten seconds.
        let mut s = Stream::with_clips(&[(0, 10), (20, 60)]);
        s.key(S, LSHIFT, true)
            .click(2 * S, 1, 1)
            .click(21 * S, 1, 1)
            .wheel(22 * S, 120, false);
        // Shift was released during the hole; the next key event says so.
        s.held.clear();
        s.tap(23 * S, ENTER).click(24 * S, 1, 1);
        let a = s.reduce();
        assert_eq!(
            kinds(&a),
            ["click", "click", "scroll", "key_press", "click"]
        );
        assert_eq!(a[0].modifiers, Some(vec!["shift"]));
        assert_eq!(a[1].modifiers, None);
        assert_eq!(a[2].modifiers, None);
        assert_eq!(a[3].modifiers, Some(vec![]));
        assert_eq!(a[4].modifiers, Some(vec![]));
        assert!(serde_json::to_string(&a[1])
            .unwrap()
            .contains("\"modifiers\":null"));
        // Before the first key event of a session nothing is held.
        let mut s = Stream::new();
        s.click(S, 1, 1);
        assert_eq!(s.reduce()[0].modifiers, Some(vec![]));
    }

    /// Mark the last `n` events as injected.
    fn inject(s: &mut Stream, n: usize) {
        let from = s.events.len() - n;
        for e in &mut s.events[from..] {
            match e.kind.as_mut().unwrap() {
                InputEventKind::MouseButton { injected, .. }
                | InputEventKind::MouseWheel { injected, .. }
                | InputEventKind::Key { injected, .. } => *injected = true,
                other => panic!("{other:?} cannot be injected"),
            }
        }
    }

    #[test]
    fn injected_input_is_none_some_or_all_of_an_action() {
        let mut s = Stream::new();
        // A physical click, a synthetic one, and one pressed by software
        // but released by hand.
        s.click(S, 1, 1).click(3 * S, 1, 1);
        inject(&mut s, 2);
        s.button(5 * S, Right, true, 1, 1);
        inject(&mut s, 1);
        s.button(5 * S + 50 * MS, Right, false, 1, 1);
        // Pointer movement carries no flag: a drag is judged by its
        // press and release.
        s.button(7 * S, Left, true, 0, 0);
        inject(&mut s, 1);
        s.mv(7 * S + 100 * MS, 50, 0)
            .button(7 * S + 200 * MS, Left, false, 50, 0);
        inject(&mut s, 1);
        // A double click of one real and one synthetic click.
        s.click(10 * S, 9, 9).click(10 * S + 200 * MS, 9, 9);
        inject(&mut s, 2);
        // A scroll with one synthetic notch among three.
        s.wheel(13 * S, 120, false)
            .wheel(13 * S + 50 * MS, 120, false);
        inject(&mut s, 1);
        s.wheel(13 * S + 100 * MS, 120, false);
        // A synthetic hotkey, key press and typing run.
        s.key(15 * S, LCTRL, true);
        s.tap(15 * S + 100 * MS, VK_K);
        inject(&mut s, 2);
        s.key(15 * S + 300 * MS, LCTRL, false);
        s.tap(17 * S, ENTER);
        inject(&mut s, 2);
        type_word(&mut s, 19 * S, "ab");
        inject(&mut s, 4);
        type_word(&mut s, 22 * S, "cd");
        inject(&mut s, 1);
        type_word(&mut s, 25 * S, "ef");
        let a = s.reduce();
        let got: Vec<_> = a.iter().map(|a| (a.kind.as_str(), a.injected)).collect();
        use Injected::{All, None as Clean, Some as Mixed};
        assert_eq!(
            got,
            [
                ("click", Clean),
                ("click", All),
                ("right_click", Mixed),
                ("drag", All),
                ("double_click", Mixed),
                ("scroll", Mixed),
                // The held ctrl is not counted, only the key.
                ("hotkey", All),
                ("key_press", All),
                ("typing", All),
                ("typing", Mixed),
                ("typing", Clean),
            ]
        );
        let line = serde_json::to_string(&a[1]).unwrap();
        assert!(line.contains("\"injected\":\"all\""), "{line}");
        for i in Injected::ALL {
            assert_eq!(Injected::parse(i.as_str()), Some(i));
        }
    }

    fn rect(left: i32, top: i32, width: u32, height: u32) -> PixelRect {
        PixelRect {
            left,
            top,
            width,
            height,
        }
    }

    /// A 1280 x 1024 monitor left of the primary one, pillarboxed into a
    /// 1920 x 1080 video.
    fn geometry() -> InputEventKind {
        InputEventKind::DisplayGeometry(Box::new(DisplayGeometry {
            monitor_id: "MON-B".into(),
            monitor_rect: rect(-1280, 0, 1280, 1024),
            output_width: 1920,
            output_height: 1080,
            content_rect: rect(285, 0, 1350, 1080),
            ..Default::default()
        }))
    }

    fn placed(a: &Action) -> (Option<bool>, Option<u32>, Option<u32>) {
        (a.params.on_screen, a.params.x_video, a.params.y_video)
    }

    #[test]
    fn pointer_positions_are_mapped_into_the_video() {
        let mut s = Stream::new();
        // Before any geometry nothing is known.
        s.click(S, -640, 512);
        s.push(2 * S, geometry());
        s.click(3 * S, -640, 512)
            // On the primary monitor, which is not recorded.
            .click(5 * S, 100, 100)
            .wheel(7 * S, 120, false)
            // A drag from the recorded monitor onto the other one.
            .button(9 * S, Left, true, -1280, 0)
            .mv(9 * S + 100 * MS, -600, 10)
            .button(9 * S + 200 * MS, Left, false, 40, 10)
            // And one that stays.
            .button(11 * S, Left, true, -1, 1023)
            .mv(11 * S + 100 * MS, -600, 10)
            .button(11 * S + 200 * MS, Left, false, -640, 512)
            // A double click is where its first click was.
            .click(13 * S, -640, 512)
            .click(13 * S + 200 * MS, -641, 512)
            .tap(15 * S, ENTER);
        let a = s.reduce();
        assert_eq!(
            kinds(&a),
            [
                "click",
                "click",
                "click",
                "scroll",
                "drag",
                "drag",
                "double_click",
                "key_press"
            ]
        );
        assert_eq!(placed(&a[0]), (None, None, None));
        assert_eq!(placed(&a[1]), (Some(true), Some(285 + 675), Some(540)));
        assert_eq!(placed(&a[2]), (Some(false), None, None));
        // The wheel helper scrolls at (500, 400): off the recorded monitor.
        assert_eq!(placed(&a[3]), (Some(false), None, None));
        assert_eq!(placed(&a[4]), (Some(true), Some(285), Some(0)));
        assert_eq!(
            (a[4].params.x_end_video, a[4].params.y_end_video),
            (None, None)
        );
        assert_eq!(placed(&a[5]), (Some(true), Some(285 + 1348), Some(1078)));
        assert_eq!(
            (a[5].params.x_end_video, a[5].params.y_end_video),
            (Some(285 + 675), Some(540))
        );
        assert_eq!(placed(&a[6]), (Some(true), Some(285 + 675), Some(540)));
        // The raw coordinates are kept beside the mapped ones.
        assert_eq!((a[1].params.x, a[1].params.y), (Some(-640), Some(512)));
        // Actions without a pointer position say nothing about it.
        assert_eq!(placed(&a[7]), (None, None, None));
        let line = serde_json::to_string(&a[7]).unwrap();
        assert!(!line.contains("on_screen") && !line.contains("x_video"));
        let line = serde_json::to_string(&a[1]).unwrap();
        assert!(line.contains("\"on_screen\":true,\"x_video\":960,\"y_video\":540"));

        // A geometry that does not say where the image sits in the frame:
        // on or off the monitor is known, the pixel is not.
        let mut s = Stream::new();
        s.push(
            0,
            InputEventKind::DisplayGeometry(Box::new(DisplayGeometry {
                monitor_rect: rect(0, 0, 1024, 768),
                output_width: 1024,
                output_height: 768,
                ..Default::default()
            })),
        );
        s.click(S, 10, 10).click(3 * S, 2000, 10);
        let a = s.reduce();
        assert_eq!(placed(&a[0]), (Some(true), None, None));
        assert_eq!(placed(&a[1]), (Some(false), None, None));
    }

    #[test]
    fn without_geometry_the_pointer_monitor_says_on_or_off() {
        let on = |on_captured| InputEventKind::PointerMonitor {
            on_captured,
            x: 0,
            y: 0,
        };
        let mut s = Stream::new();
        s.click(S, 5, 5);
        s.push(2 * S, on(false));
        s.click(3 * S, 5, 5);
        s.push(4 * S, on(true));
        s.click(5 * S, 5, 5)
            // Where the pointer went during a pause is not recorded.
            .logging(6 * S, false)
            .logging(7 * S, true)
            .click(8 * S, 5, 5);
        let a = s.reduce();
        let got: Vec<_> = a.iter().map(|a| a.params.on_screen).collect();
        assert_eq!(got, [None, Some(false), Some(true), None]);
        assert!(a.iter().all(|a| a.params.x_video.is_none()));
    }

    #[test]
    fn geometry_survives_a_hole_in_the_video_but_not_lost_events() {
        for lost in [false, true] {
            let mut s = Stream::with_clips(&[(0, 10), (20, 60)]);
            s.events_lost = vec![lost];
            s.push(0, geometry());
            s.push(
                S,
                InputEventKind::PointerMonitor {
                    on_captured: true,
                    x: 0,
                    y: 0,
                },
            );
            s.click(2 * S, -640, 512).click(21 * S, -640, 512);
            let a = s.reduce();
            assert_eq!(placed(&a[0]), (Some(true), Some(960), Some(540)));
            if lost {
                // The geometry may have changed in the segments that are
                // gone: nothing is claimed.
                assert_eq!(placed(&a[1]), (None, None, None));
            } else {
                assert_eq!(placed(&a[1]), placed(&a[0]));
            }
        }
    }

    #[test]
    fn blind_hooks_and_a_locked_session_interrupt_what_is_open() {
        let blind = InputEventKind::InputBlind {
            foreground_elevated: Some(true),
        };
        let mut s = Stream::new();
        s.key(S, LSHIFT, true)
            .button(S + 100 * MS, Left, true, 10, 10)
            .push(S + 200 * MS, blind)
            .push(5 * S, InputEventKind::InputRestored)
            .button(5 * S + 100 * MS, Left, false, 10, 10)
            .click(6 * S, 20, 20);
        // Win+L: neither key is seen coming up.
        s.held.clear();
        s.key(8 * S, LWIN, true)
            .key(8 * S + 50 * MS, 0x4C, true)
            .push(8 * S + 100 * MS, InputEventKind::SessionLocked)
            .push(20 * S, InputEventKind::SessionUnlocked);
        s.held.clear();
        s.click(21 * S, 20, 20)
            .tap(22 * S, ENTER)
            .click(23 * S, 1, 1);
        let a = s.reduce();
        assert_eq!(
            kinds(&a),
            ["click", "click", "hotkey", "click", "key_press", "click"]
        );
        assert_eq!(a[0].interrupted, Some("input_blind"));
        assert_eq!(a[0].events, [1, 1]);
        assert_eq!(a[0].modifiers, Some(vec!["shift"]));
        // What was held before the hooks went blind is not trusted after.
        assert_eq!((a[1].interrupted, &a[1].modifiers), (None, &None));
        assert_eq!(a[2].interrupted, Some("session_locked"));
        assert_eq!(a[2].params.keys, Some(vec!["win".to_string(), "l".into()]));
        assert_eq!(a[2].t_end_hns, 8 * S + 50 * MS);
        assert_eq!((a[3].interrupted, &a[3].modifiers), (None, &None));
        assert_eq!(a[5].modifiers, Some(vec![]));
    }

    /// A password field has the focus for longer than a segment. The
    /// mouse is still recorded, and the note at the segment start that
    /// the redaction goes on does not cut a drag in two.
    #[test]
    fn a_redaction_said_again_at_a_segment_start_interrupts_nothing() {
        use crate::redaction::{RedactionReason, RedactionScope};
        let started = |continued| InputEventKind::RedactionStarted {
            reason: RedactionReason::PasswordField,
            scope: RedactionScope::Keys,
            continued,
        };
        let mut s = Stream::new();
        s.push(S, started(false))
            .button(2 * S, Left, true, 10, 10)
            .push(2 * S + 100 * MS, started(true))
            .button(2 * S + 200 * MS, Left, false, 10, 10);
        let a = s.reduce();
        assert_eq!(kinds(&a), ["click"]);
        assert_eq!(a[0].interrupted, None);

        // The real start does interrupt.
        let mut s = Stream::new();
        s.button(2 * S, Left, true, 10, 10)
            .push(2 * S + 100 * MS, started(false))
            .button(2 * S + 200 * MS, Left, false, 10, 10);
        assert_eq!(s.reduce()[0].interrupted, Some("redacted"));
    }

    #[test]
    fn context_events_and_absurd_geometry_never_panic() {
        use crate::model::AudioEndpointState;
        let far = |left, top, width, height| {
            InputEventKind::DisplayGeometry(Box::new(DisplayGeometry {
                monitor_rect: rect(left, top, width, height),
                output_width: u32::MAX,
                output_height: u32::MAX,
                content_rect: rect(i32::MAX, i32::MIN, u32::MAX, u32::MAX),
                ..Default::default()
            }))
        };
        let button = |x, y, down| InputEventKind::MouseButton {
            x,
            y,
            button: Left,
            down,
            injected: true,
        };
        let geometries = [
            far(i32::MIN, i32::MIN, u32::MAX, u32::MAX),
            far(i32::MAX, i32::MAX, u32::MAX, u32::MAX),
            far(0, 0, 0, 0),
            far(-1, -1, 1, u32::MAX),
            InputEventKind::DisplayGeometry(Box::default()),
        ];
        for g in geometries {
            let mut events = vec![(0, g)];
            for (n, (x, y)) in [
                (i32::MIN, i32::MIN),
                (i32::MAX, i32::MAX),
                (0, 0),
                (-1, i32::MAX),
            ]
            .into_iter()
            .enumerate()
            {
                let t = 10 + n as i64 * 10;
                events.push((t, button(x, y, true)));
                events.push((t + 1, InputEventKind::MouseMove { x: y, y: x }));
                events.push((t + 2, button(y, x, false)));
            }
            let (out, _) = reduce_raw(&events);
            assert_eq!(out.len(), 4);
            assert!(out.iter().all(|a| a.injected == Injected::All));
        }
        // Every context kind, at both ends of the clock, around a press.
        let context = [
            InputEventKind::SessionLocked,
            InputEventKind::SessionUnlocked,
            InputEventKind::InputBlind {
                foreground_elevated: None,
            },
            InputEventKind::InputRestored,
            InputEventKind::PointerMonitor {
                on_captured: false,
                x: i32::MIN,
                y: i32::MAX,
            },
            InputEventKind::AudioEndpoint {
                state: AudioEndpointState::Lost,
                device: None,
                format: None,
            },
            InputEventKind::VideoGap {
                start_hns: i64::MIN,
                duration_hns: i64::MAX,
                dropped_frames: u32::MAX,
            },
            InputEventKind::Unknown,
        ];
        for kind in context {
            for (first, second) in [(i64::MIN, i64::MAX), (i64::MAX, i64::MIN)] {
                let events = [
                    (first, button(1, 1, true)),
                    (second, kind.clone()),
                    (second, button(1, 1, false)),
                    (first, kind.clone()),
                ];
                let (out, _) = reduce_raw(&events);
                assert!(!out.is_empty(), "{kind:?}");
            }
        }
    }
}
