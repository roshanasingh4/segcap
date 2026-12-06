//! The rules that turn a session's facts into accepted and rejected
//! time. Pure: the same input gives the same assessment, whichever
//! instance runs it and however often. `docs/ledger.md` defines every
//! rule in words; this file is the definition in code.

use super::facts::{spans_of, Facts, MarkKind};
use super::intervals::Spans;
use crate::remote_config::AppPolicy;
use chrono::{DateTime, Utc};
use segcap_core::model::HNS_PER_SEC;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use uuid::Uuid;

/// The version of the rules below. Bump it with any change to what they
/// accept: every session is then assessed again, and where the result
/// differs a new ledger entry says so under the new version.
pub const RULE_VERSION: i32 = 1;

/// Most spans kept per signal for display.
pub const MAX_SIGNAL_SPANS: usize = 200;

pub const REPLAYED: &str = "replayed";
pub const CLOCK_OVERLAP: &str = "clock_overlap";
pub const WALL_CLOCK: &str = "wall_clock";
pub const OVERLAP: &str = "overlap";
pub const NOT_MEASURED: &str = "not_measured";
pub const LOCKED: &str = "locked";
pub const INPUT_OFF: &str = "input_off";
pub const BLOCKED_APP: &str = "blocked_app";
pub const INJECTED: &str = "injected";
pub const SCRIPTED: &str = "scripted";
pub const IDLE: &str = "idle";
/// Evidence only: never rejects time.
pub const POINTER_ONLY: &str = "pointer_only";
/// Evidence only.
pub const CLOCK_ANOMALIES: &str = "clock_anomalies";

/// Every reason time can be rejected for, in the order the rules claim
/// it: a stretch that two rules would reject is counted under the first.
pub const REASONS: [&str; 11] = [
    REPLAYED,
    CLOCK_OVERLAP,
    WALL_CLOCK,
    OVERLAP,
    NOT_MEASURED,
    LOCKED,
    INPUT_OFF,
    BLOCKED_APP,
    INJECTED,
    SCRIPTED,
    IDLE,
];

/// Every signal kind: the reasons, then the two that are evidence only.
pub const SIGNAL_KINDS: [&str; 13] = [
    REPLAYED,
    CLOCK_OVERLAP,
    WALL_CLOCK,
    OVERLAP,
    NOT_MEASURED,
    LOCKED,
    INPUT_OFF,
    BLOCKED_APP,
    INJECTED,
    SCRIPTED,
    IDLE,
    POINTER_ONLY,
    CLOCK_ANOMALIES,
];

/// The thresholds (`SEGCAP_LEDGER_*`, see `docs/ledger.md`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Rules {
    /// Time without any input is accepted up to this long; the rest of
    /// the stretch is idle.
    pub idle_secs: u64,
    /// Injected and scripted input are judged over windows this long.
    pub window_secs: u64,
    /// A window is injected when it holds at least this many injected
    /// events and they are at least `injected_share` of its buttons,
    /// wheel steps and keys.
    pub injected_min_events: u64,
    pub injected_share: f64,
    /// A window is scripted when it holds at least this many gaps
    /// between presses and their coefficient of variation (standard
    /// deviation over mean) is below `scripted_cv`.
    pub scripted_min_gaps: u64,
    pub scripted_cv: f64,
    /// Evidence only: pointer movement without a single press for this
    /// long.
    pub pointer_only_secs: u64,
    /// A segment may end this long after the moment it was uploaded
    /// before the wall-clock rule rejects it.
    pub wall_clock_slack_secs: u64,
    /// Two sessions of one device may overlap by this much.
    pub overlap_slack_secs: u64,
    /// Accept time for which input was not logged.
    pub accept_without_input: bool,
}

impl Default for Rules {
    fn default() -> Self {
        Self {
            idle_secs: 120,
            window_secs: 60,
            injected_min_events: 5,
            injected_share: 0.5,
            scripted_min_gaps: 20,
            scripted_cv: 0.05,
            pointer_only_secs: 600,
            wall_clock_slack_secs: 120,
            overlap_slack_secs: 2,
            accept_without_input: false,
        }
    }
}

impl Rules {
    /// Names the rule version and these thresholds. Stored with every
    /// assessment; a session whose key differs is assessed again.
    pub fn key(&self) -> String {
        let json = serde_json::to_vec(self).expect("rules serialize");
        format!(
            "{RULE_VERSION}:{}",
            &hex::encode(Sha256::digest(json))[..12]
        )
    }
}

/// One final, verified segment.
#[derive(Debug, Clone)]
pub struct SegIn {
    pub idx: i32,
    pub start: i64,
    pub dur: i64,
    pub uploaded_at: Option<DateTime<Utc>>,
    pub events_status: Option<String>,
    pub facts: Facts,
    /// An earlier upload with the same bytes: `(session, index)`.
    pub replay_of: Option<(Uuid, i32)>,
}

