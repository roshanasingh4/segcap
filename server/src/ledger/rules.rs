//! The rules that turn a session's facts into accepted and rejected
//! time. Pure: the same input gives the same assessment, whichever
//! instance runs it and however often. `docs/ledger.md` defines every
//! rule in words; this file is the definition in code.

use super::facts::{spans_of, Facts, Mark, MarkKind, ACTIVITY_MERGE_HNS};
use super::intervals::{Acc, Spans};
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
///
/// - 1: the first.
/// - 2: only input without the injected flag ends a lock, a pause or a
///   blind stretch that is never closed.
pub const RULE_VERSION: i32 = 2;

/// Most spans kept per signal for display.
pub const MAX_SIGNAL_SPANS: usize = 200;

pub const REPLAYED: &str = "replayed";
pub const CLOCK_OVERLAP: &str = "clock_overlap";
pub const WALL_CLOCK: &str = "wall_clock";
pub const BEFORE_ENROLLMENT: &str = "before_enrollment";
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
pub const REASONS: [&str; 12] = [
    REPLAYED,
    CLOCK_OVERLAP,
    WALL_CLOCK,
    BEFORE_ENROLLMENT,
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
pub const SIGNAL_KINDS: [&str; 14] = [
    REPLAYED,
    CLOCK_OVERLAP,
    WALL_CLOCK,
    BEFORE_ENROLLMENT,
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

/// Most spans a set that grows with what the events files say may hold
/// (locked time, time without input logging, activity, time in one
/// application). Past it, neighbouring spans are merged; the
/// `clock_anomalies` signal says so. Sets of whole segments are not
/// capped: they hold at most one span per segment.
pub const MAX_SET_SPANS: usize = 1 << 16;
/// Refused applications that get their own figure in the evidence; the
/// rest are counted together.
pub const MAX_NAMED_APPS: usize = 32;
const OTHER_APPS: &str = "(other)";
/// A lock, a pause of input logging or blind hooks that is never ended
/// by its own event ends at the first input later than this after it.
/// Input right at the mark (the keys that locked the workstation, a
/// key going up) does not count.
pub const CONTRADICTION_GUARD_HNS: i64 = 2 * HNS_PER_SEC;

/// What the rules need to know about a session besides its segments.
#[derive(Debug, Clone)]
pub struct Ctx {
    pub started_at: DateTime<Utc>,
    /// Whether the session logs input at all (`meta.input_events`).
    pub logs_input: bool,
    pub earlier: Vec<Earlier>,
    /// The application policy in force when the session was registered.
    pub apps: AppPolicy,
    /// When the device was enrolled. `None`: not known, not judged.
    pub enrolled_at: Option<DateTime<Utc>>,
    /// An administrator exempted the device from the injected rule.
    pub injected_exempt: bool,
}

#[derive(Default)]
struct Window {
    index: i64,
    spans: Vec<(i64, i64)>,
    discrete: u64,
    injected: u64,
    gap_n: u64,
    gap_sum: f64,
    gap_sumsq: f64,
    last_press: Option<i64>,
}

/// An open lock, pause or blind stretch: since when, and the first
/// input that contradicted it.
#[derive(Clone, Copy)]
struct Open {
    since: i64,
    contradicted: Option<i64>,
}

/// Assesses one session, segment by segment, in bounded memory.
///
/// Feed the segments with [`Assessor::push`] in order of `(start, idx)`
/// and call [`Assessor::finish`]. However many segments there are and
/// whatever their events files held, the assessor keeps a few numbers
/// per rule, one span per segment for the sets of whole segments, and
/// at most [`MAX_SET_SPANS`] spans for each of the other sets.
pub struct Assessor {
    ctx: Ctx,
    rules: Rules,
    segments: u64,
    claimed_total: i64,
    from: i64,
    to: i64,
    coverage: Acc,
    replayed: Acc,
    replays: u64,
    replay_examples: Vec<serde_json::Value>,
    ahead: Acc,
    ahead_n: u64,
    max_ahead: i64,
    early: Acc,
    early_n: u64,
    max_early: i64,
    unmeasured: Acc,
    unmeasured_n: u64,
    why_unmeasured: BTreeMap<String, u64>,
    no_input: Acc,
    no_input_n: u64,
    locked: Option<Open>,
    off: Option<Open>,
    blind: Option<Open>,
    locked_spans: Acc,
    off_spans: Acc,
    ended_by_input: u64,
    app: Option<(i64, String)>,
    app_all: Acc,
    app_spans: BTreeMap<String, Acc>,
    last_mark_t: i64,
    window: Option<Window>,
    inj_spans: Acc,
    inj_events: u64,
    inj_of: u64,
    inj_windows: u64,
    scr_spans: Acc,
    scr_windows: u64,
    scr_gaps: u64,
    lowest_cv: f64,
    mean_at_lowest: f64,
    active: Acc,
    pressing: Acc,
    outside: u64,
    backwards: u64,
    unreadable: u64,
}

fn seg_span(g: &SegIn) -> (i64, i64) {
    (g.start, g.start.saturating_add(g.dur.max(0)))
}

impl Assessor {
    pub fn new(ctx: Ctx, rules: &Rules) -> Self {
        let allow = rules.idle_secs as i64 * HNS_PER_SEC;
        let pointer = rules.pointer_only_secs as i64 * HNS_PER_SEC;
        Self {
            ctx,
            rules: rules.clone(),
            segments: 0,
            claimed_total: 0,
            from: i64::MAX,
            to: i64::MIN,
            coverage: Acc::exact(),
            replayed: Acc::exact(),
            replays: 0,
            replay_examples: Vec::new(),
            ahead: Acc::exact(),
            ahead_n: 0,
            max_ahead: 0,
            early: Acc::exact(),
            early_n: 0,
            max_early: 0,
            unmeasured: Acc::exact(),
            unmeasured_n: 0,
            why_unmeasured: BTreeMap::new(),
            no_input: Acc::exact(),
            no_input_n: 0,
            locked: None,
            off: None,
            blind: None,
            locked_spans: Acc::merging(0, MAX_SET_SPANS),
            off_spans: Acc::merging(0, MAX_SET_SPANS),
            ended_by_input: 0,
            app: None,
            app_all: Acc::merging(0, MAX_SET_SPANS),
            app_spans: BTreeMap::new(),
            last_mark_t: i64::MIN,
            window: None,
            inj_spans: Acc::exact(),
            inj_events: 0,
            inj_of: 0,
            inj_windows: 0,
            scr_spans: Acc::exact(),
            scr_windows: 0,
            scr_gaps: 0,
            lowest_cv: f64::INFINITY,
            mean_at_lowest: 0.0,
            // A gap in activity no longer than the allowance is never
            // idle, so stretches that close together are kept as one:
            // the result is the same and the set stays small.
            //
            // Past the cap these two drop their shortest stretches
            // rather than merge more: activity counts for the device,
            // so the capped set must never show more of it.
            active: Acc::thinning(allow, MAX_SET_SPANS),
            pressing: Acc::thinning(pointer, MAX_SET_SPANS),
            outside: 0,
            backwards: 0,
            unreadable: 0,
        }
    }

    /// Spans held right now, over every set: the assessor's memory, in
    /// units of 16 bytes.
    pub fn spans_held(&self) -> usize {
        let sets = [
            &self.coverage,
            &self.replayed,
            &self.ahead,
            &self.early,
            &self.unmeasured,
            &self.no_input,
            &self.locked_spans,
            &self.off_spans,
            &self.app_all,
            &self.inj_spans,
            &self.scr_spans,
            &self.active,
            &self.pressing,
        ];
        sets.iter().map(|a| a.held()).sum::<usize>()
            + self.app_spans.values().map(Acc::held).sum::<usize>()
            + self.window.as_ref().map_or(0, |w| w.spans.len())
    }

    fn close_app(&mut self, t: i64) {
        if let Some((since, name)) = self.app.take() {
            if self.ctx.apps.refuses(&name) {
                self.app_all.push(since, t);
                let key = name.to_lowercase();
                let key =
                    if self.app_spans.contains_key(&key) || self.app_spans.len() < MAX_NAMED_APPS {
                        key
                    } else {
                        OTHER_APPS.to_owned()
                    };
                self.app_spans
                    .entry(key)
                    .or_insert_with(|| Acc::merging(0, MAX_SET_SPANS / MAX_NAMED_APPS))
                    .push(since, t);
            }
        }
    }

    /// Input at `t`. A lock, a pause or a blind stretch that has been
    /// open for more than the guard is contradicted by it: remembered,
    /// and used if the event that should end the stretch never comes.
    fn input_at(&mut self, t: i64) {
        let limit = t.saturating_sub(CONTRADICTION_GUARD_HNS);
        for o in [&mut self.locked, &mut self.off, &mut self.blind]
            .into_iter()
            .flatten()
        {
            if o.since < limit && o.contradicted.is_none() {
                o.contradicted = Some(t);
            }
        }
    }

    /// A stretch begins at `t`. One of the same kind that is still open
    /// stays open, unless input has contradicted it since: then it
    /// ended there, and this is a new one.
    fn open(slot: &mut Option<Open>, spans: &mut Acc, ended: &mut u64, t: i64) {
        match slot {
            Some(Open {
                since,
                contradicted: Some(c),
            }) => {
                spans.push(*since, *c);
                *ended += 1;
                *slot = Some(Open {
                    since: t,
                    contradicted: None,
                });
            }
            Some(_) => {}
            None => {
                *slot = Some(Open {
                    since: t,
                    contradicted: None,
                })
            }
        }
    }

    fn mark(&mut self, t: i64, k: MarkKind, name: Option<&str>) {
        match k {
            MarkKind::Locked => Self::open(
                &mut self.locked,
                &mut self.locked_spans,
                &mut self.ended_by_input,
                t,
            ),
            MarkKind::Unlocked => {
                if let Some(o) = self.locked.take() {
                    self.locked_spans.push(o.since, t);
                }
            }
            MarkKind::InputOff => Self::open(
                &mut self.off,
                &mut self.off_spans,
                &mut self.ended_by_input,
                t,
            ),
            MarkKind::InputOn => {
                if let Some(o) = self.off.take() {
                    self.off_spans.push(o.since, t);
                }
            }
            MarkKind::Blind => Self::open(
                &mut self.blind,
                &mut self.off_spans,
                &mut self.ended_by_input,
                t,
            ),
            MarkKind::Restored => {
                if let Some(o) = self.blind.take() {
                    self.off_spans.push(o.since, t);
                }
            }
            MarkKind::Focus => {
                self.close_app(t);
                self.app = Some((t, name.unwrap_or("").to_owned()));
            }
        }
    }

    fn close_window(&mut self) {
        let Some(w) = self.window.take() else { return };
        let rules = &self.rules;
        if w.injected >= rules.injected_min_events.max(1)
            && w.injected as f64 >= rules.injected_share * w.discrete as f64
        {
            for &(a, b) in &w.spans {
                self.inj_spans.push(a, b);
            }
            self.inj_events += w.injected;
            self.inj_of += w.discrete;
            self.inj_windows += 1;
        }
        if w.gap_n >= rules.scripted_min_gaps.max(2) {
            let n = w.gap_n as f64;
            let mean = w.gap_sum / n;
            let var = (w.gap_sumsq / n - mean * mean).max(0.0);
            let cv = if mean > 0.0 { var.sqrt() / mean } else { 0.0 };
            if cv < rules.scripted_cv {
                for &(a, b) in &w.spans {
                    self.scr_spans.push(a, b);
                }
                self.scr_windows += 1;
                self.scr_gaps += w.gap_n;
                if cv < self.lowest_cv {
                    self.lowest_cv = cv;
                    self.mean_at_lowest = mean;
                }
            }
        }
    }

    /// The next segment, in order of `(start, idx)`.
    pub fn push(&mut self, g: &SegIn) {
        let span = seg_span(g);
        self.segments += 1;
        self.claimed_total = self.claimed_total.saturating_add(g.dur.max(0));
        self.from = self.from.min(span.0);
        self.to = self.to.max(span.1);
        self.coverage.push(span.0, span.1);

        // Replayed: the same bytes were uploaded before.
        if let Some((session, index)) = g.replay_of {
            self.replayed.push(span.0, span.1);
            self.replays += 1;
            if self.replay_examples.len() < 5 {
                self.replay_examples.push(serde_json::json!({
                    "index": g.idx, "same_as_session": session, "same_as_index": index}));
            }
        }

        // Wall clock: a segment that ends after the moment it was
        // uploaded claims time that had not happened yet.
        if let Some(up) = g.uploaded_at {
            let over = hns_between(up, wall(self.ctx.started_at, span.1));
            if over > self.rules.wall_clock_slack_secs as i64 * HNS_PER_SEC {
                self.ahead.push(span.0, span.1);
                self.ahead_n += 1;
                self.max_ahead = self.max_ahead.max(over);
            }
        }
        // Before enrollment: a segment that starts before the device
        // existed on this server.
        if let Some(enrolled) = self.ctx.enrolled_at {
            let before = hns_between(wall(self.ctx.started_at, span.0), enrolled);
            if before > self.rules.wall_clock_slack_secs as i64 * HNS_PER_SEC {
                self.early.push(span.0, span.1);
                self.early_n += 1;
                self.max_early = self.max_early.max(before);
            }
        }

        // What the events file could say at all.
        let f = &g.facts;
        let status = g.events_status.as_deref().unwrap_or("ok");
        let silent = f.inputs == 0
            && !f
                .marks
                .iter()
                .any(|m| matches!(m.k, MarkKind::InputOff | MarkKind::InputOn));
        // The facts keep a bounded number of stretches of input. Where a
        // segment had more, stretches were joined across gaps of up to
        // `active_gap`. If that is more than the idle allowance, idle
        // time may be hidden inside a stretch, and the segment is not
        // judged on what the facts no longer show.
        let allow = self.rules.idle_secs as i64 * HNS_PER_SEC;
        let scattered = f.measured && f.active_gap > allow.max(ACTIVITY_MERGE_HNS);
        if !self.ctx.logs_input || status == "missing" || (status == "paused" && silent) {
            self.no_input.push(span.0, span.1);
            self.no_input_n += 1;
        } else if !f.measured || scattered {
            self.unmeasured.push(span.0, span.1);
            self.unmeasured_n += 1;
            let why = if f.measured {
                "input_too_scattered"
            } else {
                f.why_not.as_deref().unwrap_or("unknown")
            };
            if self.why_unmeasured.len() < 8 || self.why_unmeasured.contains_key(why) {
                *self.why_unmeasured.entry(why.to_owned()).or_default() += 1;
            }
        }
        self.outside += f.out_of_range;
        self.backwards += f.backwards;
        self.unreadable += f.unreadable;

        // State changes and input, in time order. Times never run
        // backwards from one segment to the next.
        //
        // Only input a person made ends a stretch: keys, buttons and wheel
        // steps without the injected flag. Injected input is what a tool
        // that wanted the stretch over would send, and mouse moves carry
        // no flag at all. Facts of version 1 did not keep that apart;
        // where they show no injected event at all their input is read
        // as before, and otherwise none of it ends a stretch.
        let active = spans_of(&f.active);
        let (genuine, gap) = match &f.genuine {
            Some(g) => (spans_of(g), f.genuine_gap.max(ACTIVITY_MERGE_HNS)),
            None if f.injected == 0 => (active.clone(), f.active_gap.max(ACTIVITY_MERGE_HNS)),
            None => (Spans::new(), ACTIVITY_MERGE_HNS),
        };
        let mut inputs = genuine.as_slice().iter().peekable();
        let mut marks: Vec<&Mark> = f.marks.iter().collect();
        marks.sort_by_key(|m| m.t);
        let mut input_until = |me: &mut Self, t: i64| {
            while let Some(&&(a, b)) = inputs.peek() {
                if a > t {
                    break;
                }
                me.input_at(a);
                // Inside a stretch of input there is an event at least
                // every `gap`: by `x` there was one no earlier than
                // `x - gap`.
                let x = b.min(t);
                if x > a {
                    me.input_at(x.saturating_sub(gap).max(a));
                }
                if b > t {
                    break;
                }
                inputs.next();
            }
        };
        for m in marks {
            let t = m.t.max(self.last_mark_t);
            input_until(self, t);
            self.last_mark_t = t;
            self.mark(t, m.k, m.app.as_deref());
        }
        input_until(self, i64::MAX);
        for &(a, b) in active.as_slice() {
            self.active.push(a, b);
        }
        for &(a, b) in spans_of(&f.pressing).as_slice() {
            self.pressing.push(a, b);
        }

        // Injected and scripted input, judged over windows of session
        // time. Segments come in order of start, so a window is complete
        // when the next one begins.
        let size = (self.rules.window_secs.max(1) as i64) * HNS_PER_SEC;
        let index = g.start.div_euclid(size);
        if self.window.as_ref().is_some_and(|w| w.index != index) {
            self.close_window();
        }
        let w = self.window.get_or_insert_with(|| Window {
            index,
            ..Window::default()
        });
        w.spans.push(span);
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

    pub fn finish(mut self) -> Assessment {
        let mut out = Assessment::default();
        if self.segments == 0 {
            return out;
        }
        self.close_window();
        let (from, to) = (self.from, self.to);
        let rules = self.rules.clone();
        let started_at = self.ctx.started_at;
        out.wall_start = Some(wall(started_at, from));
        out.wall_end = Some(wall(started_at, to));

        // Whatever is still open runs to the end of the session, or to
        // the first input that showed it was over.
        for (slot, locked) in [
            (self.locked.take(), true),
            (self.off.take(), false),
            (self.blind.take(), false),
        ] {
            let Some(o) = slot else { continue };
            if o.contradicted.is_some() {
                self.ended_by_input += 1;
            }
            let spans = if locked {
                &mut self.locked_spans
            } else {
                &mut self.off_spans
            };
            spans.push(o.since, o.contradicted.unwrap_or(to));
        }
        self.close_app(to);

        let merged_sets = [
            &self.locked_spans,
            &self.off_spans,
            &self.app_all,
            &self.active,
            &self.pressing,
        ]
        .iter()
        .filter(|a| a.coarsened())
        .count()
            + self.app_spans.values().filter(|a| a.coarsened()).count();

        let coverage = self.coverage.finish();
        let mut raw: BTreeMap<&'static str, Spans> = BTreeMap::new();
        let mut evidence: BTreeMap<&'static str, serde_json::Value> = BTreeMap::new();

        if self.replays > 0 {
            raw.insert(REPLAYED, self.replayed.finish());
            evidence.insert(
                REPLAYED,
                serde_json::json!({"segments": self.replays, "examples": self.replay_examples}),
            );
        }
        if self.ahead_n > 0 {
            evidence.insert(
                WALL_CLOCK,
                serde_json::json!({"segments": self.ahead_n,
                                   "furthest_ahead_seconds": secs(self.max_ahead)}),
            );
            raw.insert(WALL_CLOCK, self.ahead.finish());
        }
        if self.early_n > 0 {
            evidence.insert(
                BEFORE_ENROLLMENT,
                serde_json::json!({"segments": self.early_n,
                                   "earliest_seconds_before": secs(self.max_early)}),
            );
            raw.insert(BEFORE_ENROLLMENT, self.early.finish());
        }

        // Overlap: another session of the device, registered earlier,
        // covers the same wall-clock time.
        let slack = rules.overlap_slack_secs as i64 * HNS_PER_SEC;
        let mut over: Vec<(i64, i64)> = Vec::new();
        let mut with: Vec<Uuid> = Vec::new();
        for e in &self.ctx.earlier {
            let a = hns_between(started_at, e.wall_start).saturating_add(slack);
            let b = hns_between(started_at, e.wall_end).saturating_sub(slack);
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

        if self.unmeasured_n > 0 {
            evidence.insert(
                NOT_MEASURED,
                serde_json::json!({"segments": self.unmeasured_n, "why": self.why_unmeasured}),
            );
            raw.insert(NOT_MEASURED, self.unmeasured.finish());
        }
        let ended_by_input = self.ended_by_input;
        let locked_spans = self.locked_spans.finish();
        if !locked_spans.is_empty() {
            raw.insert(LOCKED, locked_spans);
        }
        let off_spans = self.off_spans.finish().union(&self.no_input.finish());
        let input_unknown = off_spans.clone();
        if !off_spans.is_empty() && !rules.accept_without_input {
            evidence.insert(
                INPUT_OFF,
                serde_json::json!({"segments_without_an_input_record": self.no_input_n}),
            );
            raw.insert(INPUT_OFF, off_spans);
        }
        let app_all = self.app_all.finish();
        let app_spans: BTreeMap<String, Spans> = std::mem::take(&mut self.app_spans)
            .into_iter()
            .map(|(k, v)| (k, v.finish()))
            .collect();
        if !app_all.is_empty() {
            raw.insert(BLOCKED_APP, app_all);
        }

        let mut injected_exempt: Option<(Spans, serde_json::Value)> = None;
        if self.inj_windows > 0 {
            let ev = serde_json::json!({"injected_events": self.inj_events, "of_events": self.inj_of,
                                        "windows": self.inj_windows,
                                        "window_seconds": rules.window_secs,
                                        "threshold_share": rules.injected_share});
            let spans = self.inj_spans.finish();
            if self.ctx.injected_exempt {
                injected_exempt = Some((spans, ev));
            } else {
                evidence.insert(INJECTED, ev);
                raw.insert(INJECTED, spans);
            }
        }
        if self.scr_windows > 0 {
            evidence.insert(
                SCRIPTED,
                serde_json::json!({"windows": self.scr_windows, "window_seconds": rules.window_secs,
                                   "press_gaps": self.scr_gaps,
                                   "lowest_variation": (self.lowest_cv * 10000.0).round() / 10000.0,
                                   "mean_gap_ms": (self.mean_at_lowest * 1000.0).round(),
                                   "threshold_variation": rules.scripted_cv}),
            );
            raw.insert(SCRIPTED, self.scr_spans.finish());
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
        let active = self.active.finish();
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
                let twice = self.claimed_total - coverage.total();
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
            if (reason == LOCKED || reason == INPUT_OFF) && ended_by_input > 0 {
                ev["stretches_ended_by_input"] = serde_json::json!(ended_by_input);
            }
            if reason == BLOCKED_APP {
                let mut apps: Vec<(String, i64)> = app_spans
                    .iter()
                    .map(|(name, v)| (name.clone(), v.intersect(&mine).total()))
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

        // Evidence only: injected input on a device that is exempt.
        if let Some((spans, mut ev)) = injected_exempt {
            let mine = spans.intersect(&coverage).minus(&claimed);
            if !mine.is_empty() {
                ev["exempt"] = serde_json::json!(true);
                let (spans, spans_truncated) = mine.longest(MAX_SIGNAL_SPANS);
                out.signals.push(Signal {
                    kind: INJECTED.to_owned(),
                    rejects: false,
                    hns: mine.total(),
                    spans,
                    spans_truncated,
                    evidence: ev,
                });
            }
        }

        // Evidence only: accepted time with pointer movement and not one
        // press for a long while.
        let pressing = self.pressing.finish();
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
        if self.outside + self.backwards + self.unreadable > 0 || merged_sets > 0 {
            let mut ev = serde_json::json!({"events_outside_their_segment": self.outside,
                                            "events_out_of_order": self.backwards,
                                            "unreadable_lines": self.unreadable});
            if merged_sets > 0 {
                ev["sets_too_fragmented_to_keep_exactly"] = serde_json::json!(merged_sets);
            }
            out.signals.push(Signal {
                kind: CLOCK_ANOMALIES.to_owned(),
                rejects: false,
                hns: 0,
                spans: Vec::new(),
                spans_truncated: false,
                evidence: ev,
            });
        }
        out
    }
}

/// Assess one session whose segments are all at hand.
pub fn assess(s: &SessionIn, rules: &Rules) -> Assessment {
    let mut a = Assessor::new(
        Ctx {
            started_at: s.started_at,
            logs_input: s.logs_input,
            earlier: s.earlier.clone(),
            apps: s.apps.clone(),
            enrolled_at: None,
            injected_exempt: false,
        },
        rules,
    );
    let mut order: Vec<&SegIn> = s.segs.iter().collect();
    order.sort_by_key(|g| (g.start, g.idx));
    for g in order {
        a.push(g);
    }
    a.finish()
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

    /// Stretches of input joined across gaps wider than the idle
    /// allowance could hide idle time: such a segment is not measured.
    #[test]
    fn a_segment_whose_input_was_joined_across_more_than_the_allowance_is_not_measured() {
        let rules = Rules::default();
        let allow = rules.idle_secs as i64 * S;
        let mut segs: Vec<SegIn> = (0..3).map(busy).collect();
        segs[1].facts.active_gap = allow;
        let s = session(segs.clone());
        let a = assess(&s, &rules);
        assert!(a.rejected.is_empty(), "{a:?}");
        segs[1].facts.active_gap = allow + 1;
        let s = session(segs);
        let a = assess(&s, &rules);
        assert_eq!(a.rejected[NOT_MEASURED], 10 * S);
        assert_eq!(
            signal(&a, NOT_MEASURED).evidence["why"]["input_too_scattered"],
            1,
            "{a:?}"
        );
        check_sums(&s, &a);
    }

    fn mark(t: i64, k: MarkKind) -> Mark {
        Mark { t, k, app: None }
    }

    /// Segment 0 with input only up to `until`, and no input record
    /// problems.
    fn busy_until(until: i64) -> SegIn {
        let mut g = busy(0);
        g.facts.active = vec![[0, until]];
        g.facts.pressing = g.facts.active.clone();
        g
    }

    fn signal<'a>(a: &'a Assessment, kind: &str) -> &'a Signal {
        a.signals
            .iter()
            .find(|s| s.kind == kind)
            .unwrap_or_else(|| panic!("no {kind} signal in {a:?}"))
    }

    /// A lock, a pause of the input record or a blind stretch whose
    /// closing event never arrives (the recorder crashed, the event was
    /// lost) must not cost the rest of the session when the person
    /// plainly went on working.
    #[test]
    fn a_stretch_that_is_never_closed_ends_at_the_input_that_contradicts_it() {
        for (open, reason) in [
            (MarkKind::Locked, LOCKED),
            (MarkKind::InputOff, INPUT_OFF),
            (MarkKind::Blind, INPUT_OFF),
        ] {
            let mut segs: Vec<SegIn> = (0..6).map(busy).collect();
            segs[0].facts.marks = vec![mark(5 * S, open)];
            let s = session(segs);
            let a = assess(&s, &Rules::default());
            let lost = a.rejected[reason];
            // It ends at the first input known to be more than the guard
            // after it began: a few seconds, not the 55 that remain.
            assert!(
                lost > CONTRADICTION_GUARD_HNS && lost <= 5 * S,
                "{open:?}: {lost}"
            );
            assert_eq!(a.accepted_hns, 60 * S - lost);
            assert_eq!(
                signal(&a, reason).evidence["stretches_ended_by_input"],
                1,
                "{open:?}"
            );
            check_sums(&s, &a);
        }
    }

    /// Injected input is what a tool that wanted the stretch over would
    /// send: it does not end a lock, a pause or a blind stretch, however
    /// much of it there is. Input a person made does, as before; and
    /// facts of version 1 that held injected input cannot tell the two
    /// apart, so none of their input ends a stretch.
    #[test]
    fn injected_input_does_not_end_a_stretch_that_is_never_closed() {
        for (open, reason) in [
            (MarkKind::Locked, LOCKED),
            (MarkKind::InputOff, INPUT_OFF),
            (MarkKind::Blind, INPUT_OFF),
        ] {
            let all_injected = |idx| {
                let mut g = busy(idx);
                g.facts.injected = g.facts.discrete;
                g.facts.genuine = Some(Vec::new());
                g
            };
            let rules = Rules {
                // The injected rule is not what is tested here.
                injected_min_events: u64::MAX,
                ..Rules::default()
            };

            let mut segs: Vec<SegIn> = (0..6).map(all_injected).collect();
            segs[0].facts.marks = vec![mark(5 * S, open)];
            let s = session(segs.clone());
            let a = assess(&s, &rules);
            assert_eq!(a.rejected[reason], 55 * S, "{open:?}: {a:?}");
            assert!(
                signal(&a, reason)
                    .evidence
                    .get("stretches_ended_by_input")
                    .is_none_or(|n| n == 0),
                "{open:?}"
            );
            check_sums(&s, &a);

            // A person's key in segment 3 ends it there.
            segs[3].facts.genuine = Some(vec![[32 * S, 33 * S]]);
            let s = session(segs.clone());
            let a = assess(&s, &rules);
            assert_eq!(a.rejected[reason], 27 * S, "{open:?}: {a:?}");
            assert_eq!(signal(&a, reason).evidence["stretches_ended_by_input"], 1);
            check_sums(&s, &a);

            // Version 1 facts: no `genuine`, injected input present.
            for g in &mut segs {
                g.facts.genuine = None;
            }
            let s = session(segs);
            let a = assess(&s, &rules);
            assert_eq!(a.rejected[reason], 55 * S, "{open:?}: v1 facts");
            check_sums(&s, &a);
        }
    }

    #[test]
    fn a_stretch_that_is_never_closed_and_never_contradicted_runs_to_the_end() {
        for (open, reason) in [
            (MarkKind::Locked, LOCKED),
            (MarkKind::InputOff, INPUT_OFF),
            (MarkKind::Blind, INPUT_OFF),
        ] {
            // Input stops before the stretch begins.
            let mut segs = vec![busy_until(4 * S)];
            segs.extend((1..6).map(quiet));
            segs[0].facts.marks = vec![mark(5 * S, open)];
            let s = session(segs);
            let a = assess(&s, &Rules::default());
            assert_eq!(a.rejected[reason], 55 * S, "{open:?}");
            assert!(signal(&a, reason)
                .evidence
                .get("stretches_ended_by_input")
                .is_none());
            check_sums(&s, &a);

            // Input in the first moments after the event does not
            // contradict it: a key already on its way down when the
            // screen locks is not evidence that it never locked.
            let mut segs = vec![busy_until(5 * S + CONTRADICTION_GUARD_HNS)];
            segs.extend((1..6).map(quiet));
            segs[0].facts.marks = vec![mark(5 * S, open)];
            let s = session(segs);
            let a = assess(&s, &Rules::default());
            assert_eq!(a.rejected[reason], 55 * S, "{open:?}");
            check_sums(&s, &a);
        }
    }

    /// The closing event is believed over the input: input during a lock
    /// that does end with an unlock does not shorten it.
    #[test]
    fn a_stretch_that_is_closed_runs_to_its_closing_event_whatever_the_input() {
        let mut segs: Vec<SegIn> = (0..6).map(busy).collect();
        segs[0].facts.marks = vec![mark(5 * S, MarkKind::Locked)];
        segs[4].facts.marks = vec![mark(45 * S, MarkKind::Unlocked)];
        let s = session(segs);
        let a = assess(&s, &Rules::default());
        assert_eq!(a.rejected[LOCKED], 40 * S);
        assert!(signal(&a, LOCKED)
            .evidence
            .get("stretches_ended_by_input")
            .is_none());
    }

    /// A second lock after a contradicted one is a new stretch: the
    /// first ended at the input, the second runs to its unlock.
    #[test]
    fn a_new_stretch_after_a_contradicted_one_is_counted_by_itself() {
        let mut segs: Vec<SegIn> = (0..6).map(busy).collect();
        segs[0].facts.marks = vec![mark(5 * S, MarkKind::Locked)];
        segs[3].facts.marks = vec![mark(32 * S, MarkKind::Locked)];
        segs[4].facts.marks = vec![mark(44 * S, MarkKind::Unlocked)];
        let s = session(segs);
        let a = assess(&s, &Rules::default());
        let lost = a.rejected[LOCKED];
        assert!(lost > 12 * S && lost <= 17 * S, "{lost}");
        assert_eq!(signal(&a, LOCKED).evidence["stretches_ended_by_input"], 1);
        check_sums(&s, &a);
    }

    fn assess_as(
        s: &SessionIn,
        enrolled_at: Option<DateTime<Utc>>,
        injected_exempt: bool,
    ) -> Assessment {
        let rules = Rules::default();
        let mut a = Assessor::new(
            Ctx {
                started_at: s.started_at,
                logs_input: s.logs_input,
                earlier: s.earlier.clone(),
                apps: s.apps.clone(),
                enrolled_at,
                injected_exempt,
            },
            &rules,
        );
        for g in &s.segs {
            a.push(g);
        }
        a.finish()
    }

    #[test]
    fn time_before_the_device_was_enrolled_is_rejected() {
        let s = session((0..60).map(busy).collect());
        // Enrolled five minutes into what the session claims.
        let enrolled = t0() + chrono::Duration::seconds(300);
        let a = assess_as(&s, Some(enrolled), false);
        let slack = Rules::default().wall_clock_slack_secs as i64;
        // Segments that start more than the slack before enrollment.
        let early = (0..60).filter(|i| 300 - i * 10 > slack).count() as i64;
        assert!(early > 0);
        assert_eq!(a.rejected[BEFORE_ENROLLMENT], early * 10 * S);
        assert_eq!(a.accepted_hns, (60 - early) * 10 * S);
        let sig = signal(&a, BEFORE_ENROLLMENT);
        assert!(sig.rejects);
        check_sums(&s, &a);

        // Enrolled before the session: nothing of the kind. A clock a
        // little off (within the slack) is not held against the device.
        for at in [
            t0() - chrono::Duration::days(1),
            t0() + chrono::Duration::seconds(slack),
        ] {
            let a = assess_as(&s, Some(at), false);
            assert!(!a.rejected.contains_key(BEFORE_ENROLLMENT), "{at}");
            assert_eq!(a.accepted_hns, 600 * S);
        }
    }

    /// A device an administrator exempted (it is driven by a tool that
    /// injects input, and that is known) keeps its time; the signal
    /// stays, as evidence, and says that it was exempted.
    #[test]
    fn an_exempted_device_keeps_time_with_injected_input_and_the_signal_says_so() {
        let mut segs: Vec<SegIn> = (0..12).map(busy).collect();
        for g in &mut segs[6..12] {
            g.facts.injected = 10;
        }
        let s = session(segs);
        let a = assess_as(&s, None, false);
        assert_eq!(a.rejected[INJECTED], 60 * S);
        assert!(signal(&a, INJECTED).rejects);

        let a = assess_as(&s, None, true);
        assert!(a.rejected.is_empty(), "{a:?}");
        assert_eq!(a.accepted_hns, 120 * S);
        let sig = signal(&a, INJECTED);
        assert!(!sig.rejects);
        assert_eq!(sig.hns, 60 * S);
        assert_eq!(sig.evidence["exempt"], true);
        check_sums(&s, &a);
    }

    /// The assessor's memory does not grow with the session. A session
    /// of the largest size the server takes, built to keep every set as
    /// fragmented as it can be: isolated segments, each with a lock, a
    /// pause, a blind stretch and a different application, replayed,
    /// ahead of the clock, not measured in turn.
    #[test]
    fn a_hostile_session_of_the_largest_size_is_assessed_in_bounded_memory() {
        const SEGMENTS: i32 = 100_000;
        let rules = Rules::default();
        let mut a = Assessor::new(
            Ctx {
                started_at: t0(),
                logs_input: true,
                earlier: Vec::new(),
                apps: AppPolicy::default(),
                enrolled_at: Some(t0() + chrono::Duration::days(365)),
                injected_exempt: false,
            },
            &rules,
        );
        let mut peak = 0;
        let mut claimed = 0i64;
        for i in 0..SEGMENTS {
            // 4 s of every 10: no two segments touch.
            let start = i as i64 * 10 * S;
            let dur = 4 * S;
            let mut f = Facts {
                measured: i % 7 != 0,
                ..Facts::default()
            };
            f.active = vec![[start, start + S / 2], [start + 3 * S, start + 4 * S - 1]];
            f.pressing = f.active.clone();
            f.inputs = 4;
            f.discrete = 4;
            f.injected = (i % 3) as u64 * 2;
            f.marks = vec![
                Mark {
                    t: start,
                    k: MarkKind::Focus,
                    app: Some(format!("app-{i}.exe")),
                },
                mark(start + S, MarkKind::Locked),
                mark(start + S + 1, MarkKind::InputOff),
                mark(start + S + 2, MarkKind::Blind),
                mark(start + 2 * S, MarkKind::Unlocked),
                mark(start + 2 * S + 1, MarkKind::InputOn),
                mark(start + 2 * S + 2, MarkKind::Restored),
            ];
            a.push(&SegIn {
                idx: i,
                start,
                dur,
                uploaded_at: (i % 5 != 0).then(|| t0() - chrono::Duration::hours(1)),
                events_status: Some(if i % 11 == 0 { "paused" } else { "ok" }.into()),
                facts: f,
                replay_of: (i % 13 == 0).then(|| (Uuid::nil(), i)),
            });
            claimed += dur;
            peak = peak.max(a.spans_held());
        }
        // The six sets of whole segments hold at most one span for each
        // segment. Every other set holds at most MAX_SET_SPANS (twice
        // that for a moment, before it folds), the named applications
        // together one more such set. 16 bytes a span: some tens of
        // megabytes at the very most, for the largest session there is.
        let bound = 6 * SEGMENTS as usize + 12 * 2 * MAX_SET_SPANS;
        assert!(
            peak <= bound,
            "{peak} spans held at the peak, bound {bound}"
        );
        let out = a.finish();
        // Coarser sets never accept more: every second is still either
        // accepted or rejected, once.
        assert_eq!(out.accepted_hns + out.rejected_hns(), claimed);
        assert!(out.accepted_hns >= 0);
        let signals = serde_json::to_vec(&out.signals).unwrap().len();
        assert!(signals < 256 * 1024, "{signals} bytes of signals");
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
