//! What one segment's events file says, reduced to numbers and spans.
//!
//! Computed once per verified upload from the events file and stored in
//! `segment_facts`. Pure: the same file gives the same facts. Nothing
//! here decides anything; the rules in [`super::rules`] read these.

use super::intervals::Spans;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// Bump when the meaning of a stored fact changes: facts of an older
/// version are computed again.
pub const FACTS_VERSION: i32 = 1;

/// Input events closer together than this (100 ns units) are one stretch
/// of activity.
pub const ACTIVITY_MERGE_HNS: i64 = 10_000_000;
/// Most activity spans kept per segment. Past it, nearby spans are
/// merged with a wider and wider gap.
pub const MAX_ACTIVITY_SPANS: usize = 256;
/// Most state changes (lock, input logging, foreground application)
/// kept per segment.
pub const MAX_MARKS: usize = 512;
/// Longest application name kept.
pub const MAX_APP_CHARS: usize = 128;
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
#[serde(default)]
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
    /// Stretches with buttons, wheel steps or keys.
    pub pressing: Vec<[i64; 2]>,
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
    button: Option<serde_json::Value>,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    app: Option<String>,
}

fn merged(points: &[i64]) -> Vec<[i64; 2]> {
    let mut gap = ACTIVITY_MERGE_HNS;
    loop {
        let mut out: Vec<[i64; 2]> = Vec::new();
        for &t in points {
            match out.last_mut() {
                Some(last) if t - last[1] <= gap => last[1] = last[1].max(t),
                _ => out.push([t, t]),
            }
        }
        if out.len() <= MAX_ACTIVITY_SPANS {
            return out;
        }
        gap *= 2;
    }
}

/// The facts of one events file. `start_hns` and `duration_hns` are the
/// segment's verified span on the session clock.
pub fn from_events(data: &[u8], start_hns: i64, duration_hns: i64) -> Facts {
    let mut f = Facts {
        measured: true,
        ..Facts::default()
    };
    let end = start_hns.saturating_add(duration_hns);
    let (mut any, mut discrete): (Vec<i64>, Vec<i64>) = (Vec::new(), Vec::new());
    let mut held: HashSet<String> = HashSet::new();
    let mut last_t: Option<i64> = None;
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
        let in_range = t >= start_hns - RANGE_TOLERANCE_HNS && t <= end + RANGE_TOLERANCE_HNS;
        let mark = |f: &mut Facts, k: MarkKind, app: Option<String>| {
            if f.marks.len() < MAX_MARKS {
                f.marks.push(Mark { t, k, app });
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
                }
                let id = match ev.kind.as_str() {
                    "key" => format!("k{}", ev.vk.unwrap_or(0)),
                    "mouse_button" => format!("b{}", ev.button.unwrap_or_default()),
                    _ => continue,
                };
                match ev.down {
                    Some(true) => {
                        if held.insert(id) {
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
                    .take(MAX_APP_CHARS)
                    .collect();
                // Title changes repeat the application; keep changes only.
                let same = f
                    .marks
                    .iter()
                    .rev()
                    .find(|m| m.k == MarkKind::Focus)
                    .is_some_and(|m| m.app.as_deref() == Some(app.as_str()));
                if !same {
                    mark(&mut f, MarkKind::Focus, Some(app));
                }
            }
            _ => {}
        }
    }
    any.sort_unstable();
    discrete.sort_unstable();
    f.active = merged(&any);
    f.pressing = merged(&discrete);
    f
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
        assert_eq!((f.unreadable, f.out_of_range, f.backwards), (1, 1, 0));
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
