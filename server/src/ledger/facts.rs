//! What one segment's events file says, reduced to numbers and spans.
//!
//! Computed once per verified upload from the events file and stored in
//! `segment_facts`. Pure: the same file gives the same facts. Nothing
//! here decides anything; the rules in [`super::rules`] read these.
//!
//! The events file is written by the recorder, so its content is
//! whatever the device chose to send. Whatever it holds, the facts of
//! one segment never serialize to more than [`MAX_FACTS_BYTES`]: counts
//! are capped, application names are stored once each, and a file with
//! more state changes than fit is not measured at all rather than
//! measured in part. The table refuses a larger row as well.

use super::intervals::Spans;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// Bump when the meaning of a stored fact changes. Facts of an older
/// version are computed again while their events file is stored; where
/// it is gone they are kept and read as they are, so a reader of this
/// version must keep understanding every earlier one.
///
/// - 1: the first.
/// - 2: adds `genuine` (stretches of input without the injected flag).
pub const FACTS_VERSION: i32 = 2;

/// The most one segment's facts take, serialized.
pub const MAX_FACTS_BYTES: usize = 16 * 1024;
/// Input events closer together than this (100 ns units) are one stretch
/// of activity.
pub const ACTIVITY_MERGE_HNS: i64 = 10_000_000;
/// Most activity spans kept per segment and list. Past it, nearby spans
/// are merged with a wider and wider gap.
pub const MAX_ACTIVITY_SPANS: usize = 96;
/// Most state changes (lock, input logging, foreground application)
/// kept per segment. A file with more is not measured.
pub const MAX_MARKS: usize = 128;
/// Most different application names per segment, their longest and
/// their summed length in bytes. A file with more is not measured.
pub const MAX_APPS: usize = 32;
pub const MAX_APP_CHARS: usize = 128;
pub const MAX_APP_BYTES: usize = 2048;
/// An event may sit this far outside its segment's time span before it
/// counts as out of range.
pub const RANGE_TOLERANCE_HNS: i64 = 10_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MarkKind {
    Locked,
    Unlocked,
    /// Input logging paused by the user.
    InputOff,
    InputOn,
    /// The hooks receive nothing (an elevated window in front).
    Blind,
    Restored,
    /// The foreground application changed to `app`.
    Focus,
}

/// A state change at session time `t`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mark {
    pub t: i64,
    pub k: MarkKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(from = "Wire", into = "Wire")]
pub struct Facts {
    /// False when the events file could not be read; `why_not` says why
    /// and every other field is empty.
    pub measured: bool,
    pub why_not: Option<String>,
    /// Mouse moves, buttons, wheel steps and keys.
    pub inputs: u64,
    pub moves: u64,
    /// Buttons, wheel steps and keys: the events that can carry the
    /// `injected` flag.
    pub discrete: u64,
    pub injected: u64,
    /// Stretches with any input.
    pub active: Vec<[i64; 2]>,
    /// The widest gap inside one of those stretches.
    pub active_gap: i64,
    /// Stretches with buttons, wheel steps or keys.
    pub pressing: Vec<[i64; 2]>,
    /// Stretches with buttons, wheel steps or keys that do not carry the
    /// `injected` flag: the input that shows a person was there, and so
    /// the only input that can end a lock, a pause or a blind stretch
    /// whose own closing event never came. Mouse moves carry no flag
    /// either way and are not in it. `None`: facts of version 1, which
    /// did not keep this.
    pub genuine: Option<Vec<[i64; 2]>>,
    /// The widest gap inside one of the `genuine` stretches.
    pub genuine_gap: i64,
    /// Presses: a key or button going down that was not already down
    /// (so keyboard auto-repeat is one press).
    pub presses: u64,
    pub press_first: Option<i64>,
    pub press_last: Option<i64>,
    /// The gaps between successive presses, in seconds: how many, their
    /// sum and the sum of their squares.
    pub gap_n: u64,
    pub gap_sum: f64,
    pub gap_sumsq: f64,
    pub marks: Vec<Mark>,
    pub marks_dropped: u64,
    /// Events timed outside the segment, and events timed before the one
    /// above them.
    pub out_of_range: u64,
    pub backwards: u64,
    /// Lines that are not events.
    pub unreadable: u64,
}

impl Facts {
    pub fn not_measured(why: &str) -> Self {
        Self {
            why_not: Some(why.to_owned()),
            ..Self::default()
        }
    }
}

