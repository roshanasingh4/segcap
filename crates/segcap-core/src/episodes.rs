//! Episodes: cuts an exported session into stretches of continuous work,
//! and labels the stretches in between. Specified in `docs/dataset.md`.
//!
//! The session's video timeline, from the start of the first clip to the
//! end of the last, is partitioned into spans. Nothing is left out and
//! nothing is deleted: a span that is not work is still a line, with a
//! `kind` that says why.
//!
//! | kind | meaning |
//! | --- | --- |
//! | `active` | input is arriving and the primary application (or an unknown one) has focus |
//! | `away` | input is arriving and another application has focus |
//! | `idle` | no input for at least the idle threshold |
//! | `input_paused` | the user paused input logging |
//! | `input_blind` | the recorder's hooks received no input although there was some |
//! | `locked` | the workstation was locked |
//! | `redacted` | the recorder left something out on purpose (`reason` says why) |
//! | `gap` | no video between two clips |
//!
//! Like the action reducer this is a streaming state machine over the
//! events of `events.jsonl`, with the reduced actions fed in between, and
//! it never looks at pixels. That is also its limit: an `idle` span is
//! a stretch without *input*. Whether the screen was still (the person
//! left) or busy (a render, a playback review) cannot be told here.

use crate::actions::{ActionKind, Injected, RawEvent, MAX_APP_CHARS};
use crate::model::{Hns, InputEventKind, HNS_PER_SEC};
use serde::Serialize;
use std::collections::BTreeMap;

/// No input for this long starts an `idle` span, unless the caller asks
/// for another value.
pub const DEFAULT_IDLE_GAP_HNS: Hns = 30 * HNS_PER_SEC;
/// The idle threshold cannot be set below this.
pub const MIN_IDLE_GAP_HNS: Hns = HNS_PER_SEC;
/// An episode at least this long gets the full length factor of the
/// quality score.
pub const QUALITY_FULL_LENGTH_HNS: Hns = 10 * HNS_PER_SEC;
/// An episode with at least this many actions per minute gets the full
/// activity term of the quality score.
pub const QUALITY_FULL_ACTIONS_PER_MINUTE: f64 = 6.0;
/// Weights of the three terms of the quality score. They add up to 1.
pub const QUALITY_WEIGHT_FOCUS: f64 = 0.4;
pub const QUALITY_WEIGHT_ACTIVITY: f64 = 0.3;
pub const QUALITY_WEIGHT_COMPLETENESS: f64 = 0.3;
/// Applications listed per episode; time in any further one is summed
/// under [`OTHER_APPS`].
pub const MAX_EPISODE_APPS: usize = 16;
/// Applications considered when choosing the primary one.
pub const MAX_SESSION_APPS: usize = 1024;
/// `app_share` key for time when the focused application is not known.
pub const UNKNOWN_APP: &str = "(unknown)";
pub const OTHER_APPS: &str = "(other)";

/// The settings episodes were cut with, as recorded in the manifest.
#[derive(Debug, Clone, PartialEq, Serialize, serde::Deserialize)]
pub struct EpisodeThresholds {
    pub idle_gap_hns: Hns,
    pub quality_full_length_hns: Hns,
    pub quality_full_actions_per_minute: f64,
    pub quality_weight_focus: f64,
    pub quality_weight_activity: f64,
    pub quality_weight_completeness: f64,
}

impl EpisodeThresholds {
    pub fn current(idle_gap_hns: Hns) -> Self {
        Self {
            idle_gap_hns,
            quality_full_length_hns: QUALITY_FULL_LENGTH_HNS,
            quality_full_actions_per_minute: QUALITY_FULL_ACTIONS_PER_MINUTE,
            quality_weight_focus: QUALITY_WEIGHT_FOCUS,
            quality_weight_activity: QUALITY_WEIGHT_ACTIVITY,
            quality_weight_completeness: QUALITY_WEIGHT_COMPLETENESS,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SpanKind {
    Active,
    Away,
    Idle,
    InputPaused,
    InputBlind,
    Locked,
    /// Between `redaction_started` and `redaction_ended`.
    Redacted,
    Gap,
}

impl SpanKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Away => "away",
            Self::Idle => "idle",
            Self::InputPaused => "input_paused",
            Self::InputBlind => "input_blind",
            Self::Locked => "locked",
            Self::Redacted => "redacted",
            Self::Gap => "gap",
        }
    }

    /// True for the kinds during which input could not be observed, so
    /// that its absence means nothing.
    fn unobserved(self) -> bool {
        matches!(
            self,
            Self::InputPaused | Self::InputBlind | Self::Locked | Self::Redacted
        )
    }
}

/// What the segmenter needs to know about an action to count it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActionFacts {
    pub kind: ActionKind,
    pub injected: Injected,
    /// The action's pointer position is known to be off the recorded
    /// monitor (`on_screen` is false).
    pub off_screen: bool,
}

impl ActionFacts {
    /// An action with nothing remarkable about it.
    pub fn plain(kind: ActionKind) -> Self {
        Self {
            kind,
            injected: Injected::None,
            off_screen: false,
        }
    }
}

/// One line of `episodes.jsonl`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Episode {
    /// Position in `episodes.jsonl`, from 0.
    pub episode: u64,
    pub kind: SpanKind,
    pub t_start_hns: Hns,
    pub t_end_hns: Hns,
    pub duration_hns: Hns,
    /// The clip the span lies in; `null` for a `gap`.
    pub clip: Option<u32>,
    /// Session-wide index of the frame on screen when the span starts,
    /// and of the last frame that starts before it ends.
    pub first_frame: Option<u64>,
    pub last_frame: Option<u64>,
    /// Actions that start in the span.
    pub actions: u64,
    pub actions_by_type: BTreeMap<&'static str, u64>,
    /// Of `actions`, those made at least in part from input the recorder
    /// flagged as injected (`injected` is `some` or `all`).
    pub injected_actions: u64,
    /// Of `actions`, those whose pointer position is known to be off the
    /// recorded monitor (`on_screen` is false).
    pub off_screen_actions: u64,
    pub actions_per_minute: f64,
    /// Share of the span's time by focused application, adding up to 1
    /// (empty for a `gap` and for a span of no duration).
    pub app_share: BTreeMap<String, f64>,
    /// The span is cut off by missing video at its start or its end.
    pub touches_gap: bool,
    /// The span is cut off by a pause of input logging.
    pub touches_input_paused: bool,
    /// The span is cut off by a stretch in which the recorder's hooks
    /// received no input (`input_blind`).
    pub touches_input_blind: bool,
    /// For a `gap`: why there is no video (`gap`, `video_gap` or
    /// `time_discontinuity`). For a `redacted` span: the reason of the
    /// redaction (`password_field`, `blocked_app`, ...).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<&'static str>,
    /// 0 to 1; 0 for every kind but `active` and `away`.
    pub quality: f64,
}