/// The wall-clock span of another session of the same device that was
/// registered earlier.
#[derive(Debug, Clone)]
pub struct Earlier {
    pub session: Uuid,
    pub wall_start: DateTime<Utc>,
    pub wall_end: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct SessionIn {
    pub started_at: DateTime<Utc>,
    /// Whether the session logs input at all (`meta.input_events`).
    pub logs_input: bool,
    /// In index order.
    pub segs: Vec<SegIn>,
    pub earlier: Vec<Earlier>,
    /// The application policy in force when the session was registered.
    pub apps: AppPolicy,
}

/// One signal: what was seen, with numbers. `rejects` says whether time
/// was rejected for it (`hns` of it); otherwise it is evidence only.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Signal {
    pub kind: String,
    pub rejects: bool,
    pub hns: i64,
    /// Session-clock spans `[start, end)`, the longest
    /// [`MAX_SIGNAL_SPANS`] if there are more.
    pub spans: Vec<[i64; 2]>,
    pub spans_truncated: bool,
    pub evidence: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Assessment {
    pub accepted_hns: i64,
    /// Reason to time; only reasons with time.
    pub rejected: BTreeMap<String, i64>,
    pub signals: Vec<Signal>,
    pub wall_start: Option<DateTime<Utc>>,
    pub wall_end: Option<DateTime<Utc>>,
}

impl Assessment {
    pub fn rejected_hns(&self) -> i64 {
        self.rejected.values().sum()
    }
}

fn wall(started_at: DateTime<Utc>, hns: i64) -> DateTime<Utc> {
    started_at + chrono::Duration::microseconds(hns / 10)
}

/// The wall-clock span the segments cover, by the session's own clock.
pub fn wall_span(
    started_at: DateTime<Utc>,
    segs: &[SegIn],
) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
    let from = segs.iter().map(|g| g.start).min()?;
    let to = segs
        .iter()
        .map(|g| g.start.saturating_add(g.dur.max(0)))
        .max()?;
    Some((wall(started_at, from), wall(started_at, to)))
}

fn hns_between(from: DateTime<Utc>, to: DateTime<Utc>) -> i64 {
    (to - from)
        .num_microseconds()
        .unwrap_or(i64::MAX / 10)
        .saturating_mul(10)
}

fn secs(hns: i64) -> f64 {
    (hns as f64 / HNS_PER_SEC as f64 * 1000.0).round() / 1000.0
}

/// Stretches without activity longer than `allow`, past the first
/// `allow` of each. `known` is where activity or something else known
/// happened; `from..to` bounds the session.
fn quiet_beyond(known: &Spans, from: i64, to: i64, allow: i64) -> Spans {
    let gaps = Spans::one(from, to).minus(known);
    Spans::from_iter_unsorted(
        gaps.as_slice()
            .iter()
            .filter(|(a, b)| b - a > allow)
            .map(|&(a, b)| (a + allow, b)),
    )
}

#[derive(Default)]
struct Window {
    spans: Vec<(i64, i64)>,
    discrete: u64,
    injected: u64,
    gap_n: u64,
    gap_sum: f64,
    gap_sumsq: f64,
    last_press: Option<i64>,
}