#[derive(Deserialize)]
struct Line {
    t_hns: i64,
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    injected: bool,
    #[serde(default)]
    down: Option<bool>,
    #[serde(default)]
    vk: Option<u32>,
    #[serde(default)]
    button: Option<Button>,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    app: Option<String>,
}

/// A mouse button as the recorder writes it: a name. A number is read
/// too, and anything else is one button of its own.
#[derive(Deserialize)]
#[serde(untagged)]
enum Button {
    Name(String),
    Number(u64),
    Other(serde::de::IgnoredAny),
}

impl Button {
    fn id(&self) -> String {
        match self {
            // Names are a small closed set; a long one is cut.
            Self::Name(n) => format!("b{}", n.chars().take(16).collect::<String>()),
            Self::Number(n) => format!("b#{n}"),
            Self::Other(_) => "b?".to_owned(),
        }
    }
}

/// The stored form: application names once each, state changes as
/// `[time, kind, index of the name]`.
#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
struct Wire {
    measured: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    why_not: Option<String>,
    inputs: u64,
    moves: u64,
    discrete: u64,
    injected: u64,
    active: Vec<[i64; 2]>,
    active_gap: i64,
    pressing: Vec<[i64; 2]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    genuine: Option<Vec<[i64; 2]>>,
    #[serde(skip_serializing_if = "is_zero")]
    genuine_gap: i64,
    presses: u64,
    press_first: Option<i64>,
    press_last: Option<i64>,
    gap_n: u64,
    gap_sum: f64,
    gap_sumsq: f64,
    apps: Vec<String>,
    marks: Vec<(i64, MarkKind, Option<u16>)>,
    marks_dropped: u64,
    out_of_range: u64,
    backwards: u64,
    unreadable: u64,
}

impl From<Facts> for Wire {
    fn from(f: Facts) -> Self {
        let mut apps: Vec<String> = Vec::new();
        let marks = f
            .marks
            .into_iter()
            .map(|m| {
                let i = m.app.map(|name| {
                    apps.iter().position(|a| *a == name).unwrap_or_else(|| {
                        apps.push(name);
                        apps.len() - 1
                    }) as u16
                });
                (m.t, m.k, i)
            })
            .collect();
        Self {
            measured: f.measured,
            why_not: f.why_not,
            inputs: f.inputs,
            moves: f.moves,
            discrete: f.discrete,
            injected: f.injected,
            active: f.active,
            active_gap: f.active_gap,
            pressing: f.pressing,
            genuine: f.genuine,
            genuine_gap: f.genuine_gap,
            presses: f.presses,
            press_first: f.press_first,
            press_last: f.press_last,
            gap_n: f.gap_n,
            gap_sum: f.gap_sum,
            gap_sumsq: f.gap_sumsq,
            apps,
            marks,
            marks_dropped: f.marks_dropped,
            out_of_range: f.out_of_range,
            backwards: f.backwards,
            unreadable: f.unreadable,
        }
    }
}

impl From<Wire> for Facts {
    fn from(w: Wire) -> Self {
        let apps = w.apps;
        Self {
            measured: w.measured,
            why_not: w.why_not,
            inputs: w.inputs,
            moves: w.moves,
            discrete: w.discrete,
            injected: w.injected,
            active: w.active,
            active_gap: w.active_gap,
            pressing: w.pressing,
            genuine: w.genuine,
            genuine_gap: w.genuine_gap,
            presses: w.presses,
            press_first: w.press_first,
            press_last: w.press_last,
            gap_n: w.gap_n,
            gap_sum: w.gap_sum,
            gap_sumsq: w.gap_sumsq,
            marks: w
                .marks
                .into_iter()
                .map(|(t, k, i)| Mark {
                    t,
                    k,
                    app: i.map(|i| apps.get(i as usize).cloned().unwrap_or_default()),
                })
                .collect(),
            marks_dropped: w.marks_dropped,
            out_of_range: w.out_of_range,
            backwards: w.backwards,
            unreadable: w.unreadable,
        }
    }
}

fn is_zero(n: &i64) -> bool {
    *n == 0
}