/// What the segmenter needs to know about one clip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EpisodeClip {
    pub start_hns: Hns,
    pub end_hns: Hns,
    /// Segments are missing between the previous clip and this one.
    pub after_gap: bool,
    /// The previous clip does not end on the tick this one starts.
    pub after_hole: bool,
    /// That hole is one the recorder declared with a `video_gap` event:
    /// frames were dropped, but the recorder kept running and its events
    /// from the hole are in the export.
    pub after_video_gap: bool,
}

fn round4(x: f64) -> f64 {
    (x * 10_000.0).round() / 10_000.0
}

fn app_label(app: &str) -> String {
    app.chars().take(MAX_APP_CHARS).collect()
}

// ---------------------------------------------------------------------------
// The primary application
// ---------------------------------------------------------------------------

/// Adds up how long each application had focus while video was running,
/// to name the session's primary application: the one with the most.
#[derive(Debug, Default)]
pub struct FocusTotals {
    current: Option<String>,
    last: Option<(u32, Hns)>,
    totals: BTreeMap<String, Hns>,
}

impl FocusTotals {
    pub fn event(&mut self, e: &RawEvent) {
        if let (Some(app), Some((clip, t)), Some(now)) = (&self.current, self.last, e.clip) {
            // Only time inside one clip counts: across a hole nobody knows
            // what had focus.
            if clip == now && e.t_hns > t {
                if let Some(total) = self.totals.get_mut(app) {
                    *total = total.saturating_add(e.t_hns.saturating_sub(t));
                }
            }
        }
        self.last = e.clip.map(|c| (c, e.t_hns));
        if let Some(InputEventKind::FocusChange { app, .. }) = &e.kind {
            let app = app_label(app);
            if self.totals.len() < MAX_SESSION_APPS || self.totals.contains_key(&app) {
                self.totals.entry(app.clone()).or_insert(0);
                self.current = Some(app);
            } else {
                self.current = None;
            }
        }
    }

    /// The application with the most focused time; of several with the
    /// same, the first by name. `None` if focus was never reported.
    pub fn primary(&self) -> Option<String> {
        self.totals
            .iter()
            .max_by(|a, b| a.1.cmp(b.1).then_with(|| b.0.cmp(a.0)))
            .map(|(app, _)| app.clone())
    }
}

// ---------------------------------------------------------------------------
// The segmenter
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
struct Acc {
    actions: u64,
    injected: u64,
    off_screen: u64,
    by_type: BTreeMap<&'static str, u64>,
    app_time: BTreeMap<String, Hns>,
}

impl Acc {
    fn absorb(&mut self, other: Acc) {
        self.actions += other.actions;
        self.injected += other.injected;
        self.off_screen += other.off_screen;
        for (k, n) in other.by_type {
            *self.by_type.entry(k).or_insert(0) += n;
        }
        for (app, t) in other.app_time {
            self.add_time(&app, t);
        }
    }

    fn add_time(&mut self, app: &str, t: Hns) {
        if let Some(total) = self.app_time.get_mut(app) {
            *total = total.saturating_add(t);
        } else if self.app_time.len() < MAX_EPISODE_APPS || app == OTHER_APPS {
            self.app_time.insert(app.to_string(), t);
        } else {
            let other = self.app_time.entry(OTHER_APPS.to_string()).or_insert(0);
            *other = other.saturating_add(t);
        }
    }

    fn count(&mut self, a: ActionFacts) {
        self.actions += 1;
        self.injected += u64::from(a.injected != Injected::None);
        self.off_screen += u64::from(a.off_screen);
        *self.by_type.entry(a.kind.as_str()).or_insert(0) += 1;
    }
}

/// The span being built inside the current clip.
#[derive(Debug)]
struct Open {
    kind: SpanKind,
    /// For a `redacted` span: why.
    reason: Option<&'static str>,
    start: Hns,
    /// Time of the last activity (or `start`). What lies after it is the
    /// tail: it becomes an `idle` span if it grows long enough, and part
    /// of this span otherwise.
    anchor: Hns,
    /// Up to where focused time has been added up.
    clock: Hns,
    /// Something happened in the part before the anchor.
    eventful: bool,
    /// What cuts the span off at its start.
    starting: Cut,
    committed: Acc,
    tail: Acc,
}

/// What cuts a span off at one of its ends, if anything: missing video,
/// a pause of input logging, or input the hooks did not receive.
#[derive(Debug, Clone, Copy, Default)]
struct Cut {
    gap: bool,
    paused: bool,
    blind: bool,
}

impl Cut {
    fn or(self, other: Cut) -> Cut {
        Cut {
            gap: self.gap || other.gap,
            paused: self.paused || other.paused,
            blind: self.blind || other.blind,
        }
    }

    /// How a span is cut off where it borders one of kind `far`.
    fn towards(far: SpanKind) -> Cut {
        Cut {
            gap: false,
            paused: far == SpanKind::InputPaused,
            blind: far == SpanKind::InputBlind,
        }
    }
}

pub struct Segmenter<'a> {
    idle: Hns,
    clips: &'a [EpisodeClip],
    /// Segments are missing after the last clip.
    trailing_gap: bool,
    primary: Option<&'a str>,
    /// (first, last) session frame of a span of clip `.0` from `.1` to `.2`.
    frames: &'a dyn Fn(u32, Hns, Hns) -> (u64, u64),
    app: Option<String>,
    paused: bool,
    /// Between `input_blind` and `input_restored`.
    blind: bool,
    /// Between `session_locked` and `session_unlocked`.
    locked: bool,
    /// Between `redaction_started` and `redaction_ended`: the reason.
    redacted: Option<&'static str>,
    cur: usize,
    /// `None` while in the hole after clip `cur`.
    open: Option<Open>,
    hole: Acc,
    emitted: u64,
    by_kind: BTreeMap<&'static str, u64>,
}