/// Assess one session.
pub fn assess(s: &SessionIn, rules: &Rules) -> Assessment {
    let mut out = Assessment::default();
    if s.segs.is_empty() {
        return out;
    }
    let seg_span = |g: &SegIn| (g.start, g.start.saturating_add(g.dur.max(0)));
    let coverage = Spans::from_iter_unsorted(s.segs.iter().map(seg_span));
    let claimed_total: i64 = s.segs.iter().map(|g| g.dur.max(0)).sum();
    let from = coverage.as_slice()[0].0;
    let to = coverage.as_slice().last().expect("not empty").1;
    out.wall_start = Some(wall(s.started_at, from));
    out.wall_end = Some(wall(s.started_at, to));

    let mut raw: BTreeMap<&'static str, Spans> = BTreeMap::new();
    let mut evidence: BTreeMap<&'static str, serde_json::Value> = BTreeMap::new();

    // Replayed: the same bytes were uploaded before.
    let replays: Vec<&SegIn> = s.segs.iter().filter(|g| g.replay_of.is_some()).collect();
    if !replays.is_empty() {
        raw.insert(
            REPLAYED,
            Spans::from_iter_unsorted(replays.iter().map(|g| seg_span(g))),
        );
        let originals: Vec<serde_json::Value> = replays
            .iter()
            .take(5)
            .map(|g| {
                let (session, index) = g.replay_of.expect("filtered");
                serde_json::json!({"index": g.idx, "same_as_session": session, "same_as_index": index})
            })
            .collect();
        evidence.insert(
            REPLAYED,
            serde_json::json!({"segments": replays.len(), "examples": originals}),
        );
    }

    // Wall clock: a segment that ends after the moment it was uploaded
    // claims time that had not happened yet.
    let slack = rules.wall_clock_slack_secs as i64 * HNS_PER_SEC;
    let mut ahead: Vec<(i64, i64)> = Vec::new();
    let mut max_ahead = 0i64;
    for g in &s.segs {
        let Some(up) = g.uploaded_at else { continue };
        let over = hns_between(up, wall(s.started_at, seg_span(g).1));
        if over > slack {
            ahead.push(seg_span(g));
            max_ahead = max_ahead.max(over);
        }
    }
    if !ahead.is_empty() {
        evidence.insert(
            WALL_CLOCK,
            serde_json::json!({"segments": ahead.len(), "furthest_ahead_seconds": secs(max_ahead)}),
        );
        raw.insert(WALL_CLOCK, Spans::from_iter_unsorted(ahead));
    }

    // Overlap: another session of the device, registered earlier, covers
    // the same wall-clock time.
    let slack = rules.overlap_slack_secs as i64 * HNS_PER_SEC;
    let mut over: Vec<(i64, i64)> = Vec::new();
    let mut with: Vec<Uuid> = Vec::new();
    for e in &s.earlier {
        let a = hns_between(s.started_at, e.wall_start).saturating_add(slack);
        let b = hns_between(s.started_at, e.wall_end).saturating_sub(slack);
        if !Spans::one(a, b).intersect(&coverage).is_empty() {
            over.push((a, b));
            with.push(e.session);
        }
    }
    if !over.is_empty() {
        evidence.insert(
            OVERLAP,
            serde_json::json!({"sessions": with.len(),
                               "examples": with.iter().take(5).collect::<Vec<_>>()}),
        );
        raw.insert(OVERLAP, Spans::from_iter_unsorted(over));
    }

    // Per-segment conditions, and the state that marks carry from one
    // segment into the next.
    let mut unmeasured: Vec<(i64, i64)> = Vec::new();
    let mut no_input: Vec<(i64, i64)> = Vec::new();
    let mut segments_without_input = 0u64;
    let mut marks: Vec<(i64, MarkKind, Option<&str>)> = Vec::new();
    let (mut outside, mut backwards, mut unreadable) = (0u64, 0u64, 0u64);
    for g in &s.segs {
        let status = g.events_status.as_deref().unwrap_or("ok");
        let silent = g.facts.inputs == 0
            && !g
                .facts
                .marks
                .iter()
                .any(|m| matches!(m.k, MarkKind::InputOff | MarkKind::InputOn));
        if !s.logs_input || status == "missing" || (status == "paused" && silent) {
            no_input.push(seg_span(g));
            segments_without_input += 1;
        } else if !g.facts.measured {
            unmeasured.push(seg_span(g));
        }
        outside += g.facts.out_of_range;
        backwards += g.facts.backwards;
        unreadable += g.facts.unreadable;
        for m in &g.facts.marks {
            marks.push((m.t, m.k, m.app.as_deref()));
        }
    }
    marks.sort_by_key(|m| m.0);
    let (mut locked, mut off, mut blind): (Option<i64>, Option<i64>, Option<i64>) =
        (None, None, None);
    let mut app: Option<(i64, &str)> = None;
    let (mut locked_spans, mut off_spans) = (Vec::new(), Vec::new());
    let mut app_spans: BTreeMap<String, Vec<(i64, i64)>> = BTreeMap::new();
    let mut close_app = |app: &mut Option<(i64, &str)>, t: i64| {
        if let Some((since, name)) = app.take() {
            if s.apps.refuses(name) {
                app_spans
                    .entry(name.to_lowercase())
                    .or_default()
                    .push((since, t));
            }
        }
    };
    for (t, k, name) in marks {
        match k {
            MarkKind::Locked => {
                locked.get_or_insert(t);
            }
            MarkKind::Unlocked => {
                if let Some(a) = locked.take() {
                    locked_spans.push((a, t));
                }
            }
            MarkKind::InputOff => {
                off.get_or_insert(t);
            }
            MarkKind::InputOn => {
                if let Some(a) = off.take() {
                    off_spans.push((a, t));
                }
            }
            MarkKind::Blind => {
                blind.get_or_insert(t);
            }
            MarkKind::Restored => {
                if let Some(a) = blind.take() {
                    off_spans.push((a, t));
                }
            }
            MarkKind::Focus => {
                close_app(&mut app, t);
                app = Some((t, name.unwrap_or("")));
            }
        }
    }
    locked_spans.extend(locked.map(|a| (a, to)));
    off_spans.extend(off.map(|a| (a, to)));
    off_spans.extend(blind.map(|a| (a, to)));
    close_app(&mut app, to);

    if !unmeasured.is_empty() {
        evidence.insert(
            NOT_MEASURED,
            serde_json::json!({"segments": unmeasured.len()}),
        );
        raw.insert(NOT_MEASURED, Spans::from_iter_unsorted(unmeasured));
    }
    let locked_spans = Spans::from_iter_unsorted(locked_spans);
    if !locked_spans.is_empty() {
        raw.insert(LOCKED, locked_spans);
    }
    let off_spans = Spans::from_iter_unsorted(off_spans.into_iter().chain(no_input));
    let input_unknown = off_spans.clone();
    if !off_spans.is_empty() && !rules.accept_without_input {
        evidence.insert(
            INPUT_OFF,
            serde_json::json!({"segments_without_an_input_record": segments_without_input}),
        );
        raw.insert(INPUT_OFF, off_spans);
    }
    if !app_spans.is_empty() {
        raw.insert(
            BLOCKED_APP,
            Spans::from_iter_unsorted(app_spans.values().flatten().copied()),
        );
    }

    // Injected and scripted input, judged over windows of session time.
    let window = (rules.window_secs.max(1) as i64) * HNS_PER_SEC;
    let mut windows: BTreeMap<i64, Window> = BTreeMap::new();
    for g in &s.segs {
        let w = windows.entry(g.start.div_euclid(window)).or_default();
        let f = &g.facts;
        w.spans.push(seg_span(g));
        w.discrete += f.discrete;
        w.injected += f.injected;
        w.gap_n += f.gap_n;
        w.gap_sum += f.gap_sum;
        w.gap_sumsq += f.gap_sumsq;
        if let (Some(prev), Some(first)) = (w.last_press, f.press_first) {
            let gap = (first - prev).max(0) as f64 / HNS_PER_SEC as f64;
            w.gap_n += 1;
            w.gap_sum += gap;
            w.gap_sumsq += gap * gap;
        }
        w.last_press = f.press_last.or(w.last_press);
    }
    let (mut inj_spans, mut scr_spans) = (Vec::new(), Vec::new());
    let (mut inj_events, mut inj_of, mut inj_windows) = (0u64, 0u64, 0u64);
    let (mut scr_windows, mut scr_gaps) = (0u64, 0u64);
    let (mut lowest_cv, mut mean_at_lowest) = (f64::INFINITY, 0.0f64);
    for w in windows.values() {
        if w.injected >= rules.injected_min_events.max(1)
            && w.injected as f64 >= rules.injected_share * w.discrete as f64
        {
            inj_spans.extend(w.spans.iter().copied());
            inj_events += w.injected;
            inj_of += w.discrete;
            inj_windows += 1;
        }
        if w.gap_n >= rules.scripted_min_gaps.max(2) {
            let n = w.gap_n as f64;
            let mean = w.gap_sum / n;
            let var = (w.gap_sumsq / n - mean * mean).max(0.0);
            let cv = if mean > 0.0 { var.sqrt() / mean } else { 0.0 };
            if cv < rules.scripted_cv {
                scr_spans.extend(w.spans.iter().copied());
                scr_windows += 1;
                scr_gaps += w.gap_n;
                if cv < lowest_cv {
                    lowest_cv = cv;
                    mean_at_lowest = mean;
                }
            }
        }
    }
    if inj_windows > 0 {
        evidence.insert(
            INJECTED,
            serde_json::json!({"injected_events": inj_events, "of_events": inj_of,
                               "windows": inj_windows, "window_seconds": rules.window_secs,
                               "threshold_share": rules.injected_share}),
        );
        raw.insert(INJECTED, Spans::from_iter_unsorted(inj_spans));
    }
    if scr_windows > 0 {
        evidence.insert(
            SCRIPTED,
            serde_json::json!({"windows": scr_windows, "window_seconds": rules.window_secs,
                               "press_gaps": scr_gaps,
                               "lowest_variation": (lowest_cv * 10000.0).round() / 10000.0,
                               "mean_gap_ms": (mean_at_lowest * 1000.0).round(),
                               "threshold_variation": rules.scripted_cv}),
        );
        raw.insert(SCRIPTED, Spans::from_iter_unsorted(scr_spans));
    }

    // Idle: no input for longer than the allowance. Stretches where
    // input cannot be known, and holes in the recording, are not idle
    // and end an idle stretch.
    let allow = rules.idle_secs as i64 * HNS_PER_SEC;
    let holes = Spans::one(from, to).minus(&coverage);
    let not_judged = holes
        .union(&input_unknown)
        .union(raw.get(NOT_MEASURED).unwrap_or(&Spans::new()))
        .union(raw.get(LOCKED).unwrap_or(&Spans::new()));
    let active = Spans::from_iter_unsorted(
        s.segs
            .iter()
            .flat_map(|g| spans_of(&g.facts.active).as_slice().to_vec()),
    );
    let idle = quiet_beyond(&active.union(&not_judged), from, to, allow);
    if !idle.is_empty() {
        raw.insert(IDLE, idle);
    }

    // Each stretch is rejected once, by the first rule that claims it.
    let mut claimed = Spans::new();
    for reason in REASONS {
        if reason == CLOCK_OVERLAP {
            // Segments of one session that overlap on the session clock:
            // the time is claimed twice and counted once.
            let twice = claimed_total - coverage.total();
            if twice > 0 {
                out.rejected.insert(reason.to_owned(), twice);
                out.signals.push(Signal {
                    kind: reason.to_owned(),
                    rejects: true,
                    hns: twice,
                    spans: Vec::new(),
                    spans_truncated: false,
                    evidence: serde_json::json!({"claimed_twice_seconds": secs(twice)}),
                });
            }
            continue;
        }
        let Some(spans) = raw.get(reason) else {
            continue;
        };
        let mine = spans.intersect(&coverage).minus(&claimed);
        if mine.is_empty() {
            continue;
        }
        let hns = mine.total();
        let mut ev = evidence
            .remove(reason)
            .unwrap_or_else(|| serde_json::json!({}));
        let longest = mine
            .as_slice()
            .iter()
            .map(|(a, b)| b - a)
            .max()
            .unwrap_or(0);
        ev["stretches"] = serde_json::json!(mine.as_slice().len());
        ev["longest_seconds"] = serde_json::json!(secs(longest));
        if reason == IDLE {
            ev["allowed_seconds"] = serde_json::json!(rules.idle_secs);
        }
        if reason == BLOCKED_APP {
            let mut apps: Vec<(String, i64)> = app_spans
                .iter()
                .map(|(name, v)| {
                    let t = Spans::from_iter_unsorted(v.iter().copied())
                        .intersect(&mine)
                        .total();
                    (name.clone(), t)
                })
                .filter(|(_, t)| *t > 0)
                .collect();
            apps.sort_by_key(|(_, t)| std::cmp::Reverse(*t));
            ev["apps"] = apps
                .iter()
                .take(5)
                .map(|(name, t)| serde_json::json!({"app": name, "seconds": secs(*t)}))
                .collect();
        }
        let (spans, spans_truncated) = mine.longest(MAX_SIGNAL_SPANS);
        out.rejected.insert(reason.to_owned(), hns);
        out.signals.push(Signal {
            kind: reason.to_owned(),
            rejects: true,
            hns,
            spans,
            spans_truncated,
            evidence: ev,
        });
        claimed = claimed.union(&mine);
    }
    out.accepted_hns = coverage.minus(&claimed).total();

    // Evidence only: accepted time with pointer movement and not one
    // press for a long while.
    let pressing = Spans::from_iter_unsorted(
        s.segs
            .iter()
            .flat_map(|g| spans_of(&g.facts.pressing).as_slice().to_vec()),
    );
    let allow = rules.pointer_only_secs as i64 * HNS_PER_SEC;
    let pointer_only = quiet_beyond(&pressing.union(&not_judged), from, to, allow)
        .intersect(&coverage)
        .minus(&claimed);
    if !pointer_only.is_empty() {
        let longest = pointer_only
            .as_slice()
            .iter()
            .map(|(a, b)| b - a)
            .max()
            .unwrap_or(0);
        let (spans, spans_truncated) = pointer_only.longest(MAX_SIGNAL_SPANS);
        out.signals.push(Signal {
            kind: POINTER_ONLY.to_owned(),
            rejects: false,
            hns: pointer_only.total(),
            spans,
            spans_truncated,
            evidence: serde_json::json!({"stretches": pointer_only.as_slice().len(),
                                         "longest_seconds": secs(longest),
                                         "after_seconds_without_a_press": rules.pointer_only_secs}),
        });
    }
    if outside + backwards + unreadable > 0 {
        out.signals.push(Signal {
            kind: CLOCK_ANOMALIES.to_owned(),
            rejects: false,
            hns: 0,
            spans: Vec::new(),
            spans_truncated: false,
            evidence: serde_json::json!({"events_outside_their_segment": outside,
                                         "events_out_of_order": backwards,
                                         "unreadable_lines": unreadable}),
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::facts::Mark;
    use crate::remote_config::AppMode;

    const S: i64 = HNS_PER_SEC;

    fn t0() -> DateTime<Utc> {
        "2026-01-10T10:00:00Z".parse().unwrap()
    }

    /// A 10 s segment with a key press every second.
    fn busy(idx: i32) -> SegIn {
        let start = idx as i64 * 10 * S;
        let mut f = Facts {
            measured: true,
            ..Facts::default()
        };
        f.active = vec![[start, start + 10 * S - 1]];
        f.pressing = f.active.clone();
        f.inputs = 20;
        f.discrete = 20;
        SegIn {
            idx,
            start,
            dur: 10 * S,
            uploaded_at: Some(wall(t0(), start + 10 * S) + chrono::Duration::seconds(1)),
            events_status: Some("ok".into()),
            facts: f,
            replay_of: None,
        }
    }

    fn quiet(idx: i32) -> SegIn {
        let mut g = busy(idx);
        g.facts = Facts {
            measured: true,
            ..Facts::default()
        };
        g
    }

    fn session(segs: Vec<SegIn>) -> SessionIn {
        SessionIn {
            started_at: t0(),
            logs_input: true,
            segs,
            earlier: Vec::new(),
            apps: AppPolicy::default(),
        }
    }

    fn check_sums(s: &SessionIn, a: &Assessment) {
        let claimed: i64 = s.segs.iter().map(|g| g.dur).sum();
        assert_eq!(a.accepted_hns + a.rejected_hns(), claimed, "{a:?}");
    }

    #[test]
    fn honest_work_is_accepted_in_full() {
        let s = session((0..30).map(busy).collect());
        let a = assess(&s, &Rules::default());
        assert_eq!(a.accepted_hns, 300 * S);
        assert!(a.rejected.is_empty() && a.signals.is_empty(), "{a:?}");
        assert_eq!(a.wall_end, Some(t0() + chrono::Duration::seconds(300)));
    }

    #[test]
    fn idle_time_past_the_allowance_is_rejected() {
        // 10 s of work, 300 s of nothing, 10 s of work.
        let mut segs = vec![busy(0)];
        segs.extend((1..31).map(quiet));
        segs.push(busy(31));
        let s = session(segs);
        let a = assess(&s, &Rules::default());
        // The stretch without input runs from the last input (just
        // before 10 s) to 310 s; the first 120 s of it are allowed.
        let idle = a.rejected[IDLE];
        assert!((idle - 180 * S).abs() <= 1, "{idle}");
        check_sums(&s, &a);
        let sig = &a.signals[0];
        assert_eq!((sig.kind.as_str(), sig.rejects), (IDLE, true));
        assert_eq!(sig.evidence["allowed_seconds"], 120);
        assert_eq!(sig.spans.len(), 1);
        // A shorter pause is not idle at all.
        let mut segs = vec![busy(0)];
        segs.extend((1..12).map(quiet));
        segs.push(busy(12));
        let a = assess(&session(segs), &Rules::default());
        assert!(a.rejected.is_empty(), "{a:?}");
    }

    #[test]
    fn a_hole_in_the_recording_ends_an_idle_stretch() {
        // Work, then nothing recorded for 20 minutes, then quiet 60 s.
        let mut segs = vec![busy(0)];
        segs.extend((121..127).map(quiet));
        let a = assess(&session(segs), &Rules::default());
        assert!(a.rejected.is_empty(), "{a:?}");
    }

    #[test]
    fn replayed_segments_are_rejected_whole() {
        let other = Uuid::new_v4();
        let mut segs: Vec<SegIn> = (0..6).map(busy).collect();
        segs[2].replay_of = Some((other, 7));
        segs[3].replay_of = Some((other, 8));
        let s = session(segs);
        let a = assess(&s, &Rules::default());
        assert_eq!(a.rejected[REPLAYED], 20 * S);
        assert_eq!(a.accepted_hns, 40 * S);
        assert_eq!(a.signals[0].evidence["segments"], 2);
        assert_eq!(a.signals[0].spans, vec![[20 * S, 40 * S]]);
        check_sums(&s, &a);
    }

    #[test]
    fn time_claimed_twice_on_the_session_clock_counts_once() {
        let mut segs: Vec<SegIn> = (0..3).map(busy).collect();
        segs[2].start = 15 * S; // overlaps segment 1 by 5 s
        segs[2].facts.active = vec![[15 * S, 25 * S - 1]];
        let s = session(segs);
        let a = assess(&s, &Rules::default());
        assert_eq!(a.rejected[CLOCK_OVERLAP], 5 * S);
        assert_eq!(a.accepted_hns, 25 * S);
        check_sums(&s, &a);
    }

    #[test]
    fn a_segment_that_ends_after_its_upload_is_rejected() {
        let mut segs: Vec<SegIn> = (0..3).map(busy).collect();
        // Uploaded an hour before the time it claims to show had passed.
        segs[1].uploaded_at = Some(t0() - chrono::Duration::hours(1));
        let s = session(segs);
        let a = assess(&s, &Rules::default());
        assert_eq!(a.rejected[WALL_CLOCK], 10 * S);
        assert!(
            a.signals[0].evidence["furthest_ahead_seconds"]
                .as_f64()
                .unwrap()
                > 3600.0
        );
        check_sums(&s, &a);
    }

    #[test]
    fn time_an_earlier_session_of_the_device_covers_is_rejected() {
        let mut s = session((0..6).map(busy).collect());
        let other = Uuid::new_v4();
        s.earlier.push(Earlier {
            session: other,
            wall_start: t0() - chrono::Duration::seconds(100),
            wall_end: t0() + chrono::Duration::seconds(32),
        });
        // One that does not touch this session at all.
        s.earlier.push(Earlier {
            session: Uuid::new_v4(),
            wall_start: t0() + chrono::Duration::seconds(1000),
            wall_end: t0() + chrono::Duration::seconds(2000),
        });
        let a = assess(&s, &Rules::default());
        // 32 s of overlap less the 2 s allowance.
        assert_eq!(a.rejected[OVERLAP], 30 * S);
        assert_eq!(a.signals[0].evidence["sessions"], 1);
        assert_eq!(a.signals[0].evidence["examples"][0], other.to_string());
        check_sums(&s, &a);
    }

    #[test]
    fn locked_and_unlogged_time_is_rejected_across_segments() {
        let mut segs: Vec<SegIn> = (0..6).map(busy).collect();
        let mark = |t, k| Mark { t, k, app: None };
        segs[0].facts.marks = vec![mark(5 * S, MarkKind::Locked)];
        segs[1].facts.marks = vec![mark(18 * S, MarkKind::Unlocked)];
        segs[3].facts.marks = vec![mark(30 * S, MarkKind::InputOff)];
        segs[4].facts.marks = vec![mark(45 * S, MarkKind::InputOn)];
        let s = session(segs);
        let a = assess(&s, &Rules::default());
        assert_eq!(a.rejected[LOCKED], 13 * S);
        assert_eq!(a.rejected[INPUT_OFF], 15 * S);
        check_sums(&s, &a);
        // Accepting time without an input record is a setting.
        let lenient = Rules {
            accept_without_input: true,
            ..Rules::default()
        };
        let a = assess(&s, &lenient);
        assert!(!a.rejected.contains_key(INPUT_OFF));
        assert_eq!(a.accepted_hns, 47 * S);
    }

    #[test]
    fn a_session_that_logs_no_input_is_not_accepted_by_default() {
        let mut s = session((0..3).map(quiet).collect());
        s.logs_input = false;
        let a = assess(&s, &Rules::default());
        assert_eq!(a.rejected[INPUT_OFF], 30 * S);
        assert_eq!(a.accepted_hns, 0);
    }

    #[test]
    fn unmeasured_segments_are_not_accepted_and_not_called_idle() {
        let mut segs: Vec<SegIn> = (0..30).map(busy).collect();
        for g in &mut segs[5..25] {
            g.facts = Facts::not_measured("expired");
        }
        let s = session(segs);
        let a = assess(&s, &Rules::default());
        assert_eq!(a.rejected[NOT_MEASURED], 200 * S);
        assert!(!a.rejected.contains_key(IDLE));
        check_sums(&s, &a);
    }

    #[test]
    fn time_in_an_application_that_is_not_allowed_is_rejected() {
        let mut segs: Vec<SegIn> = (0..6).map(busy).collect();
        let focus = |t, app: &str| Mark {
            t,
            k: MarkKind::Focus,
            app: Some(app.into()),
        };
        segs[0].facts.marks = vec![focus(0, "code.exe")];
        segs[2].facts.marks = vec![focus(20 * S, "Steam.exe")];
        segs[4].facts.marks = vec![focus(45 * S, "code.exe")];
        let mut s = session(segs);
        s.apps = AppPolicy {
            mode: AppMode::Block,
            list: vec!["steam.exe".into()],
        };
        let a = assess(&s, &Rules::default());
        assert_eq!(a.rejected[BLOCKED_APP], 25 * S);
        assert_eq!(a.signals[0].evidence["apps"][0]["app"], "steam.exe");
        check_sums(&s, &a);
        // With an allow-list, everything else is refused.
        s.apps = AppPolicy {
            mode: AppMode::Allow,
            list: vec!["steam.exe".into()],
        };
        let a = assess(&s, &Rules::default());
        assert_eq!(a.rejected[BLOCKED_APP], 35 * S);
        // Without a policy nothing is.
        s.apps = AppPolicy::default();
        assert!(assess(&s, &Rules::default()).rejected.is_empty());
    }

    #[test]
    fn windows_of_mostly_injected_input_are_rejected() {
        let mut segs: Vec<SegIn> = (0..12).map(busy).collect();
        // The second minute: 60 of 120 events injected.
        for g in &mut segs[6..12] {
            g.facts.injected = 10;
        }
        // The first minute: a few injected events, far below the share.
        segs[0].facts.injected = 6;
        let s = session(segs);
        let a = assess(&s, &Rules::default());
        assert_eq!(a.rejected[INJECTED], 60 * S);
        let ev = &a.signals[0].evidence;
        assert_eq!(
            (ev["injected_events"].as_u64(), ev["of_events"].as_u64()),
            (Some(60), Some(120))
        );
        check_sums(&s, &a);
    }

    #[test]
    fn presses_at_machine_regular_gaps_are_rejected_and_human_ones_are_not() {
        let regular = |idx: i32| {
            let mut g = busy(idx);
            // Ten presses 1.000 s apart.
            g.facts.presses = 10;
            g.facts.press_first = Some(g.start);
            g.facts.press_last = Some(g.start + 9 * S);
            g.facts.gap_n = 9;
            g.facts.gap_sum = 9.0;
            g.facts.gap_sumsq = 9.0;
            g
        };
        let s = session((0..6).map(regular).collect());
        let a = assess(&s, &Rules::default());
        assert_eq!(a.rejected[SCRIPTED], 60 * S);
        assert_eq!(a.signals[0].evidence["press_gaps"], 59);
        assert_eq!(a.signals[0].evidence["mean_gap_ms"], 1000.0);
        // The same number of presses at uneven gaps (0.5 s and 1.5 s).
        let human = |idx: i32| {
            let mut g = regular(idx);
            g.facts.gap_sumsq = 5.0 * 0.25 + 4.0 * 2.25;
            g.facts.gap_sum = 5.0 * 0.5 + 4.0 * 1.5;
            g
        };
        let a = assess(&session((0..6).map(human).collect()), &Rules::default());
        assert!(a.rejected.is_empty(), "{a:?}");
        // Too few presses to judge.
        let a = assess(&session((0..2).map(regular).collect()), &Rules::default());
        assert!(a.rejected.is_empty(), "{a:?}");
    }

    #[test]
    fn a_stretch_two_rules_would_reject_is_counted_once_under_the_first() {
        let mut segs: Vec<SegIn> = (0..6).map(busy).collect();
        for g in &mut segs {
            g.facts.injected = 20;
            g.replay_of = (g.idx < 2).then(|| (Uuid::new_v4(), 0));
        }
        let s = session(segs);
        let a = assess(&s, &Rules::default());
        assert_eq!(a.rejected[REPLAYED], 20 * S);
        assert_eq!(a.rejected[INJECTED], 40 * S);
        assert_eq!(a.accepted_hns, 0);
        check_sums(&s, &a);
    }

    #[test]
    fn pointer_movement_without_presses_is_evidence_and_rejects_nothing() {
        let mut segs: Vec<SegIn> = (0..90).map(busy).collect();
        for g in &mut segs[1..] {
            g.facts.pressing.clear();
            g.facts.discrete = 0;
        }
        let s = session(segs);
        let a = assess(&s, &Rules::default());
        assert_eq!(a.accepted_hns, 900 * S);
        let sig = &a.signals[0];
        assert_eq!((sig.kind.as_str(), sig.rejects), (POINTER_ONLY, false));
        assert!((sig.hns - 290 * S).abs() <= 1);
    }

    #[test]
    fn event_clock_anomalies_are_evidence_with_counts() {
        let mut segs: Vec<SegIn> = (0..3).map(busy).collect();
        segs[1].facts.out_of_range = 4;
        segs[2].facts.backwards = 2;
        let a = assess(&session(segs), &Rules::default());
        assert_eq!(a.accepted_hns, 30 * S);
        let sig = &a.signals[0];
        assert_eq!(sig.kind, CLOCK_ANOMALIES);
        assert_eq!(sig.evidence["events_outside_their_segment"], 4);
        assert_eq!(sig.evidence["events_out_of_order"], 2);
    }

    #[test]
    fn the_rule_key_changes_with_a_threshold() {
        let a = Rules::default();
        let b = Rules {
            idle_secs: 60,
            ..Rules::default()
        };
        assert_ne!(a.key(), b.key());
        assert!(a.key().starts_with(&format!("{RULE_VERSION}:")));
        assert_eq!(a.key(), Rules::default().key());
    }
}