/// Points merged into at most `max` stretches; the second value is the
/// widest gap that was merged across.
fn merged(points: &[i64], max: usize) -> (Vec<[i64; 2]>, i64) {
    let mut gap = ACTIVITY_MERGE_HNS;
    loop {
        let mut out: Vec<[i64; 2]> = Vec::new();
        for &t in points {
            match out.last_mut() {
                Some(last) if t - last[1] <= gap => last[1] = last[1].max(t),
                _ => out.push([t, t]),
            }
        }
        if out.len() <= max.max(1) {
            return (out, gap);
        }
        gap = gap.saturating_mul(2);
    }
}

/// The facts of one events file. `start_hns` and `duration_hns` are the
/// segment's verified span on the session clock.
pub fn from_events(data: &[u8], start_hns: i64, duration_hns: i64) -> Facts {
    let mut f = Facts {
        measured: true,
        ..Facts::default()
    };
    let end = start_hns.saturating_add(duration_hns.max(0));
    let (mut any, mut discrete): (Vec<i64>, Vec<i64>) = (Vec::new(), Vec::new());
    let mut genuine: Vec<i64> = Vec::new();
    let mut held: HashSet<String> = HashSet::new();
    let mut last_t: Option<i64> = None;
    let mut apps: Vec<String> = Vec::new();
    let mut app_bytes = 0usize;
    let mut last_app: Option<usize> = None;
    for line in data.split(|&b| b == b'\n') {
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let Ok(ev) = serde_json::from_slice::<Line>(line) else {
            f.unreadable += 1;
            continue;
        };
        let t = ev.t_hns;
        if last_t.is_some_and(|l| t < l) {
            f.backwards += 1;
        }
        last_t = Some(last_t.map_or(t, |l| l.max(t)));
        let in_range = t >= start_hns.saturating_sub(RANGE_TOLERANCE_HNS)
            && t <= end.saturating_add(RANGE_TOLERANCE_HNS);
        // A state change is kept at a time inside its segment.
        let mark = |f: &mut Facts, k: MarkKind, app: Option<String>| {
            if !in_range {
                f.out_of_range += 1;
            }
            if f.marks.len() < MAX_MARKS {
                f.marks.push(Mark {
                    t: t.clamp(start_hns, end),
                    k,
                    app,
                });
            } else {
                f.marks_dropped += 1;
            }
        };
        match ev.kind.as_str() {
            "mouse_move" | "mouse_button" | "mouse_wheel" | "key" => {
                if !in_range {
                    f.out_of_range += 1;
                    continue;
                }
                f.inputs += 1;
                any.push(t);
                if ev.kind == "mouse_move" {
                    f.moves += 1;
                    continue;
                }
                f.discrete += 1;
                discrete.push(t);
                if ev.injected {
                    f.injected += 1;
                } else {
                    genuine.push(t);
                }
                let id = match (ev.kind.as_str(), &ev.button) {
                    ("key", _) => format!("k{}", ev.vk.unwrap_or(0)),
                    ("mouse_button", Some(b)) => b.id(),
                    ("mouse_button", None) => "b".to_owned(),
                    _ => continue,
                };
                match ev.down {
                    Some(true) => {
                        // A device that never lets go of anything cannot
                        // grow this set without end.
                        if held.len() < 1024 && held.insert(id) {
                            if let Some(prev) = f.press_last {
                                let gap = (t - prev).max(0) as f64 / 1e7;
                                f.gap_n += 1;
                                f.gap_sum += gap;
                                f.gap_sumsq += gap * gap;
                            }
                            f.presses += 1;
                            f.press_first.get_or_insert(t);
                            f.press_last = Some(t);
                        }
                    }
                    _ => {
                        held.remove(&id);
                    }
                }
            }
            "session_locked" => mark(&mut f, MarkKind::Locked, None),
            "session_unlocked" => mark(&mut f, MarkKind::Unlocked, None),
            "input_blind" => mark(&mut f, MarkKind::Blind, None),
            "input_restored" => mark(&mut f, MarkKind::Restored, None),
            "input_logging" => {
                let k = if ev.enabled == Some(false) {
                    MarkKind::InputOff
                } else {
                    MarkKind::InputOn
                };
                mark(&mut f, k, None);
            }
            "focus_change" => {
                let app: String = ev
                    .app
                    .unwrap_or_default()
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(MAX_APP_CHARS)
                    .collect();
                let i = match apps.iter().position(|a| *a == app) {
                    Some(i) => i,
                    None if apps.len() < MAX_APPS && app_bytes + app.len() <= MAX_APP_BYTES => {
                        app_bytes += app.len();
                        apps.push(app.clone());
                        apps.len() - 1
                    }
                    None => {
                        // More names than are kept: which application
                        // was in front can no longer be said.
                        f.marks_dropped += 1;
                        continue;
                    }
                };
                // Title changes repeat the application; keep changes only.
                if last_app != Some(i) {
                    last_app = Some(i);
                    mark(&mut f, MarkKind::Focus, Some(app));
                }
            }
            _ => {}
        }
    }
    if f.marks_dropped > 0 {
        // Measured in part would be measured wrong: a dropped unlock or
        // application change leaves the state before it standing.
        return Facts {
            marks_dropped: f.marks_dropped,
            unreadable: f.unreadable,
            ..Facts::not_measured("too_many_state_changes")
        };
    }
    any.sort_unstable();
    discrete.sort_unstable();
    genuine.sort_unstable();
    let mut max = MAX_ACTIVITY_SPANS;
    loop {
        (f.active, f.active_gap) = merged(&any, max);
        f.pressing = merged(&discrete, max).0;
        let (g, gap) = merged(&genuine, max);
        f.genuine = Some(g);
        f.genuine_gap = if genuine.is_empty() { 0 } else { gap };
        if serialized_len(&f) <= MAX_FACTS_BYTES {
            return f;
        }
        if max == 1 {
            // Cannot happen with the caps above; if it does, say so
            // rather than store something oversized.
            return Facts::not_measured("facts_too_large");
        }
        max /= 2;
    }
}