impl<'a> Segmenter<'a> {
    /// `clips` must not be empty.
    pub fn new(
        idle_gap_hns: Hns,
        clips: &'a [EpisodeClip],
        trailing_gap: bool,
        primary: Option<&'a str>,
        frames: &'a dyn Fn(u32, Hns, Hns) -> (u64, u64),
    ) -> Self {
        let mut s = Self {
            idle: idle_gap_hns.max(MIN_IDLE_GAP_HNS),
            clips,
            trailing_gap,
            primary,
            frames,
            app: None,
            paused: false,
            blind: false,
            locked: false,
            redacted: None,
            cur: 0,
            open: None,
            hole: Acc::default(),
            emitted: 0,
            by_kind: BTreeMap::new(),
        };
        s.open_clip();
        s
    }

    /// Spans written so far, by kind.
    pub fn by_kind(&self) -> &BTreeMap<&'static str, u64> {
        &self.by_kind
    }

    fn class(&self) -> SpanKind {
        match (&self.app, self.primary) {
            (Some(app), Some(primary)) if app != primary => SpanKind::Away,
            _ => SpanKind::Active,
        }
    }

    /// The kind of span the state calls for. A lock hides everything
    /// else; a redaction (the recorder left something out on purpose)
    /// outranks a pause the person chose, which outranks hooks that went
    /// blind.
    fn kind_now(&self) -> SpanKind {
        if self.locked {
            SpanKind::Locked
        } else if self.redacted.is_some() {
            SpanKind::Redacted
        } else if self.paused {
            SpanKind::InputPaused
        } else if self.blind {
            SpanKind::InputBlind
        } else {
            self.class()
        }
    }

    /// True while input cannot be observed.
    fn unobserved(&self) -> bool {
        self.locked || self.paused || self.blind || self.redacted.is_some()
    }

    fn start_span(&mut self, t: Hns, starting: Cut) {
        let kind = self.kind_now();
        self.open = Some(Open {
            kind,
            reason: self.redacted.filter(|_| kind == SpanKind::Redacted),
            start: t,
            anchor: t,
            clock: t,
            eventful: false,
            starting,
            committed: Acc::default(),
            tail: Acc::default(),
        });
    }

    fn open_clip(&mut self) {
        let Some(clip) = self.clips.get(self.cur) else {
            return;
        };
        let starting = Cut {
            gap: clip.after_gap,
            ..Cut::default()
        };
        self.start_span(clip.start_hns, starting);
    }

    /// Change the pause, blind, lock or redaction state at `t`. If that
    /// changes what kind of span is running (or why a redacted one is),
    /// the open one ends there and the next begins.
    fn set_state(&mut self, t: Hns, change: impl FnOnce(&mut Self), out: &mut Vec<Episode>) {
        let before = self.kind_now();
        let why = self.redacted;
        change(self);
        let after = self.kind_now();
        if after != before || (after == SpanKind::Redacted && self.redacted != why) {
            self.close(t, Cut::towards(after), out);
            self.start_span(t, Cut::towards(before));
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn emit(
        &mut self,
        kind: SpanKind,
        clip: Option<u32>,
        start: Hns,
        end: Hns,
        acc: Acc,
        cut: Cut,
        reason: Option<&'static str>,
        out: &mut Vec<Episode>,
    ) {
        let Cut { gap, paused, blind } = cut;
        let duration = end.saturating_sub(start).max(0);
        let frames = clip.map(|c| (self.frames)(c, start, end));
        let per = |t: Hns| {
            if duration > 0 {
                t as f64 / duration as f64
            } else {
                0.0
            }
        };
        let actions_per_minute = per(60 * HNS_PER_SEC) * acc.actions as f64;
        let quality = match kind {
            SpanKind::Active | SpanKind::Away => {
                let time = |app: &str| acc.app_time.get(app).copied().unwrap_or(0);
                // Focus that was never reported counts as half.
                let focus = per(self.primary.map_or(0, time)) + 0.5 * per(time(UNKNOWN_APP));
                let activity = (actions_per_minute / QUALITY_FULL_ACTIONS_PER_MINUTE).min(1.0);
                let complete = 1.0 - 0.5 * f64::from(gap) - 0.5 * f64::from(paused);
                let length = (duration as f64 / QUALITY_FULL_LENGTH_HNS as f64).min(1.0);
                length
                    * (QUALITY_WEIGHT_FOCUS * focus.min(1.0)
                        + QUALITY_WEIGHT_ACTIVITY * activity
                        + QUALITY_WEIGHT_COMPLETENESS * complete)
            }
            _ => 0.0,
        };
        *self.by_kind.entry(kind.as_str()).or_insert(0) += 1;
        out.push(Episode {
            episode: self.emitted,
            kind,
            t_start_hns: start,
            t_end_hns: end,
            duration_hns: duration,
            clip,
            first_frame: frames.map(|f| f.0),
            last_frame: frames.map(|f| f.1),
            actions: acc.actions,
            actions_by_type: acc.by_type,
            injected_actions: acc.injected,
            off_screen_actions: acc.off_screen,
            actions_per_minute: round4(actions_per_minute),
            app_share: acc
                .app_time
                .iter()
                .filter(|(_, &t)| t > 0)
                .map(|(app, &t)| (app.clone(), round4(per(t))))
                .collect(),
            touches_gap: gap,
            touches_input_paused: paused,
            touches_input_blind: blind,
            reason,
            quality: round4(quality),
        });
        self.emitted += 1;
    }

    /// Add the time up to `t` to the open span, under the focused app.
    fn advance(&mut self, t: Hns) {
        let app = self.app.as_deref().unwrap_or(UNKNOWN_APP);
        if let Some(o) = &mut self.open {
            if t > o.clock {
                o.tail.add_time(app, t.saturating_sub(o.clock));
                o.clock = t;
            }
        }
    }

    /// Decide what the tail of the open span is, now that it ends at `t`
    /// (by activity, or because the span itself ends). Returns the span
    /// with the tail folded in, or `None` if the tail was idle and both
    /// parts have been written.
    fn settle(&mut self, t: Hns, ending: Cut, out: &mut Vec<Episode>) -> Option<Open> {
        self.advance(t);
        let mut o = self.open.take()?;
        let clip = Some(self.cur as u32);
        if !o.kind.unobserved() && t.saturating_sub(o.anchor) >= self.idle {
            if o.anchor > o.start || o.eventful {
                let starting = o.starting;
                self.emit(
                    o.kind,
                    clip,
                    o.start,
                    o.anchor,
                    o.committed,
                    starting,
                    None,
                    out,
                );
                o.starting = Cut::default();
            }
            let cut = o.starting.or(ending);
            self.emit(SpanKind::Idle, clip, o.anchor, t, o.tail, cut, None, out);
            return None;
        }
        let tail = std::mem::take(&mut o.tail);
        o.committed.absorb(tail);
        o.anchor = t;
        Some(o)
    }

    /// Something happened at `t`: the open span is not idle there. With
    /// `input`, what happened was the person's input.
    fn activity(&mut self, t: Hns, input: bool, out: &mut Vec<Episode>) {
        match self.settle(t, Cut::default(), out) {
            Some(o) => self.open = Some(o),
            None => self.start_span(t, Cut::default()),
        }
        if let Some(o) = &mut self.open {
            o.eventful |= input;
        }
    }

    /// End the open span at `t`.
    fn close(&mut self, t: Hns, ending: Cut, out: &mut Vec<Episode>) {
        let Some(o) = self.settle(t, ending, out) else {
            return;
        };
        if t > o.start || o.eventful || o.committed.actions > 0 {
            let clip = Some(self.cur as u32);
            let cut = o.starting.or(ending);
            self.emit(o.kind, clip, o.start, t, o.committed, cut, o.reason, out);
        }
    }

    /// Leave the current clip: close its last span and enter the hole
    /// (possibly empty) that follows it.
    fn leave_clip(&mut self, out: &mut Vec<Episode>) {
        let Some(clip) = self.clips.get(self.cur) else {
            return;
        };
        let gap = match self.clips.get(self.cur + 1) {
            Some(next) => next.after_gap,
            None => self.trailing_gap,
        };
        let ending = Cut {
            gap,
            ..Cut::default()
        };
        self.close(clip.end_hns, ending, out);
        let next = self.clips.get(self.cur + 1);
        if next.is_some_and(|n| (n.after_gap || n.after_hole) && !n.after_video_gap) {
            // Focus may move while nothing is recorded. What is known
            // after the hole is only what an event stamped inside it says.
            self.app = None;
            // The same goes for an unlock or the return of input, which
            // may be among the events that are missing. Assuming either
            // state still holds would label the rest of the session with
            // it. (Across a hole the recorder declared with `video_gap`
            // it kept running, and its events are all there.)
            self.locked = false;
            self.blind = false;
            self.redacted = None;
        }
    }

    /// Move on to clip `to`, writing whatever lies between.
    fn enter_clip(&mut self, to: usize, out: &mut Vec<Episode>) {
        while self.cur < to && self.cur + 1 < self.clips.len() {
            if self.open.is_some() {
                self.leave_clip(out);
            }
            let (prev, next) = (self.clips[self.cur], self.clips[self.cur + 1]);
            let hole = std::mem::take(&mut self.hole);
            if next.after_gap || next.after_hole || hole.actions > 0 {
                let reason = if next.after_gap {
                    "gap"
                } else if next.after_video_gap {
                    "video_gap"
                } else {
                    "time_discontinuity"
                };
                let (s, e) = (prev.end_hns, next.start_hns.max(prev.end_hns));
                let cut = Cut::default();
                self.emit(SpanKind::Gap, None, s, e, hole, cut, Some(reason), out);
            }
            self.cur += 1;
            self.open_clip();
        }
    }

    /// Feed the next event of `events.jsonl`.
    pub fn event(&mut self, e: &RawEvent, out: &mut Vec<Episode>) {
        let last = self.clips.len().saturating_sub(1);
        match e.clip {
            Some(c) => self.enter_clip((c as usize).min(last), out),
            None => {
                // Outside every clip. Before the first clip or after the
                // last one, it is counted with that clip. Otherwise it is
                // in the hole after the last clip that starts at or before
                // it. That need not be the current clip: clips without a
                // single event may lie in between, and are passed first.
                let started = self.clips.partition_point(|c| c.start_hns <= e.t_hns);
                if let Some(k) = started.checked_sub(1) {
                    self.enter_clip(k, out);
                    if self.open.is_some() && self.cur == k && k < last {
                        self.leave_clip(out);
                    }
                }
            }
        }
        let Some(clip) = self.clips.get(self.cur) else {
            return;
        };
        if self.open.is_none() {
            // In a hole. Only focus and the state of the session are
            // worth remembering.
            match &e.kind {
                Some(InputEventKind::FocusChange { app, .. }) => {
                    self.app = Some(app_label(app));
                }
                Some(InputEventKind::SessionLocked) => self.locked = true,
                Some(InputEventKind::SessionUnlocked) => self.locked = false,
                Some(InputEventKind::InputBlind { .. }) => self.blind = true,
                Some(InputEventKind::InputRestored) => self.blind = false,
                Some(InputEventKind::RedactionStarted { reason, .. }) => {
                    self.redacted = Some(reason.as_str());
                }
                Some(InputEventKind::RedactionEnded { .. }) => self.redacted = None,
                _ => {}
            }
            return;
        }
        let t = e.t_hns.clamp(clip.start_hns, clip.end_hns);
        match &e.kind {
            Some(
                InputEventKind::MouseMove { .. }
                | InputEventKind::MouseButton { .. }
                | InputEventKind::MouseWheel { .. }
                | InputEventKind::Key { .. },
            ) => {
                // While input cannot be observed, the little that
                // arrives says nothing about activity.
                if !self.unobserved() {
                    self.activity(t, true, out);
                }
            }
            Some(InputEventKind::FocusChange { app, .. }) => {
                self.advance(t);
                let before = self.class();
                self.app = Some(app_label(app));
                if !self.unobserved() && self.class() != before {
                    // Switching to or from the primary application is
                    // activity, and starts a new span.
                    self.activity(t, false, out);
                    self.close(t, Cut::default(), out);
                    self.start_span(t, Cut::default());
                }
            }
            Some(InputEventKind::InputLogging { enabled }) => {
                let paused = !*enabled;
                self.set_state(t, |s| s.paused = paused, out);
            }
            Some(InputEventKind::InputBlind { .. }) => {
                self.set_state(t, |s| s.blind = true, out);
            }
            Some(InputEventKind::InputRestored) => {
                self.set_state(t, |s| s.blind = false, out);
            }
            Some(InputEventKind::SessionLocked) => {
                self.set_state(t, |s| s.locked = true, out);
            }
            Some(InputEventKind::SessionUnlocked) => {
                self.set_state(t, |s| s.locked = false, out);
            }
            Some(InputEventKind::RedactionStarted { reason, .. }) => {
                let why = reason.as_str();
                self.set_state(t, |s| s.redacted = Some(why), out);
            }
            Some(InputEventKind::RedactionEnded { .. }) => {
                self.set_state(t, |s| s.redacted = None, out);
            }
            // Context that does not cut the session and is not the
            // person's input: geometry, the pointer changing monitors
            // (its movement is in the events around it), the audio
            // device, a declared hole in the video (the clips say where
            // the video stops), a count of redacted input (the redaction
            // events say when), and kinds this build does not know.
            Some(
                InputEventKind::DisplayGeometry(_)
                | InputEventKind::PointerMonitor { .. }
                | InputEventKind::AudioEndpoint { .. }
                | InputEventKind::VideoGap { .. }
                | InputEventKind::InputRedacted { .. }
                | InputEventKind::Unknown,
            )
            | None => self.advance(t),
        }
    }

    /// Count an action whose first event was the last one fed. Returns
    /// the index of the episode it belongs to.
    pub fn action(&mut self, a: ActionFacts) -> u64 {
        match &mut self.open {
            Some(o) => {
                o.committed.count(a);
                o.eventful = true;
            }
            None => self.hole.count(a),
        }
        self.emitted
    }

    /// The events have ended: write the rest.
    pub fn finish(mut self, out: &mut Vec<Episode>) -> BTreeMap<&'static str, u64> {
        self.enter_clip(self.clips.len().saturating_sub(1), out);
        self.leave_clip(out);
        self.by_kind
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::MouseButton;

    const S: Hns = HNS_PER_SEC;

    fn clip(start: Hns, end: Hns, after_gap: bool) -> EpisodeClip {
        EpisodeClip {
            start_hns: start * S,
            end_hns: end * S,
            after_gap,
            after_hole: start > 0,
            after_video_gap: false,
        }
    }

    /// 10 frames per second, numbered through the clips.
    fn frames_for(clips: &[EpisodeClip]) -> impl Fn(u32, Hns, Hns) -> (u64, u64) + '_ {
        move |c, start, end| {
            let first: u64 = clips[..c as usize]
                .iter()
                .map(|k| ((k.end_hns - k.start_hns) / (S / 10)) as u64)
                .sum();
            let at = |t: Hns| first + ((t - clips[c as usize].start_hns) / (S / 10)) as u64;
            (at(start), at((end - 1).max(start)))
        }
    }

    struct Feed {
        clips: Vec<EpisodeClip>,
        events: Vec<(RawEvent, Vec<ActionKind>)>,
    }

    impl Feed {
        fn new(clips: Vec<EpisodeClip>) -> Self {
            Self {
                clips,
                events: Vec::new(),
            }
        }

        fn push(&mut self, t: Hns, kind: InputEventKind) -> &mut Self {
            let clip = self
                .clips
                .iter()
                .position(|c| c.start_hns <= t && t < c.end_hns)
                .map(|c| c as u32);
            let e = RawEvent {
                i: self.events.len() as u64,
                t_hns: t,
                clip,
                frame_before: None,
                kind: Some(kind),
            };
            self.events.push((e, Vec::new()));
            self
        }

        fn mv(&mut self, t: Hns) -> &mut Self {
            self.push(t, InputEventKind::MouseMove { x: 1, y: 1 })
        }

        /// An input event that starts an action.
        fn act(&mut self, t: Hns, kind: ActionKind) -> &mut Self {
            let button = MouseButton::Left;
            self.push(
                t,
                InputEventKind::MouseButton {
                    x: 1,
                    y: 1,
                    button,
                    down: true,
                    injected: false,
                },
            );
            self.events.last_mut().unwrap().1.push(kind);
            self
        }

        fn focus(&mut self, t: Hns, app: &str) -> &mut Self {
            self.push(
                t,
                InputEventKind::FocusChange {
                    app: app.into(),
                    title: String::new(),
                    pid: 1,
                    rect: None,
                    monitor_id: None,
                },
            )
        }

        fn logging(&mut self, t: Hns, enabled: bool) -> &mut Self {
            self.push(t, InputEventKind::InputLogging { enabled })
        }

        /// The episodes, and the episode index every action was given.
        fn run(&mut self, trailing_gap: bool) -> (Vec<Episode>, Vec<u64>) {
            self.events.sort_by_key(|e| e.0.t_hns);
            for (i, e) in self.events.iter_mut().enumerate() {
                e.0.i = i as u64;
            }
            let mut totals = FocusTotals::default();
            for (e, _) in &self.events {
                totals.event(e);
            }
            let primary = totals.primary();
            let frames = frames_for(&self.clips);
            let mut seg = Segmenter::new(
                30 * S,
                &self.clips,
                trailing_gap,
                primary.as_deref(),
                &frames,
            );
            let (mut out, mut given) = (Vec::new(), Vec::new());
            for (e, actions) in &self.events {
                seg.event(e, &mut out);
                given.extend(actions.iter().map(|k| seg.action(ActionFacts::plain(*k))));
            }
            let by_kind = seg.finish(&mut out);
            // What holds for every segmentation: numbered through, a
            // partition of the timeline, counts that add up.
            let mut t = self.clips[0].start_hns;
            for (n, ep) in out.iter().enumerate() {
                assert_eq!(ep.episode, n as u64);
                assert_eq!(ep.t_start_hns, t, "{out:#?}");
                assert_eq!(ep.duration_hns, ep.t_end_hns - ep.t_start_hns);
                assert!(ep.duration_hns >= 0);
                t = ep.t_end_hns;
                assert_eq!(ep.actions, ep.actions_by_type.values().sum::<u64>());
                assert!((0.0..=1.0).contains(&ep.quality));
                let share: f64 = ep.app_share.values().sum();
                let timed = ep.duration_hns > 0 && ep.kind != SpanKind::Gap;
                assert!(!timed || (share - 1.0).abs() < 1e-3, "{ep:?}");
                assert_eq!(ep.clip.is_none(), ep.kind == SpanKind::Gap);
                if let (Some(a), Some(b)) = (ep.first_frame, ep.last_frame) {
                    assert!(a <= b);
                }
            }
            assert_eq!(t, self.clips.last().unwrap().end_hns);
            assert_eq!(by_kind.values().sum::<u64>(), out.len() as u64);
            for (g, kind) in given.iter().zip(self.events.iter().flat_map(|e| &e.1)) {
                assert!(out[*g as usize].actions_by_type.contains_key(kind.as_str()));
            }
            assert_eq!(
                out.iter().map(|e| e.actions).sum::<u64>(),
                given.len() as u64
            );
            (out, given)
        }
    }

    fn shape(episodes: &[Episode]) -> Vec<(&'static str, Hns, Hns)> {
        episodes
            .iter()
            .map(|e| (e.kind.as_str(), e.t_start_hns / S, e.t_end_hns / S))
            .collect()
    }

    use ActionKind::{Click, Drag, Hotkey};

    #[test]
    fn idle_stretches_split_the_session_and_are_kept() {
        let mut f = Feed::new(vec![clip(0, 300, false)]);
        f.focus(0, "editor.exe");
        // Work from 5 s to 60 s, an input every 5 s ...
        for t in (5..=60).step_by(5) {
            f.act(t * S, Click);
        }
        // ... nothing for 100 s (a render, or lunch: no way to tell) ...
        for t in (160..=200).step_by(4) {
            f.act(t * S, Drag);
        }
        // ... 29.9 s of thinking, which is not idle, then one more.
        f.mv(200 * S + 299 * S / 10);
        let (eps, given) = f.run(false);
        assert_eq!(
            shape(&eps),
            [
                ("active", 0, 60),
                ("idle", 60, 160),
                ("active", 160, 229),
                ("idle", 229, 300),
            ]
        );
        assert_eq!(eps[0].actions_by_type, BTreeMap::from([("click", 12)]));
        assert_eq!(eps[2].actions_by_type, BTreeMap::from([("drag", 11)]));
        assert_eq!((eps[1].actions, eps[3].actions), (0, 0));
        assert_eq!(given, [vec![0; 12], vec![2; 11]].concat());
        assert_eq!(eps[0].actions_per_minute, 12.0);
        assert_eq!(
            eps[0].app_share,
            BTreeMap::from([("editor.exe".into(), 1.0)])
        );
        assert_eq!(
            (eps[0].clip, eps[0].first_frame, eps[0].last_frame),
            (Some(0), Some(0), Some(599))
        );
        assert_eq!(
            (eps[1].first_frame, eps[1].last_frame),
            (Some(600), Some(1599))
        );
        // Full marks: long enough, busy, in the primary application, whole.
        assert_eq!(eps[0].quality, 1.0);
        assert_eq!(eps[1].quality, 0.0);
        assert!(eps
            .iter()
            .all(|e| !e.touches_gap && !e.touches_input_paused));
        // A session with no input at all is one idle span.
        let (eps, _) = Feed::new(vec![clip(0, 100, false)]).run(false);
        assert_eq!(shape(&eps), [("idle", 0, 100)]);
        // A short one is not idle: there was no time to be.
        let (eps, _) = Feed::new(vec![clip(0, 20, false)]).run(false);
        assert_eq!(shape(&eps), [("active", 0, 20)]);
        assert_eq!(
            eps[0].app_share,
            BTreeMap::from([(UNKNOWN_APP.into(), 1.0)])
        );
    }

    #[test]
    fn focus_leaving_and_returning_splits() {
        let mut f = Feed::new(vec![clip(0, 100, false)]);
        f.focus(0, "editor.exe");
        for t in (2..40).step_by(2) {
            f.act(t * S, Click);
        }
        // Off to the browser for 20 s, a file dialog of another process
        // on the way (still away), then back.
        f.focus(40 * S, "browser.exe");
        for t in (42..60).step_by(2) {
            f.act(t * S, Hotkey);
        }
        f.focus(50 * S, "picker.exe").focus(60 * S, "editor.exe");
        for t in (62..100).step_by(2) {
            f.act(t * S, Click);
        }
        let (eps, given) = f.run(false);
        assert_eq!(
            shape(&eps),
            [("active", 0, 40), ("away", 40, 60), ("active", 60, 100)]
        );
        assert_eq!(
            eps[1].app_share,
            BTreeMap::from([("browser.exe".into(), 0.5), ("picker.exe".into(), 0.5)])
        );
        assert_eq!(eps[1].actions_by_type, BTreeMap::from([("hotkey", 9)]));
        assert_eq!(given[19..28], [1; 9]);
        // Away work is real work, but it is not work in the editor.
        assert!(eps[1].quality < eps[0].quality);
        assert_eq!(eps[1].quality, 0.6);
        assert_eq!(eps[0].quality, 1.0);
        // A title change in the same application splits nothing.
        let mut f = Feed::new(vec![clip(0, 20, false)]);
        f.focus(0, "editor.exe")
            .act(5 * S, Click)
            .focus(10 * S, "editor.exe");
        assert_eq!(shape(&f.run(false).0), [("active", 0, 20)]);
    }

    #[test]
    fn gaps_and_pauses_split_and_are_flagged() {
        // 0..100 s, 40 s of lost video, 140..200 s, a stop and a resume
        // 10 s later, 210..260 s, and lost video after that.
        let clips = vec![
            clip(0, 100, false),
            clip(140, 200, true),
            EpisodeClip {
                after_gap: false,
                ..clip(210, 260, false)
            },
        ];
        let mut f = Feed::new(clips);
        f.focus(0, "editor.exe");
        for t in (5..100).step_by(5) {
            f.act(t * S, Click);
        }
        // An event stamped inside the hole, and an action there.
        f.act(120 * S, Click);
        for t in (140..260).step_by(5) {
            if !(200..210).contains(&t) {
                f.act(t * S, Click);
            }
        }
        // Input logging paused from 150 s to 170 s.
        f.logging(150 * S, false).logging(170 * S, true);
        let (eps, _) = f.run(true);
        assert_eq!(
            shape(&eps),
            [
                ("active", 0, 100),
                ("gap", 100, 140),
                ("active", 140, 150),
                ("input_paused", 150, 170),
                ("active", 170, 200),
                ("gap", 200, 210),
                ("active", 210, 260),
            ]
        );
        let flags: Vec<_> = eps
            .iter()
            .map(|e| (e.touches_gap, e.touches_input_paused))
            .collect();
        assert_eq!(
            flags,
            [
                (true, false),  // ends at the lost video
                (false, false), // the gap itself
                (true, true),   // starts after it, ends at the pause
                (false, false),
                (false, true), // starts at the resume; a stop is not a gap
                (false, false),
                (true, false), // lost video after the last clip
            ]
        );
        assert_eq!(
            (eps[1].reason, eps[5].reason),
            (Some("gap"), Some("time_discontinuity"))
        );
        assert_eq!((eps[1].clip, eps[1].first_frame), (None, None));
        assert_eq!(eps[1].actions, 1);
        // Input events logged while paused (there should be none) do not
        // make the paused span active, but its actions are counted.
        assert_eq!(eps[3].actions, 4);
        assert_eq!(eps[3].quality, 0.0);
        // Completeness costs: each flag takes half of that term.
        assert_eq!(eps[0].quality, 0.85);
        // Unknown focus counts half, and neither end of this one is whole.
        assert_eq!(eps[2].quality, 0.5);
        // After a hole the focused application is unknown until reported.
        assert_eq!(
            eps[2].app_share,
            BTreeMap::from([(UNKNOWN_APP.into(), 1.0)])
        );
        assert_eq!(
            (eps[6].first_frame, eps[6].last_frame),
            (Some(1600), Some(2099))
        );
    }

    #[test]
    fn an_event_in_a_hole_belongs_to_that_hole() {
        // Three clips with lost video in between. The middle clip has no
        // event at all, and the next thing that happens is stamped in the
        // hole after it.
        let clips = vec![clip(0, 10, false), clip(20, 30, true), clip(40, 50, true)];
        let mut f = Feed::new(clips.clone());
        f.focus(0, "editor.exe")
            .act(5 * S, Click)
            .act(35 * S, Drag)
            .act(45 * S, Click);
        let (eps, given) = f.run(false);
        assert_eq!(
            shape(&eps),
            [
                ("active", 0, 10),
                ("gap", 10, 20),
                ("active", 20, 30),
                ("gap", 30, 40),
                ("active", 40, 50),
            ]
        );
        // The drag is counted in the hole it happened in, not in the one
        // after the clip that was current when it arrived.
        assert_eq!(given, [0, 3, 4]);
        let actions: Vec<u64> = eps.iter().map(|e| e.actions).collect();
        assert_eq!(actions, [1, 0, 0, 1, 1]);
        assert_eq!(eps[3].actions_by_type, BTreeMap::from([("drag", 1)]));
        // The clip that was passed over is whole, and cut off at both ends.
        assert_eq!((eps[2].clip, eps[2].touches_gap), (Some(1), true));

        // Focus reported in that hole is what the next clip starts with;
        // focus from before the hole would have been forgotten.
        let mut f = Feed::new(clips);
        f.focus(0, "editor.exe")
            .act(5 * S, Click)
            .focus(35 * S, "browser.exe")
            .act(45 * S, Click);
        let (eps, _) = f.run(false);
        assert_eq!(eps.len(), 5);
        assert_eq!(
            eps[4].app_share,
            BTreeMap::from([("browser.exe".to_string(), 1.0)])
        );
        assert_eq!(
            eps[2].app_share,
            BTreeMap::from([(UNKNOWN_APP.to_string(), 1.0)])
        );
    }

    #[test]
    fn an_idle_tail_before_a_pause_or_the_end_is_idle() {
        let mut f = Feed::new(vec![clip(0, 200, false)]);
        f.act(10 * S, Click)
            .logging(60 * S, false)
            .logging(70 * S, true)
            .act(71 * S, Click);
        let (eps, given) = f.run(false);
        assert_eq!(
            shape(&eps),
            [
                ("active", 0, 10),
                ("idle", 10, 60),
                ("input_paused", 60, 70),
                ("active", 70, 71),
                ("idle", 71, 200),
            ]
        );
        assert_eq!(given, [0, 3]);
        assert!(eps[1].touches_input_paused && !eps[0].touches_input_paused);
        assert!(eps[3].touches_input_paused);
        // An episode of one instant still carries its action.
        let mut f = Feed::new(vec![clip(0, 100, false)]);
        f.act(40 * S, Click);
        let (eps, given) = f.run(false);
        assert_eq!(
            shape(&eps),
            [("idle", 0, 40), ("active", 40, 40), ("idle", 40, 100)]
        );
        assert_eq!((eps[1].actions, given[0]), (1, 1));
        assert_eq!(eps[1].quality, 0.0);
    }

    #[test]
    fn primary_application_is_the_one_with_most_focused_time() {
        let mut f = Feed::new(vec![clip(0, 100, false)]);
        f.focus(0, "b.exe")
            .focus(30 * S, "a.exe")
            .focus(60 * S, "c.exe")
            .mv(90 * S);
        let mut totals = FocusTotals::default();
        f.events.iter().for_each(|e| totals.event(&e.0));
        // 30 s each: the first by name.
        assert_eq!(totals.primary().as_deref(), Some("a.exe"));
        f.mv(91 * S);
        let mut totals = FocusTotals::default();
        f.events.iter().for_each(|e| totals.event(&e.0));
        assert_eq!(totals.primary().as_deref(), Some("c.exe"));
        assert_eq!(FocusTotals::default().primary(), None);
    }

    fn cuts(e: &Episode) -> (bool, bool, bool) {
        (e.touches_gap, e.touches_input_paused, e.touches_input_blind)
    }

    #[test]
    fn a_locked_session_and_blind_hooks_are_spans_of_their_own() {
        use InputEventKind::{InputBlind, InputRestored, SessionLocked, SessionUnlocked};
        let blind = InputBlind {
            foreground_elevated: Some(true),
        };
        let mut f = Feed::new(vec![clip(0, 400, false)]);
        f.focus(0, "editor.exe");
        for t in (5..=50).step_by(5) {
            f.act(t * S, Click);
        }
        // An elevated window takes the focus: no input arrives for 100 s,
        // which is not idleness.
        f.push(52 * S, blind.clone());
        f.push(152 * S, InputRestored);
        f.act(155 * S, Click);
        // Locked for 100 s. Input that arrives all the same is not
        // activity, and the pause inside it does not cut the span.
        f.push(160 * S, SessionLocked);
        f.mv(170 * S);
        f.logging(180 * S, false);
        f.logging(190 * S, true);
        f.push(260 * S, SessionUnlocked);
        f.act(262 * S, Click);
        // Blind while paused: the pause, which the person chose, names
        // the span; when it ends the hooks are still blind.
        f.logging(270 * S, false);
        f.push(280 * S, blind);
        f.logging(290 * S, true);
        f.push(300 * S, InputRestored);
        f.act(305 * S, Click);
        // Said twice: nothing changes.
        f.push(306 * S, InputRestored);
        f.push(307 * S, SessionUnlocked);
        f.mv(400 * S - 1);
        let (eps, _) = f.run(false);
        assert_eq!(
            shape(&eps),
            [
                ("active", 0, 52),
                ("input_blind", 52, 152),
                ("active", 152, 160),
                ("locked", 160, 260),
                ("active", 260, 270),
                ("input_paused", 270, 290),
                ("input_blind", 290, 300),
                ("active", 300, 305),
                ("idle", 305, 399),
                ("active", 399, 400),
            ]
        );
        // Neither kind is work, and neither is scored.
        for e in &eps {
            let scored = matches!(e.kind, SpanKind::Active | SpanKind::Away);
            assert!(scored || e.quality == 0.0, "{e:?}");
        }
        // What borders a blind stretch is cut off by it; a lock cuts
        // nothing off that the flags name.
        assert_eq!(cuts(&eps[0]), (false, false, true));
        assert_eq!(cuts(&eps[1]), (false, false, false));
        assert_eq!(cuts(&eps[2]), (false, false, true));
        assert_eq!(cuts(&eps[3]), (false, false, false));
        assert_eq!(cuts(&eps[4]), (false, true, false));
        assert_eq!(cuts(&eps[6]), (false, true, false));
        assert_eq!(cuts(&eps[7]), (false, false, true));
        // The flag is reported beside the score and is not part of it:
        // ten seconds in the primary application with one action.
        assert_eq!(eps[4].quality, 0.4 + 0.3 * 1.0 + 0.3 * 0.5);
        let line = serde_json::to_string(&eps[1]).unwrap();
        assert!(line.contains("\"kind\":\"input_blind\""), "{line}");
        assert!(line.contains("\"touches_input_blind\":false"), "{line}");
    }

    #[test]
    fn a_lock_survives_a_hole_in_the_video_but_not_lost_events() {
        use InputEventKind::{SessionLocked, SessionUnlocked};
        for lost in [false, true] {
            let mut clips = vec![clip(0, 100, false), clip(110, 300, lost)];
            clips[1].after_video_gap = !lost;
            let mut f = Feed::new(clips);
            f.act(25 * S, Click);
            f.push(50 * S, SessionLocked);
            f.push(200 * S, SessionUnlocked);
            f.act(201 * S, Click);
            let (eps, _) = f.run(false);
            if lost {
                // The unlock may be among the events that are gone.
                assert_eq!(
                    shape(&eps),
                    [
                        ("active", 0, 50),
                        ("locked", 50, 100),
                        ("gap", 100, 110),
                        ("idle", 110, 201),
                        ("active", 201, 201),
                        ("idle", 201, 300),
                    ]
                );
                assert_eq!(eps[2].reason, Some("gap"));
            } else {
                assert_eq!(
                    shape(&eps),
                    [
                        ("active", 0, 50),
                        ("locked", 50, 100),
                        ("gap", 100, 110),
                        ("locked", 110, 200),
                        ("active", 200, 201),
                        ("idle", 201, 300),
                    ]
                );
                assert_eq!(eps[2].reason, Some("video_gap"));
            }
        }
        // A lock stamped inside a hole holds for the clip after it.
        let mut f = Feed::new(vec![clip(0, 100, false), clip(110, 300, true)]);
        f.act(10 * S, Click);
        f.push(105 * S, SessionLocked);
        f.push(150 * S, SessionUnlocked);
        f.act(151 * S, Click);
        let (eps, _) = f.run(false);
        assert_eq!(
            shape(&eps)[2..5],
            [
                ("gap", 100, 110),
                ("locked", 110, 150),
                ("active", 150, 151)
            ]
        );
    }

    #[test]
    fn injected_and_off_screen_actions_are_counted_per_episode() {
        let clips = [clip(0, 100, false), clip(110, 200, true)];
        let frames = frames_for(&clips);
        let mut seg = Segmenter::new(30 * S, &clips, false, None, &frames);
        let event = |i: u64, t: Hns, clip: Option<u32>| RawEvent {
            i,
            t_hns: t,
            clip,
            frame_before: None,
            kind: Some(InputEventKind::MouseMove { x: 1, y: 1 }),
        };
        let fact = |injected, off_screen| ActionFacts {
            kind: Click,
            injected,
            off_screen,
        };
        let mut out = Vec::new();
        seg.event(&event(0, 10 * S, Some(0)), &mut out);
        seg.action(fact(Injected::None, false));
        seg.action(fact(Injected::Some, false));
        seg.action(fact(Injected::All, true));
        seg.action(fact(Injected::None, true));
        // One in the hole, counted with the hole.
        seg.event(&event(1, 105 * S, None), &mut out);
        seg.action(fact(Injected::All, false));
        seg.event(&event(2, 120 * S, Some(1)), &mut out);
        seg.action(fact(Injected::None, false));
        seg.finish(&mut out);
        let got: Vec<_> = out
            .iter()
            .map(|e| {
                (
                    e.kind.as_str(),
                    e.actions,
                    e.injected_actions,
                    e.off_screen_actions,
                )
            })
            .collect();
        assert_eq!(
            got,
            [
                ("active", 4, 2, 2),
                ("idle", 0, 0, 0),
                ("gap", 1, 1, 0),
                ("active", 1, 0, 0),
                ("idle", 0, 0, 0),
            ]
        );
        // Injected input does not change the score: the same span with
        // clean actions scores the same.
        let mut clean = Segmenter::new(30 * S, &clips, false, None, &frames);
        let mut other = Vec::new();
        clean.event(&event(0, 10 * S, Some(0)), &mut other);
        for _ in 0..4 {
            clean.action(ActionFacts::plain(Click));
        }
        clean.finish(&mut other);
        assert_eq!(other[0].quality, out[0].quality);
        assert_eq!(other[0].injected_actions, 0);
    }
}