/// How many bytes the facts take as stored.
pub fn serialized_len(f: &Facts) -> usize {
    serde_json::to_vec(f).map_or(usize::MAX, |v| v.len())
}

/// Activity spans as a set, each widened to at least one unit.
pub fn spans_of(v: &[[i64; 2]]) -> Spans {
    Spans::from_iter_unsorted(v.iter().map(|s| (s[0], s[1].max(s[0] + 1))))
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: i64 = 10_000_000;

    fn key(t: i64, vk: u32, down: bool, injected: bool) -> String {
        let inj = if injected { ",\"injected\":true" } else { "" };
        format!("{{\"t_hns\":{t},\"type\":\"key\",\"vk\":{vk},\"scan\":1,\"down\":{down},\"modifiers\":{{}}{inj}}}\n")
    }

    fn focus(t: i64, app: &str) -> String {
        format!(
            "{{\"t_hns\":{t},\"type\":\"focus_change\",\"app\":{},\"title\":\"\",\"pid\":1}}\n",
            serde_json::to_string(app).unwrap()
        )
    }

    /// The largest facts an events file can produce: every cap reached
    /// at once, with numbers as long as they get.
    fn fullest() -> (String, Facts) {
        let start = i64::MAX / 4;
        let dur = 60 * S;
        let mut d = String::new();
        // As many distinct names as are kept, together as long as they
        // may be, in characters that take the most bytes.
        let each = MAX_APP_BYTES / MAX_APPS;
        let names: Vec<String> = (0..MAX_APPS)
            .map(|i| format!("{}{i:04}", "\u{10FFFF}".repeat((each - 4) / 4)))
            .collect();
        assert!(names.iter().map(String::len).sum::<usize>() <= MAX_APP_BYTES);
        for i in 0..MAX_MARKS {
            d += &focus(start + i as i64, &names[i % names.len()]);
        }
        // Input spread so that no two events merge into one span.
        for i in 0..400i64 {
            d += &key(start + i * (dur / 400), 65, true, true);
            d += &key(start + i * (dur / 400) + 1, 65, false, true);
        }
        let f = from_events(d.as_bytes(), start, dur);
        (d, f)
    }

    #[test]
    fn the_fullest_facts_stay_under_the_size_cap() {
        let (_, f) = fullest();
        assert!(f.measured, "{:?}", f.why_not);
        assert_eq!(f.marks.len(), MAX_MARKS);
        let len = serialized_len(&f);
        assert!(len <= MAX_FACTS_BYTES, "{len}");
        // And they survive the round trip through the stored form.
        let back: Facts = serde_json::from_slice(&serde_json::to_vec(&f).unwrap()).unwrap();
        assert_eq!(back.marks, f.marks);
        assert_eq!(back.active, f.active);
    }

    /// What one device can put into an events file to make its facts
    /// large: hundreds of long, distinct application names, thousands of
    /// state changes, input at every instant. None of it gets past the
    /// cap; where the caps bite, the segment counts as not measured
    /// rather than as measured wrong.
    #[test]
    fn a_hostile_events_file_cannot_make_large_facts() {
        let start = 0;
        let dur = 60 * S;
        let long = "x".repeat(10_000);
        let cases: Vec<(&str, String)> = vec![
            (
                "many long distinct names",
                (0..600).map(|i| focus(i, &format!("{i}{long}"))).collect(),
            ),
            (
                "many short distinct names",
                (0..5000).map(|i| focus(i, &format!("a{i}"))).collect(),
            ),
            (
                "two names in turn",
                (0..5000)
                    .map(|i| focus(i, if i % 2 == 0 { "a.exe" } else { "b.exe" }))
                    .collect(),
            ),
            (
                "locks without end",
                (0..5000)
                    .map(|i| format!("{{\"t_hns\":{i},\"type\":\"session_locked\"}}\n"))
                    .collect(),
            ),
            (
                "input everywhere",
                (0..20_000i64)
                    .map(|i| key(i * (dur / 20_000), (i % 250) as u32, i % 2 == 0, true))
                    .collect(),
            ),
            (
                "extreme times",
                [i64::MIN, i64::MAX, -1, 0, i64::MAX - 1]
                    .iter()
                    .cycle()
                    .take(3000)
                    .map(|t| {
                        format!("{{\"t_hns\":{t},\"type\":\"input_blind\"}}\n")
                            + &key(*t, 1, true, false)
                    })
                    .collect(),
            ),
            (
                "control characters and quotes in names",
                (0..200)
                    .map(|i| focus(i, &format!("\u{1}\"\\\u{7f}{i}")))
                    .collect(),
            ),
        ];
        for (what, data) in cases {
            for (start, dur) in [(start, dur), (i64::MAX - 5, 60 * S), (0, 0)] {
                let f = from_events(data.as_bytes(), start, dur);
                let len = serialized_len(&f);
                assert!(len <= MAX_FACTS_BYTES, "{what}: {len} bytes");
                assert!(f.marks.len() <= MAX_MARKS, "{what}");
                assert!(f.active.len() <= MAX_ACTIVITY_SPANS, "{what}");
                let end = start.saturating_add(dur);
                assert!(
                    f.marks.iter().all(|m| m.t >= start && m.t <= end),
                    "{what}: a mark outside its segment"
                );
            }
        }
        // More names or state changes than are kept: not measured.
        let many: String = (0..600).map(|i| focus(i, &format!("{i}{long}"))).collect();
        let f = from_events(many.as_bytes(), 0, dur);
        assert!(!f.measured);
        assert_eq!(f.why_not.as_deref(), Some("too_many_state_changes"));
        assert!(f.marks.is_empty());
    }

    /// A mouse button may be named, numbered, or something this version
    /// does not know; none of these makes the line unreadable.
    #[test]
    fn a_mouse_button_is_read_whatever_its_form() {
        let d = concat!(
            "{\"t_hns\":1,\"type\":\"mouse_button\",\"button\":\"left\",\"down\":true,\"x\":1,\"y\":1}\n",
            "{\"t_hns\":2,\"type\":\"mouse_button\",\"button\":4,\"down\":true,\"x\":1,\"y\":1}\n",
            "{\"t_hns\":3,\"type\":\"mouse_button\",\"button\":{\"x\":1},\"down\":true,\"x\":1,\"y\":1}\n",
            "{\"t_hns\":4,\"type\":\"mouse_button\",\"down\":true,\"x\":1,\"y\":1}\n",
            "{\"t_hns\":5,\"type\":\"mouse_button\",\"button\":\"left\",\"down\":true,\"x\":1,\"y\":1}\n",
        );
        let f = from_events(d.as_bytes(), 0, S);
        assert_eq!(f.unreadable, 0);
        assert_eq!(f.discrete, 5);
        // Four different buttons went down; the fifth line repeats one
        // that is still held.
        assert_eq!(f.presses, 4);
    }

    #[test]
    fn counts_spans_and_press_gaps() {
        let mut d = String::new();
        d += &format!(
            "{{\"t_hns\":{},\"type\":\"mouse_move\",\"x\":1,\"y\":2}}\n",
            S / 2
        );
        d += &key(S, 65, true, false);
        d += &key(S + S / 10, 65, false, false);
        d += &key(3 * S, 66, true, true);
        // Auto-repeat: the key is already down.
        d += &key(3 * S + S / 20, 66, true, true);
        d += &key(4 * S, 66, false, true);
        d += "not json\n";
        d += &format!("{{\"t_hns\":{},\"type\":\"key\",\"vk\":1,\"scan\":1,\"down\":true,\"modifiers\":{{}}}}\n", 90 * S);
        let f = from_events(d.as_bytes(), 0, 4 * S);
        assert!(f.measured);
        assert_eq!((f.inputs, f.moves, f.discrete, f.injected), (6, 1, 5, 3));
        assert_eq!(f.presses, 2);
        assert_eq!(f.gap_n, 1);
        assert!((f.gap_sum - 2.0).abs() < 1e-9);
        assert_eq!((f.press_first, f.press_last), (Some(S), Some(3 * S)));
        assert_eq!(f.active, vec![[S / 2, S + S / 10], [3 * S, 4 * S]]);
        assert_eq!(f.pressing, vec![[S, S + S / 10], [3 * S, 4 * S]]);
        // Injected keys and the mouse move are not a person's input.
        assert_eq!(f.genuine, Some(vec![[S, S + S / 10]]));
        assert_eq!((f.unreadable, f.out_of_range, f.backwards), (1, 1, 0));
        let back: Facts = serde_json::from_slice(&serde_json::to_vec(&f).unwrap()).unwrap();
        assert_eq!(back, f);
        // Facts stored by version 1 have no `genuine`, and read as such.
        let mut v1 = serde_json::to_value(&f).unwrap();
        v1.as_object_mut().unwrap().remove("genuine");
        v1.as_object_mut().unwrap().remove("genuine_gap");
        let old: Facts = serde_json::from_value(v1).unwrap();
        assert_eq!(old.genuine, None);
    }

    #[test]
    fn marks_keep_state_changes_and_application_changes_only() {
        let d = concat!(
            "{\"t_hns\":1,\"type\":\"focus_change\",\"app\":\"a.exe\",\"title\":\"x\",\"pid\":1}\n",
            "{\"t_hns\":2,\"type\":\"focus_change\",\"app\":\"a.exe\",\"title\":\"y\",\"pid\":1}\n",
            "{\"t_hns\":3,\"type\":\"session_locked\"}\n",
            "{\"t_hns\":4,\"type\":\"session_unlocked\"}\n",
            "{\"t_hns\":5,\"type\":\"input_logging\",\"enabled\":false}\n",
            "{\"t_hns\":6,\"type\":\"some_future_kind\"}\n",
            "{\"t_hns\":2,\"type\":\"focus_change\",\"app\":\"b.exe\",\"title\":\"\",\"pid\":2}\n"
        );
        let f = from_events(d.as_bytes(), 0, S);
        let kinds: Vec<MarkKind> = f.marks.iter().map(|m| m.k).collect();
        assert_eq!(
            kinds,
            vec![
                MarkKind::Focus,
                MarkKind::Locked,
                MarkKind::Unlocked,
                MarkKind::InputOff,
                MarkKind::Focus
            ]
        );
        assert_eq!(f.backwards, 1);
        assert_eq!(f.marks[4].app.as_deref(), Some("b.exe"));
    }

    #[test]
    fn many_separate_inputs_still_fit_the_span_cap() {
        let mut d = String::new();
        for i in 0..2000 {
            d += &format!(
                "{{\"t_hns\":{},\"type\":\"mouse_move\",\"x\":1,\"y\":2}}\n",
                i * 3 * S
            );
        }
        let f = from_events(d.as_bytes(), 0, 6000 * S);
        assert_eq!(f.inputs, 2000);
        assert!(f.active.len() <= MAX_ACTIVITY_SPANS);
        assert_eq!(f.active[0][0], 0);
        assert_eq!(f.active.last().unwrap()[1], 1999 * 3 * S);
    }

    #[test]
    fn facts_survive_a_round_trip_through_json() {
        let f = from_events(key(S, 1, true, true).as_bytes(), 0, 2 * S);
        let back: Facts = serde_json::from_value(serde_json::to_value(&f).unwrap()).unwrap();
        assert_eq!(back, f);
    }
}
