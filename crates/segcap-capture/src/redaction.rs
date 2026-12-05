//! Capture-time redaction: the decisions, without any Windows in them.
//!
//! [`Redactor`] is told what the recorder observes (the foreground window,
//! whether the workstation is locked, whether the keyboard focus is in a
//! password field) and answers three questions:
//!
//! - may this video frame be shown, or must it be black ([`Redactor::video_gate`]);
//! - may this key or mouse event be recorded ([`Redactor::key`],
//!   [`Redactor::pointer`]);
//! - which events tell a reader of the recording what was left out
//!   (`redaction_started`, `redaction_ended`, `input_redacted`).
//!
//! The rule everywhere is fail closed: what is not known to be clear is
//! redacted.
//!
//! - Before the first observation nothing is clear.
//! - A foreground window whose application cannot be named is not clear.
//! - A key pressed while it is not known that the focus is outside a
//!   password field is not recorded. "Known" means an answer to a query
//!   that began after the last thing that may have moved the focus (a
//!   click, Tab, Enter, a focus or foreground change), and that is not
//!   older than [`FOCUS_FRESH`]. A query that hangs therefore makes the
//!   focus unknown by itself.
//! - A redaction that blacks the video ends only when the video thread
//!   has a frame that is safe to show: one captured after the foreground
//!   was seen to be clear, or, when the screen has not changed for
//!   [`VIDEO_RESUME_GRACE`], the newest one there is. Until then input and
//!   audio stay redacted too, so the events never claim the video is back
//!   before it is.
//!
//! At most one redaction is open at a time. One that redacts everything
//! (`scope: all`) replaces one that only hides keys (`scope: keys`).
//!
//! Nothing here stores or emits an application name or a window title.

use segcap_core::model::{Hns, InputEvent, InputEventKind, HNS_PER_MS, HNS_PER_SEC};
use segcap_core::redaction::{RedactionReason, RedactionRules, RedactionScope, WindowInfo};

/// After the foreground is clear again, how long the video waits for a
/// frame captured since then before it shows the newest frame it has (the
/// screen did not change, so that frame is what is on it).
pub const VIDEO_RESUME_GRACE: Hns = 250 * HNS_PER_MS;
/// After a click, Tab or Enter the application needs a moment to move the
/// focus. A query that starts earlier than this could still see the old
/// control, so none is started; keys in between are not recorded.
pub const FOCUS_SETTLE: Hns = 100 * HNS_PER_MS;
/// An answer about the focus is trusted for this long. The focus is asked
/// about several times within it; when the answers stop (the query hangs),
/// the focus is unknown.
pub const FOCUS_FRESH: Hns = HNS_PER_SEC;
/// Counts of redacted input are written at least this often.
pub const MARKER_WINDOW: Hns = HNS_PER_SEC;
/// While a window is being activated there is for a moment no foreground
/// window at all. That is not news about what is on the screen, so the
/// last verdict stands for this long before "no foreground window" counts
/// as unknown.
pub const NO_FOREGROUND_GRACE: Hns = 200 * HNS_PER_MS;
/// Keys tracked as held down; more than a keyboard can report at once.
const MAX_HELD_KEYS: usize = 64;

/// What is known about the foreground window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Foreground<'a> {
    /// There is no foreground window on the recorder's own desktop. Normal
    /// for a moment during a switch (see [`NO_FOREGROUND_GRACE`]).
    None,
    /// There is a foreground window and its application cannot be named.
    Unknown,
    /// The input desktop is not the one the recorder runs on: a UAC
    /// prompt, Ctrl+Alt+Del or the lock screen.
    SecureDesktop,
    Window(WindowInfo<'a>),
}

/// What the video thread does with the frame slot it is about to fill.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoGate {
    /// Encode the captured frame.
    Show,
    /// Encode a black frame. With `fresh_after`, the reason for the
    /// redaction is gone since that time: call
    /// [`Redactor::video_resumed`] once a frame captured at or after it is
    /// at hand, or [`VIDEO_RESUME_GRACE`] later with the newest frame.
    Black { fresh_after: Option<Hns> },
}

/// Whether a key or mouse event is written to the event stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputVerdict {
    Record,
    Redact,
}

/// Whether the keyboard focus is in a password field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusState {
    NotSecure,
    Secure,
    Unknown,
}

/// A focus query in flight. Its answer only counts if nothing invalidated
/// the focus state while it ran.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FocusQuery {
    epoch: u64,
}

/// What is known about the keyboard focus, and since when.
#[derive(Debug, Default)]
struct FocusTracker {
    /// Counts the things that may have moved the focus.
    epoch: u64,
    /// No query may start before this.
    settle_until: Hns,
    /// The last accepted answer: the epoch it belongs to, when it
    /// arrived, and what it said (`None`: the query failed).
    answer: Option<(u64, Hns, Option<bool>)>,
}

impl FocusTracker {
    fn invalidate(&mut self, t: Hns, settle: bool) {
        self.epoch += 1;
        if settle {
            self.settle_until = self.settle_until.max(t + FOCUS_SETTLE);
        }
    }

    fn begin(&self, t: Hns) -> Result<FocusQuery, Hns> {
        if t < self.settle_until {
            Err(self.settle_until)
        } else {
            Ok(FocusQuery { epoch: self.epoch })
        }
    }

    fn answer(&mut self, q: FocusQuery, t: Hns, secure: Option<bool>) {
        if q.epoch == self.epoch {
            self.answer = Some((q.epoch, t, secure));
        }
    }

    fn state(&self, t: Hns) -> FocusState {
        match self.answer {
            Some((epoch, at, Some(secure))) if epoch == self.epoch && t - at <= FOCUS_FRESH => {
                if secure {
                    FocusState::Secure
                } else {
                    FocusState::NotSecure
                }
            }
            _ => FocusState::Unknown,
        }
    }
}

/// Redacted input waiting to be written as one `input_redacted` event.
#[derive(Debug, Clone, Copy)]
struct Marker {
    start: Hns,
    last: Hns,
    keys: u32,
    pointer: u32,
}

fn remove(list: &mut Vec<u32>, vk: u32) -> bool {
    match list.iter().position(|k| *k == vk) {
        Some(at) => {
            list.swap_remove(at);
            true
        }
        None => false,
    }
}

/// Returns true if `vk` was not in the list yet.
fn insert(list: &mut Vec<u32>, vk: u32) -> bool {
    if list.contains(&vk) {
        return false;
    }
    if list.len() >= MAX_HELD_KEYS {
        list.remove(0);
    }
    list.push(vk);
    true
}

/// Keys that usually move the keyboard focus to another control: Tab,
/// Enter and Escape.
pub fn moves_focus(vk: u32) -> bool {
    matches!(vk, 0x09 | 0x0D | 0x1B)
}

/// The redaction state of one recording session. See the module text.
#[derive(Debug)]
pub struct Redactor {
    rules: RedactionRules,
    /// The foreground has been looked at at least once.
    observed: bool,
    locked: bool,
    /// Why the foreground window of the last observation may not be
    /// recorded; `None` if it may.
    app: Option<RedactionReason>,
    /// Since when there has been no foreground window.
    no_foreground_since: Option<Hns>,
    /// The open redaction.
    span: Option<RedactionReason>,
    /// The open redaction blacks the video and its cause is gone since
    /// this time; it ends when the video thread says it has a frame.
    clearing: Option<Hns>,
    /// A video thread ends redactions of scope `all`. Without one they
    /// end when their cause does.
    video: bool,
    /// Keys are being logged (hooks installed and not paused).
    keys_logging: bool,
    focus: FocusTracker,
    /// Keys whose press was recorded: their release is recorded too.
    clear_down: Vec<u32>,
    /// Keys whose press was redacted: their release is never recorded.
    redacted_down: Vec<u32>,
    marker: Option<Marker>,
    spans: u64,
}

impl Redactor {
    /// `video`: a video thread calls [`Redactor::video_resumed`].
    /// `keys_logging`: key events are being recorded right now.
    pub fn new(rules: RedactionRules, video: bool, keys_logging: bool) -> Self {
        Self {
            rules,
            observed: false,
            locked: false,
            app: None,
            no_foreground_since: None,
            span: None,
            clearing: None,
            video,
            keys_logging,
            focus: FocusTracker::default(),
            clear_down: Vec::new(),
            redacted_down: Vec::new(),
            marker: None,
            spans: 0,
        }
    }

    /// The reason of the open redaction, if one is open.
    pub fn active(&self) -> Option<RedactionReason> {
        self.span
    }

    /// Redactions started so far.
    pub fn spans(&self) -> u64 {
        self.spans
    }

    fn all_span(&self) -> bool {
        self.span.is_some_and(|r| r.scope() != RedactionScope::Keys)
    }

    /// True while video must be black, audio silent and no input recorded:
    /// a redaction of scope `all` is open, or nothing has been observed yet.
    pub fn screen_redacted(&self) -> bool {
        !self.observed || self.all_span()
    }

    /// Why the screen may not be recorded right now, if it may not.
    fn screen_target(&self) -> Option<RedactionReason> {
        if self.locked {
            Some(RedactionReason::SecureDesktop)
        } else if !self.observed {
            Some(RedactionReason::UnknownApp)
        } else {
            self.app
        }
    }

    fn start_span(&mut self, reason: RedactionReason, t: Hns, out: &mut Vec<InputEvent>) {
        self.span = Some(reason);
        self.clearing = None;
        self.spans += 1;
        out.push(InputEvent {
            t_hns: t,
            kind: InputEventKind::RedactionStarted {
                reason,
                scope: reason.scope(),
            },
        });
    }

    fn end_span(&mut self, t: Hns, out: &mut Vec<InputEvent>) {
        self.flush_marker(t, out);
        self.clearing = None;
        if let Some(reason) = self.span.take() {
            out.push(InputEvent {
                t_hns: t,
                kind: InputEventKind::RedactionEnded {
                    reason,
                    scope: reason.scope(),
                },
            });
        }
    }

    fn flush_marker(&mut self, t: Hns, out: &mut Vec<InputEvent>) {
        let Some(m) = self.marker.take() else {
            return;
        };
        if m.keys == 0 && m.pointer == 0 {
            return;
        }
        out.push(InputEvent {
            t_hns: t.max(m.last),
            kind: InputEventKind::InputRedacted {
                start_hns: m.start,
                duration_hns: (m.last - m.start).max(0),
                keys: m.keys,
                pointer: m.pointer,
            },
        });
    }

    fn count(&mut self, t: Hns, keys: u32, pointer: u32) {
        // Counts belong to a redaction a reader can see.
        if self.span.is_none() || !self.keys_logging {
            return;
        }
        let m = self.marker.get_or_insert(Marker {
            start: t,
            last: t,
            keys: 0,
            pointer: 0,
        });
        m.last = m.last.max(t);
        m.keys = m.keys.saturating_add(keys);
        m.pointer = m.pointer.saturating_add(pointer);
    }

    /// Bring the open redaction in line with what the screen calls for.
    fn reconcile(&mut self, t: Hns, out: &mut Vec<InputEvent>) {
        match self.screen_target() {
            Some(want) => {
                // Whatever was about to end does not.
                self.clearing = None;
                if self.span != Some(want) {
                    self.end_span(t, out);
                    self.start_span(want, t, out);
                }
            }
            None if self.all_span() => {
                if !self.video {
                    self.end_span(t, out);
                    self.reconcile_keys(t, out);
                } else if self.clearing.is_none() {
                    self.clearing = Some(t);
                }
            }
            None => self.reconcile_keys(t, out),
        }
    }

    /// Open or close a redaction of scope `keys` as the focus state asks.
    /// Only called while no redaction of scope `all` is open.
    fn reconcile_keys(&mut self, t: Hns, out: &mut Vec<InputEvent>) {
        if !self.keys_logging {
            if self.span.is_some() {
                self.end_span(t, out);
            }
            return;
        }
        match self.focus.state(t) {
            FocusState::Secure => {
                if self.span != Some(RedactionReason::PasswordField) {
                    self.end_span(t, out);
                    self.start_span(RedactionReason::PasswordField, t, out);
                }
            }
            FocusState::NotSecure => {
                if self.span.is_some() {
                    self.end_span(t, out);
                }
            }
            // Nothing is opened for an unknown focus until a key is
            // pressed, and nothing that is open is closed on a guess.
            FocusState::Unknown => {}
        }
    }

    /// The foreground was looked at. `window_changed`: it is another
    /// window than at the previous observation.
    pub fn observe_foreground(
        &mut self,
        t: Hns,
        foreground: Foreground<'_>,
        window_changed: bool,
        out: &mut Vec<InputEvent>,
    ) {
        let first = !self.observed;
        self.observed = true;
        let since = self.no_foreground_since.take();
        self.app = match foreground {
            Foreground::None => {
                let since = since.unwrap_or(t);
                self.no_foreground_since = Some(since);
                if first || t - since >= NO_FOREGROUND_GRACE {
                    Some(RedactionReason::UnknownApp)
                } else {
                    // The verdict on the window that was there stands.
                    self.app
                }
            }
            Foreground::Unknown => Some(RedactionReason::UnknownApp),
            Foreground::SecureDesktop => Some(RedactionReason::SecureDesktop),
            Foreground::Window(w) => self.rules.verdict(Some(&w)),
        };
        if window_changed {
            self.focus.invalidate(t, false);
        }
        self.reconcile(t, out);
    }

    /// The workstation was locked or unlocked.
    pub fn set_locked(&mut self, t: Hns, locked: bool, out: &mut Vec<InputEvent>) {
        if self.locked == locked {
            return;
        }
        self.locked = locked;
        self.focus.invalidate(t, false);
        self.reconcile(t, out);
    }

    /// Replace the rules. They take effect at the next
    /// [`Redactor::observe_foreground`], which the caller makes at once.
    pub fn set_rules(&mut self, rules: RedactionRules) {
        self.rules = rules;
    }

    /// Key logging was paused or resumed (or hooks are not installed).
    /// While it is off no redaction of scope `keys` exists: there is
    /// nothing to redact, and saying that a password field has the focus
    /// would be recording something about the person.
    pub fn set_keys_logging(&mut self, t: Hns, on: bool, out: &mut Vec<InputEvent>) {
        if self.keys_logging == on {
            return;
        }
        if !on {
            self.flush_marker(t, out);
            if self.span.is_some() && !self.all_span() {
                self.end_span(t, out);
            }
            self.clear_down.clear();
            self.redacted_down.clear();
        }
        self.keys_logging = on;
        if on {
            // Whatever was known is from before the pause.
            self.focus.invalidate(t, false);
        }
    }

    /// See [`VideoGate`].
    pub fn video_gate(&self) -> VideoGate {
        if !self.observed {
            VideoGate::Black { fresh_after: None }
        } else if self.all_span() {
            VideoGate::Black {
                fresh_after: self.clearing,
            }
        } else {
            VideoGate::Show
        }
    }

    /// The video thread has a frame that is safe to show (see
    /// [`VideoGate::Black`]). Returns true if the frame may be shown: the
    /// redaction ended here, or none is open. False if the cause came
    /// back in the meantime.
    pub fn video_resumed(&mut self, t: Hns, out: &mut Vec<InputEvent>) -> bool {
        if self.clearing.is_some() && self.all_span() {
            self.end_span(t, out);
            self.reconcile_keys(t, out);
        }
        !self.screen_redacted()
    }

    /// Something may have moved the keyboard focus. With `settle`, it was
    /// the person's own input, which the application has yet to act on.
    pub fn focus_invalidate(&mut self, t: Hns, settle: bool) {
        self.focus.invalidate(t, settle);
    }

    /// Whether anyone needs to know about the focus right now.
    pub fn focus_wanted(&self) -> bool {
        self.keys_logging
    }

    /// Start a focus query. `Err(until)`: not before `until`.
    pub fn focus_begin(&self, t: Hns) -> Result<FocusQuery, Hns> {
        self.focus.begin(t)
    }

    /// The answer to a query: `Some(true)` the focus is in a password
    /// field, `Some(false)` it is known not to be, `None` the query failed.
    pub fn focus_answer(
        &mut self,
        q: FocusQuery,
        t: Hns,
        secure: Option<bool>,
        out: &mut Vec<InputEvent>,
    ) {
        self.focus.answer(q, t, secure);
        if self.observed && !self.all_span() && self.screen_target().is_none() {
            self.reconcile_keys(t, out);
        }
    }

    pub fn focus_state(&self, t: Hns) -> FocusState {
        self.focus.state(t)
    }

    fn redact_key(&mut self, t: Hns, vk: u32, down: bool) -> InputVerdict {
        if down {
            remove(&mut self.clear_down, vk);
            // An auto-repeat is the same press.
            if insert(&mut self.redacted_down, vk) {
                self.count(t, 1, 0);
            }
        } else {
            remove(&mut self.clear_down, vk);
            remove(&mut self.redacted_down, vk);
        }
        InputVerdict::Redact
    }

    /// A key went down or up while keys are being logged.
    pub fn key(&mut self, t: Hns, vk: u32, down: bool, out: &mut Vec<InputEvent>) -> InputVerdict {
        if !self.keys_logging {
            return InputVerdict::Redact;
        }
        let verdict = self.key_verdict(t, vk, down, out);
        if down && moves_focus(vk) {
            // Judged by where the focus was; what follows is judged by
            // where it went, once that is known.
            self.focus.invalidate(t, true);
        }
        verdict
    }

    fn key_verdict(
        &mut self,
        t: Hns,
        vk: u32,
        down: bool,
        out: &mut Vec<InputEvent>,
    ) -> InputVerdict {
        if self.screen_redacted() {
            return self.redact_key(t, vk, down);
        }
        if !down {
            // A release tells nothing its press did not: it follows the
            // press. This keeps a Shift held across a click whole, and
            // keeps the last character of a password from showing up as
            // a release after the focus has moved on.
            if remove(&mut self.redacted_down, vk) {
                return InputVerdict::Redact;
            }
            if remove(&mut self.clear_down, vk) {
                return InputVerdict::Record;
            }
        }
        match self.focus.state(t) {
            FocusState::NotSecure => {
                if down {
                    insert(&mut self.clear_down, vk);
                }
                InputVerdict::Record
            }
            FocusState::Secure => {
                self.reconcile_keys(t, out);
                self.redact_key(t, vk, down)
            }
            FocusState::Unknown => {
                if down && self.span.is_none() {
                    self.start_span(RedactionReason::UnknownFocus, t, out);
                }
                self.redact_key(t, vk, down)
            }
        }
    }

    /// A mouse button, wheel or move event while input is being logged.
    /// `counted`: a button press or a wheel step.
    pub fn pointer(&mut self, t: Hns, counted: bool) -> InputVerdict {
        if self.screen_redacted() {
            if counted {
                self.count(t, 0, 1);
            }
            InputVerdict::Redact
        } else {
            InputVerdict::Record
        }
    }

    /// The recording is ending: write the counts not yet written. An
    /// open redaction stays open; a reader treats it as lasting to the end.
    pub fn finish(&mut self, t: Hns, out: &mut Vec<InputEvent>) {
        self.flush_marker(t, out);
    }

    /// Time passed. Writes counts that have waited long enough and
    /// follows the focus state.
    pub fn tick(&mut self, t: Hns, out: &mut Vec<InputEvent>) {
        if self.marker.is_some_and(|m| t - m.start >= MARKER_WINDOW) {
            self.flush_marker(t, out);
        }
        if self.observed && !self.all_span() && self.screen_target().is_none() {
            self.reconcile_keys(t, out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use segcap_core::redaction::AppRule;

    const MS: Hns = HNS_PER_MS;
    const SECRET_TITLE: &str = "Vault of Anna - 1Password";

    fn editor() -> Foreground<'static> {
        Foreground::Window(WindowInfo {
            exe: "Resolve.exe",
            title: "Project 7",
        })
    }

    fn vault() -> Foreground<'static> {
        Foreground::Window(WindowInfo {
            exe: "1Password.exe",
            title: SECRET_TITLE,
        })
    }

    fn started(reason: RedactionReason) -> InputEventKind {
        InputEventKind::RedactionStarted {
            reason,
            scope: reason.scope(),
        }
    }

    fn ended(reason: RedactionReason) -> InputEventKind {
        InputEventKind::RedactionEnded {
            reason,
            scope: reason.scope(),
        }
    }

    fn kinds(out: &[InputEvent]) -> Vec<InputEventKind> {
        out.iter().map(|e| e.kind.clone()).collect()
    }

    /// A redactor that has seen the editor in front and knows the focus
    /// is not in a password field.
    fn clear_redactor(video: bool) -> Redactor {
        let mut r = Redactor::new(RedactionRules::default(), video, true);
        let mut out = Vec::new();
        r.observe_foreground(0, editor(), true, &mut out);
        let q = r.focus_begin(0).unwrap();
        r.focus_answer(q, 0, Some(false), &mut out);
        assert!(out.is_empty());
        assert_eq!(r.video_gate(), VideoGate::Show);
        r
    }

    fn answer(r: &mut Redactor, t: Hns, secure: Option<bool>, out: &mut Vec<InputEvent>) {
        let q = r.focus_begin(t).expect("no settle time is running");
        r.focus_answer(q, t, secure, out);
    }

    #[test]
    fn nothing_is_clear_before_the_first_observation() {
        let mut r = Redactor::new(RedactionRules::default(), true, true);
        let mut out = Vec::new();
        assert_eq!(r.video_gate(), VideoGate::Black { fresh_after: None });
        assert!(r.screen_redacted());
        assert_eq!(r.key(1, 65, true, &mut out), InputVerdict::Redact);
        assert_eq!(r.pointer(2, true), InputVerdict::Redact);
        r.tick(3, &mut out);
        // Nothing was started, so nothing is announced or counted.
        assert!(out.is_empty());
        assert_eq!(r.active(), None);

        // A clear first look shows the first frame; nothing to wait for.
        r.observe_foreground(4, editor(), true, &mut out);
        assert!(out.is_empty());
        assert_eq!(r.video_gate(), VideoGate::Show);
        assert!(!r.screen_redacted());
    }

    #[test]
    fn a_blocked_first_look_starts_redacted() {
        let mut r = Redactor::new(RedactionRules::default(), true, true);
        let mut out = Vec::new();
        r.observe_foreground(5, vault(), true, &mut out);
        assert_eq!(kinds(&out), vec![started(RedactionReason::BlockedApp)]);
        assert_eq!(out[0].t_hns, 5);
        assert_eq!(r.video_gate(), VideoGate::Black { fresh_after: None });
    }

    #[test]
    fn a_blocked_app_blacks_the_video_from_the_observation_on() {
        let mut r = clear_redactor(true);
        let mut out = Vec::new();
        r.observe_foreground(100, vault(), true, &mut out);
        // Known at 100: the gate is black for whatever is encoded next.
        assert_eq!(r.video_gate(), VideoGate::Black { fresh_after: None });
        assert!(r.screen_redacted());
        assert_eq!(r.active(), Some(RedactionReason::BlockedApp));
        assert_eq!(kinds(&out), vec![started(RedactionReason::BlockedApp)]);
        assert_eq!(out[0].t_hns, 100);
        // Seeing it again changes nothing.
        r.observe_foreground(200, vault(), false, &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(r.spans(), 1);
    }

    #[test]
    fn the_redaction_ends_when_the_video_has_a_frame_not_when_the_cause_goes() {
        let mut r = clear_redactor(true);
        let mut out = Vec::new();
        r.observe_foreground(100, vault(), true, &mut out);
        out.clear();

        // The editor is back in front at 500. The video is still black,
        // and so is everything else: no event says otherwise yet.
        r.observe_foreground(500, editor(), true, &mut out);
        assert!(out.is_empty());
        assert_eq!(
            r.video_gate(),
            VideoGate::Black {
                fresh_after: Some(500)
            }
        );
        assert!(r.screen_redacted());
        assert_eq!(r.key(510, 65, true, &mut out), InputVerdict::Redact);
        // The time the cause went is kept, however often it is looked at.
        r.observe_foreground(600, editor(), false, &mut out);
        assert_eq!(
            r.video_gate(),
            VideoGate::Black {
                fresh_after: Some(500)
            }
        );

        // A frame from after 500 is there at 640.
        assert!(r.video_resumed(640, &mut out));
        assert_eq!(
            kinds(&out),
            vec![
                InputEventKind::InputRedacted {
                    start_hns: 510,
                    duration_hns: 0,
                    keys: 1,
                    pointer: 0
                },
                ended(RedactionReason::BlockedApp)
            ]
        );
        assert_eq!(out[1].t_hns, 640);
        assert_eq!(r.video_gate(), VideoGate::Show);
        assert!(!r.screen_redacted());
    }

    #[test]
    fn a_cause_that_returns_before_the_video_resumed_keeps_the_redaction() {
        let mut r = clear_redactor(true);
        let mut out = Vec::new();
        r.observe_foreground(100, vault(), true, &mut out);
        r.observe_foreground(500, editor(), true, &mut out);
        r.observe_foreground(520, vault(), true, &mut out);
        assert_eq!(out.len(), 1, "one start, nothing else: {out:?}");
        assert_eq!(r.video_gate(), VideoGate::Black { fresh_after: None });
        // The video thread decided on the old answer; it is told no.
        assert!(!r.video_resumed(530, &mut out));
        assert_eq!(out.len(), 1);
        assert_eq!(r.active(), Some(RedactionReason::BlockedApp));
    }

    #[test]
    fn video_resumed_without_a_redaction_is_harmless() {
        let mut r = clear_redactor(true);
        let mut out = Vec::new();
        assert!(r.video_resumed(10, &mut out));
        assert!(out.is_empty());
        let mut unobserved = Redactor::new(RedactionRules::default(), true, true);
        assert!(!unobserved.video_resumed(10, &mut out));
        assert!(out.is_empty());
    }

    #[test]
    fn without_a_video_thread_the_redaction_ends_with_its_cause() {
        let mut r = clear_redactor(false);
        let mut out = Vec::new();
        r.observe_foreground(100, vault(), true, &mut out);
        r.observe_foreground(500, editor(), true, &mut out);
        assert_eq!(
            kinds(&out),
            vec![
                started(RedactionReason::BlockedApp),
                ended(RedactionReason::BlockedApp)
            ]
        );
        assert!(!r.screen_redacted());
    }

    #[test]
    fn an_unknown_foreground_is_redacted_and_says_so() {
        let mut r = clear_redactor(true);
        let mut out = Vec::new();
        r.observe_foreground(100, Foreground::Unknown, true, &mut out);
        assert_eq!(kinds(&out), vec![started(RedactionReason::UnknownApp)]);
        // A window whose process cannot be read is no better.
        let nameless = Foreground::Window(WindowInfo {
            exe: "",
            title: "Something",
        });
        r.observe_foreground(110, nameless, true, &mut out);
        assert_eq!(out.len(), 1);
        // Once it is known to be a blocked one, the reason follows.
        r.observe_foreground(120, vault(), true, &mut out);
        assert_eq!(
            kinds(&out[1..]),
            vec![
                ended(RedactionReason::UnknownApp),
                started(RedactionReason::BlockedApp)
            ]
        );
        assert_eq!(r.video_gate(), VideoGate::Black { fresh_after: None });
    }

    #[test]
    fn a_moment_without_a_foreground_window_keeps_the_last_verdict() {
        let mut r = clear_redactor(true);
        let mut out = Vec::new();
        // Mid-switch: nothing is in front for a few frames.
        r.observe_foreground(100 * MS, Foreground::None, true, &mut out);
        r.observe_foreground(150 * MS, Foreground::None, false, &mut out);
        assert_eq!(r.video_gate(), VideoGate::Show);
        assert!(out.is_empty());
        // The switch ends on a blocked app: black from that observation.
        r.observe_foreground(180 * MS, vault(), true, &mut out);
        assert_eq!(kinds(&out), vec![started(RedactionReason::BlockedApp)]);
        out.clear();
        // Nothing in front while redacted: still redacted.
        r.observe_foreground(200 * MS, Foreground::None, true, &mut out);
        assert!(out.is_empty());
        assert!(r.screen_redacted());
        // Nothing in front for longer than a switch takes: unknown.
        r.observe_foreground(500 * MS, Foreground::None, false, &mut out);
        assert_eq!(
            kinds(&out),
            vec![
                ended(RedactionReason::BlockedApp),
                started(RedactionReason::UnknownApp)
            ]
        );

        let mut r = clear_redactor(true);
        let mut out = Vec::new();
        r.observe_foreground(100 * MS, Foreground::None, true, &mut out);
        r.observe_foreground(299 * MS, Foreground::None, false, &mut out);
        assert!(out.is_empty());
        r.observe_foreground(300 * MS, Foreground::None, false, &mut out);
        assert_eq!(kinds(&out), vec![started(RedactionReason::UnknownApp)]);
        // A window in between starts the wait afresh.
        let mut r = clear_redactor(true);
        r.observe_foreground(100 * MS, Foreground::None, true, &mut out);
        r.observe_foreground(200 * MS, editor(), true, &mut out);
        out.clear();
        r.observe_foreground(350 * MS, Foreground::None, true, &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn no_foreground_window_at_the_first_look_is_unknown() {
        let mut r = Redactor::new(RedactionRules::default(), true, true);
        let mut out = Vec::new();
        r.observe_foreground(0, Foreground::None, true, &mut out);
        assert_eq!(kinds(&out), vec![started(RedactionReason::UnknownApp)]);
    }

    #[test]
    fn tab_enter_and_escape_make_the_focus_unknown_after_themselves() {
        for vk in [0x09, 0x0D, 0x1B] {
            let mut r = clear_redactor(true);
            let mut out = Vec::new();
            answer(&mut r, 100 * MS, Some(false), &mut out);
            // The key itself is judged by where the focus was.
            assert_eq!(r.key(200 * MS, vk, true, &mut out), InputVerdict::Record);
            assert_eq!(r.focus_state(201 * MS), FocusState::Unknown);
            // No query may start before the application had time to act.
            assert_eq!(r.focus_begin(250 * MS), Err(200 * MS + FOCUS_SETTLE));
            assert_eq!(r.key(250 * MS, 0x41, true, &mut out), InputVerdict::Redact);
            // Its own release is still recorded.
            assert_eq!(r.key(260 * MS, vk, false, &mut out), InputVerdict::Record);
            answer(&mut r, 320 * MS, Some(false), &mut out);
            assert_eq!(r.key(330 * MS, 0x42, true, &mut out), InputVerdict::Record);
        }
    }

    #[test]
    fn allow_list_mode_redacts_everything_not_listed() {
        let rules = RedactionRules {
            blocklist: vec![AppRule::app("1Password.exe")],
            allow_only: true,
            allowlist: vec![AppRule::app("resolve.exe")],
        };
        let mut r = Redactor::new(rules, false, true);
        let mut out = Vec::new();
        r.observe_foreground(0, editor(), true, &mut out);
        assert!(out.is_empty());
        let browser = Foreground::Window(WindowInfo {
            exe: "chrome.exe",
            title: "Mail",
        });
        r.observe_foreground(10, browser, true, &mut out);
        r.observe_foreground(20, vault(), true, &mut out);
        r.observe_foreground(30, editor(), true, &mut out);
        assert_eq!(
            kinds(&out),
            vec![
                started(RedactionReason::NotAllowedApp),
                ended(RedactionReason::NotAllowedApp),
                started(RedactionReason::BlockedApp),
                ended(RedactionReason::BlockedApp),
            ]
        );
    }

    #[test]
    fn a_lock_and_the_secure_desktop_redact_everything() {
        let mut r = clear_redactor(true);
        let mut out = Vec::new();
        r.set_locked(100, true, &mut out);
        assert_eq!(kinds(&out), vec![started(RedactionReason::SecureDesktop)]);
        assert_eq!(r.video_gate(), VideoGate::Black { fresh_after: None });
        // What the foreground looks like while locked does not matter.
        r.observe_foreground(110, editor(), false, &mut out);
        r.observe_foreground(120, Foreground::Unknown, true, &mut out);
        assert_eq!(out.len(), 1);
        r.set_locked(200, true, &mut out);
        assert_eq!(out.len(), 1);
        // Unlocked, with the editor in front: over once the video is.
        r.observe_foreground(290, editor(), true, &mut out);
        r.set_locked(300, false, &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(
            r.video_gate(),
            VideoGate::Black {
                fresh_after: Some(300)
            }
        );
        assert!(r.video_resumed(320, &mut out));
        assert_eq!(
            kinds(&out[1..]),
            vec![ended(RedactionReason::SecureDesktop)]
        );

        // A UAC prompt: the input desktop is not ours.
        out.clear();
        r.observe_foreground(400, Foreground::SecureDesktop, true, &mut out);
        assert_eq!(kinds(&out), vec![started(RedactionReason::SecureDesktop)]);
    }

    #[test]
    fn unlocking_onto_a_blocked_app_changes_the_reason_without_a_clear_moment() {
        let mut r = clear_redactor(true);
        let mut out = Vec::new();
        r.observe_foreground(50, vault(), true, &mut out);
        r.set_locked(100, true, &mut out);
        r.set_locked(200, false, &mut out);
        assert_eq!(
            kinds(&out),
            vec![
                started(RedactionReason::BlockedApp),
                ended(RedactionReason::BlockedApp),
                started(RedactionReason::SecureDesktop),
                ended(RedactionReason::SecureDesktop),
                started(RedactionReason::BlockedApp),
            ]
        );
        // Each end is at the time of the start that follows it.
        assert_eq!((out[1].t_hns, out[2].t_hns), (100, 100));
        assert_eq!((out[3].t_hns, out[4].t_hns), (200, 200));
        assert_eq!(r.video_gate(), VideoGate::Black { fresh_after: None });
    }

    #[test]
    fn new_rules_apply_at_the_next_observation() {
        let mut r = clear_redactor(false);
        let mut out = Vec::new();
        r.set_rules(RedactionRules {
            blocklist: vec![AppRule::app("resolve.exe")],
            allow_only: false,
            allowlist: Vec::new(),
        });
        r.observe_foreground(10, editor(), false, &mut out);
        assert_eq!(kinds(&out), vec![started(RedactionReason::BlockedApp)]);
        r.set_rules(RedactionRules {
            blocklist: Vec::new(),
            allow_only: false,
            allowlist: Vec::new(),
        });
        r.observe_foreground(20, editor(), false, &mut out);
        assert_eq!(kinds(&out[1..]), vec![ended(RedactionReason::BlockedApp)]);
    }

    #[test]
    fn keys_in_a_password_field_are_counted_not_recorded() {
        let mut r = clear_redactor(true);
        let mut out = Vec::new();
        assert_eq!(r.key(10 * MS, 65, true, &mut out), InputVerdict::Record);
        assert_eq!(r.key(20 * MS, 65, false, &mut out), InputVerdict::Record);

        // The focus moves into a password field (a focus event says so).
        r.focus_invalidate(100 * MS, false);
        answer(&mut r, 105 * MS, Some(true), &mut out);
        assert_eq!(kinds(&out), vec![started(RedactionReason::PasswordField)]);
        assert_eq!(out[0].t_hns, 105 * MS);
        out.clear();
        // The video and the mouse are not touched.
        assert_eq!(r.video_gate(), VideoGate::Show);
        assert!(!r.screen_redacted());
        assert_eq!(r.pointer(110 * MS, true), InputVerdict::Record);

        for (n, vk) in [72u32, 85, 78, 84, 69, 82, 50].into_iter().enumerate() {
            let t = (200 + 150 * n as i64) * MS;
            assert_eq!(r.key(t, vk, true, &mut out), InputVerdict::Redact);
            assert_eq!(
                r.key(t + 60 * MS, vk, false, &mut out),
                InputVerdict::Redact
            );
            // Answers keep arriving while the person types.
            answer(&mut r, t + 70 * MS, Some(true), &mut out);
            r.tick(t + 70 * MS, &mut out);
        }
        // Nothing is written key by key. One count per second of typing,
        // stamped when it was written.
        assert!(out.is_empty(), "{out:?}");
        r.tick(1250 * MS, &mut out);
        assert_eq!(
            out,
            vec![InputEvent {
                t_hns: 1250 * MS,
                kind: InputEventKind::InputRedacted {
                    start_hns: 200 * MS,
                    duration_hns: 900 * MS,
                    keys: 7,
                    pointer: 0
                }
            }]
        );
        out.clear();

        // One more key, then the focus leaves the field.
        assert_eq!(r.key(1400 * MS, 13, true, &mut out), InputVerdict::Redact);
        r.focus_invalidate(1400 * MS, true);
        assert_eq!(r.focus_begin(1450 * MS), Err(1400 * MS + FOCUS_SETTLE));
        answer(&mut r, 1510 * MS, Some(false), &mut out);
        assert_eq!(
            kinds(&out),
            vec![
                InputEventKind::InputRedacted {
                    start_hns: 1400 * MS,
                    duration_hns: 0,
                    keys: 1,
                    pointer: 0
                },
                ended(RedactionReason::PasswordField)
            ]
        );
        // The release of that last key arrives after the field is gone:
        // it is not recorded either.
        assert_eq!(r.key(1520 * MS, 13, false, &mut out), InputVerdict::Redact);
        assert_eq!(r.key(1600 * MS, 65, true, &mut out), InputVerdict::Record);
    }

    #[test]
    fn auto_repeat_is_one_press() {
        let mut r = clear_redactor(true);
        let mut out = Vec::new();
        r.focus_invalidate(0, false);
        answer(&mut r, 0, Some(true), &mut out);
        for n in 0..30 {
            assert_eq!(r.key(n * 30 * MS, 8, true, &mut out), InputVerdict::Redact);
        }
        r.key(900 * MS, 8, false, &mut out);
        r.focus_invalidate(950 * MS, false);
        answer(&mut r, 950 * MS, Some(false), &mut out);
        let counted: u32 = out
            .iter()
            .filter_map(|e| match e.kind {
                InputEventKind::InputRedacted { keys, .. } => Some(keys),
                _ => None,
            })
            .sum();
        assert_eq!(counted, 1);
    }

    #[test]
    fn a_key_pressed_while_the_focus_is_unknown_is_not_recorded() {
        let mut r = Redactor::new(RedactionRules::default(), true, true);
        let mut out = Vec::new();
        r.observe_foreground(0, editor(), true, &mut out);
        // No answer yet: nothing is announced until a key is pressed.
        r.tick(10 * MS, &mut out);
        assert!(out.is_empty());
        assert_eq!(r.focus_state(10 * MS), FocusState::Unknown);
        assert_eq!(r.key(20 * MS, 65, true, &mut out), InputVerdict::Redact);
        assert_eq!(kinds(&out), vec![started(RedactionReason::UnknownFocus)]);
        assert_eq!(r.key(30 * MS, 66, true, &mut out), InputVerdict::Redact);
        assert_eq!(out.len(), 1);
        // A failed query is no answer.
        answer(&mut r, 40 * MS, None, &mut out);
        assert_eq!(r.focus_state(40 * MS), FocusState::Unknown);
        assert_eq!(out.len(), 1);
        // The answer: not a password field. The redaction ends, with its count.
        answer(&mut r, 50 * MS, Some(false), &mut out);
        assert_eq!(
            kinds(&out[1..]),
            vec![
                InputEventKind::InputRedacted {
                    start_hns: 20 * MS,
                    duration_hns: 10 * MS,
                    keys: 2,
                    pointer: 0
                },
                ended(RedactionReason::UnknownFocus)
            ]
        );
        // Their releases are still not recorded; new presses are.
        assert_eq!(r.key(60 * MS, 65, false, &mut out), InputVerdict::Redact);
        assert_eq!(r.key(70 * MS, 67, true, &mut out), InputVerdict::Record);
        assert_eq!(out.len(), 3);
    }

    #[test]
    fn an_unknown_focus_that_turns_out_to_be_a_password_field_changes_the_reason() {
        let mut r = Redactor::new(RedactionRules::default(), true, true);
        let mut out = Vec::new();
        r.observe_foreground(0, editor(), true, &mut out);
        r.key(10 * MS, 65, true, &mut out);
        answer(&mut r, 20 * MS, Some(true), &mut out);
        assert_eq!(
            kinds(&out),
            vec![
                started(RedactionReason::UnknownFocus),
                InputEventKind::InputRedacted {
                    start_hns: 10 * MS,
                    duration_hns: 0,
                    keys: 1,
                    pointer: 0
                },
                ended(RedactionReason::UnknownFocus),
                started(RedactionReason::PasswordField),
            ]
        );
    }

    #[test]
    fn an_answer_goes_stale_and_a_hung_query_makes_the_focus_unknown() {
        let mut r = clear_redactor(true);
        let mut out = Vec::new();
        assert_eq!(r.focus_state(FOCUS_FRESH), FocusState::NotSecure);
        assert_eq!(r.focus_state(FOCUS_FRESH + 1), FocusState::Unknown);
        // The query hangs: no answer for two seconds. Keys are not recorded.
        let t = 2 * HNS_PER_SEC;
        assert_eq!(r.key(t, 65, true, &mut out), InputVerdict::Redact);
        assert_eq!(kinds(&out), vec![started(RedactionReason::UnknownFocus)]);
        // A password answer goes stale the same way, and stays redacted.
        answer(&mut r, t + MS, Some(true), &mut out);
        assert_eq!(r.focus_state(t + MS + FOCUS_FRESH + 1), FocusState::Unknown);
        assert_eq!(
            r.key(t + 2 * HNS_PER_SEC, 66, true, &mut out),
            InputVerdict::Redact
        );
        assert_eq!(r.active(), Some(RedactionReason::PasswordField));
    }

    #[test]
    fn an_answer_from_before_the_focus_moved_does_not_count() {
        let mut r = clear_redactor(true);
        let mut out = Vec::new();
        // A query starts, then the person clicks: the answer describes
        // the control that had the focus before the click.
        let old = r.focus_begin(100 * MS).unwrap();
        r.focus_invalidate(110 * MS, true);
        r.focus_answer(old, 120 * MS, Some(false), &mut out);
        assert_eq!(r.focus_state(120 * MS), FocusState::Unknown);
        // No query may start while the application acts on the click.
        assert_eq!(r.focus_begin(150 * MS), Err(110 * MS + FOCUS_SETTLE));
        assert_eq!(r.key(160 * MS, 65, true, &mut out), InputVerdict::Redact);
        // A second click pushes the settle time out.
        r.focus_invalidate(200 * MS, true);
        assert_eq!(r.focus_begin(250 * MS), Err(200 * MS + FOCUS_SETTLE));
        answer(&mut r, 300 * MS, Some(false), &mut out);
        assert_eq!(r.focus_state(300 * MS), FocusState::NotSecure);
        // A foreground change invalidates as well.
        r.observe_foreground(400 * MS, editor(), true, &mut out);
        assert_eq!(r.focus_state(400 * MS), FocusState::Unknown);
        r.observe_foreground(410 * MS, editor(), false, &mut out);
        answer(&mut r, 420 * MS, Some(false), &mut out);
        assert_eq!(r.focus_state(420 * MS), FocusState::NotSecure);
    }

    #[test]
    fn a_release_follows_its_press() {
        let mut r = clear_redactor(true);
        let mut out = Vec::new();
        // Shift goes down in the clear, the person clicks (focus unknown
        // for a moment), Shift comes up: recorded, and nothing starts.
        assert_eq!(r.key(10 * MS, 0xA0, true, &mut out), InputVerdict::Record);
        r.focus_invalidate(20 * MS, true);
        assert_eq!(r.focus_state(30 * MS), FocusState::Unknown);
        assert_eq!(r.key(30 * MS, 0xA0, false, &mut out), InputVerdict::Record);
        assert!(out.is_empty());
        // Tab goes down in the clear and lands in a password field; its
        // release is recorded, the next press is not.
        answer(&mut r, 200 * MS, Some(false), &mut out);
        assert_eq!(r.key(210 * MS, 9, true, &mut out), InputVerdict::Record);
        r.focus_invalidate(210 * MS, true);
        answer(&mut r, 320 * MS, Some(true), &mut out);
        assert_eq!(r.key(330 * MS, 9, false, &mut out), InputVerdict::Record);
        assert_eq!(r.key(340 * MS, 80, true, &mut out), InputVerdict::Redact);
        // A release with no press on record, while the focus is unknown,
        // is dropped without opening anything.
        let mut fresh = Redactor::new(RedactionRules::default(), true, true);
        let mut none = Vec::new();
        fresh.observe_foreground(0, editor(), true, &mut none);
        assert_eq!(fresh.key(5, 65, false, &mut none), InputVerdict::Redact);
        assert!(none.is_empty());
        // A key held from the clear into a password field: once it
        // repeats there, its release is not recorded either.
        let mut r = clear_redactor(true);
        let mut out = Vec::new();
        assert_eq!(r.key(0, 88, true, &mut out), InputVerdict::Record);
        r.focus_invalidate(10 * MS, false);
        answer(&mut r, 10 * MS, Some(true), &mut out);
        assert_eq!(r.key(20 * MS, 88, true, &mut out), InputVerdict::Redact);
        assert_eq!(r.key(30 * MS, 88, false, &mut out), InputVerdict::Redact);
    }

    #[test]
    fn everything_is_counted_while_a_blocked_app_is_in_front() {
        let mut r = clear_redactor(false);
        let mut out = Vec::new();
        assert_eq!(r.key(0, 0xA2, true, &mut out), InputVerdict::Record);
        r.observe_foreground(100 * MS, vault(), true, &mut out);
        out.clear();
        assert_eq!(r.pointer(110 * MS, false), InputVerdict::Redact);
        assert_eq!(r.pointer(120 * MS, true), InputVerdict::Redact);
        assert_eq!(r.pointer(130 * MS, true), InputVerdict::Redact);
        assert_eq!(r.key(140 * MS, 65, true, &mut out), InputVerdict::Redact);
        assert_eq!(r.key(150 * MS, 65, false, &mut out), InputVerdict::Redact);
        // Ctrl was pressed in the clear; its release here is not recorded.
        assert_eq!(r.key(160 * MS, 0xA2, false, &mut out), InputVerdict::Redact);
        // The focus state does not matter here, and opens nothing.
        answer(&mut r, 170 * MS, Some(true), &mut out);
        assert!(out.is_empty());
        r.tick(100 * MS + MARKER_WINDOW + 20 * MS, &mut out);
        assert_eq!(
            kinds(&out),
            vec![InputEventKind::InputRedacted {
                start_hns: 120 * MS,
                duration_hns: 20 * MS,
                keys: 1,
                pointer: 2
            }]
        );
        out.clear();
        // Back in the editor, where the focus has to be asked about anew.
        r.observe_foreground(2000 * MS, editor(), true, &mut out);
        assert_eq!(kinds(&out), vec![ended(RedactionReason::BlockedApp)]);
        assert_eq!(r.pointer(2010 * MS, true), InputVerdict::Record);
        assert_eq!(r.focus_state(2010 * MS), FocusState::Unknown);
    }

    #[test]
    fn a_blocked_app_replaces_a_password_redaction() {
        let mut r = clear_redactor(false);
        let mut out = Vec::new();
        r.focus_invalidate(0, false);
        answer(&mut r, 0, Some(true), &mut out);
        r.key(5 * MS, 65, true, &mut out);
        r.observe_foreground(10 * MS, vault(), true, &mut out);
        assert_eq!(
            kinds(&out),
            vec![
                started(RedactionReason::PasswordField),
                InputEventKind::InputRedacted {
                    start_hns: 5 * MS,
                    duration_hns: 0,
                    keys: 1,
                    pointer: 0
                },
                ended(RedactionReason::PasswordField),
                started(RedactionReason::BlockedApp),
            ]
        );
        // One redaction at a time, always.
        assert_eq!(r.active(), Some(RedactionReason::BlockedApp));
    }

    #[test]
    fn pausing_key_logging_ends_key_redactions_and_keeps_screen_ones() {
        let mut r = clear_redactor(false);
        let mut out = Vec::new();
        r.focus_invalidate(0, false);
        answer(&mut r, 0, Some(true), &mut out);
        r.key(MS, 65, true, &mut out);
        r.set_keys_logging(2 * MS, false, &mut out);
        assert_eq!(
            kinds(&out),
            vec![
                started(RedactionReason::PasswordField),
                InputEventKind::InputRedacted {
                    start_hns: MS,
                    duration_hns: 0,
                    keys: 1,
                    pointer: 0
                },
                ended(RedactionReason::PasswordField),
            ]
        );
        assert!(!r.focus_wanted());
        out.clear();
        // Paused: a password field is nobody's business, and nothing is
        // counted. A blocked app still blacks the video and says so.
        answer(&mut r, 3 * MS, Some(true), &mut out);
        r.tick(4 * MS, &mut out);
        assert_eq!(r.key(5 * MS, 65, true, &mut out), InputVerdict::Redact);
        assert!(out.is_empty());
        r.observe_foreground(10 * MS, vault(), true, &mut out);
        assert_eq!(r.pointer(11 * MS, true), InputVerdict::Redact);
        r.observe_foreground(20 * MS, editor(), true, &mut out);
        assert_eq!(
            kinds(&out),
            vec![
                started(RedactionReason::BlockedApp),
                ended(RedactionReason::BlockedApp)
            ]
        );
        out.clear();
        // Resumed: the focus is asked about again before any key counts.
        r.set_keys_logging(30 * MS, true, &mut out);
        assert!(r.focus_wanted());
        assert_eq!(r.focus_state(30 * MS), FocusState::Unknown);
        assert_eq!(r.key(31 * MS, 65, true, &mut out), InputVerdict::Redact);
        assert_eq!(kinds(&out), vec![started(RedactionReason::UnknownFocus)]);
    }

    #[test]
    fn a_recorder_without_key_logging_never_opens_a_key_redaction() {
        let mut r = Redactor::new(RedactionRules::default(), true, false);
        let mut out = Vec::new();
        r.observe_foreground(0, editor(), true, &mut out);
        let q = r.focus_begin(0).unwrap();
        r.focus_answer(q, 0, Some(true), &mut out);
        r.tick(10, &mut out);
        assert!(out.is_empty());
        assert_eq!(r.video_gate(), VideoGate::Show);
    }

    #[test]
    fn events_never_carry_what_caused_them() {
        let mut r = clear_redactor(true);
        let mut out = Vec::new();
        r.observe_foreground(10, vault(), true, &mut out);
        r.key(20, 65, true, &mut out);
        r.pointer(30, true);
        r.observe_foreground(40, editor(), true, &mut out);
        r.video_resumed(50, &mut out);
        assert!(out.len() >= 3);
        for e in &out {
            let line = serde_json::to_string(e).unwrap();
            assert!(!line.contains("1Password"), "{line}");
            assert!(!line.contains("Vault"), "{line}");
            assert!(!line.contains("Anna"), "{line}");
            assert!(!line.contains("\"vk\""), "{line}");
            assert!(!line.contains("\"x\""), "{line}");
        }
    }

    /// A small deterministic generator, so the walk below is the same
    /// on every run.
    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self, n: u64) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (self.0 >> 33) % n
        }
    }

    #[test]
    fn random_walks_keep_the_invariants() {
        for seed in 0..200u64 {
            let mut rng = Lcg(seed);
            let video = seed % 2 == 0;
            let mut r = Redactor::new(RedactionRules::default(), video, seed % 3 != 0);
            let mut all = Vec::new();
            let mut t: Hns = 0;
            // What the walk itself knows.
            let mut observed = false;
            let mut blocked = false;
            let mut locked = false;
            for _ in 0..400 {
                t += 1 + rng.next(300) as Hns * MS;
                let mut out = Vec::new();
                let was_redacted = r.screen_redacted();
                match rng.next(11) {
                    0 => {
                        r.observe_foreground(t, editor(), rng.next(2) == 0, &mut out);
                        (observed, blocked) = (true, false);
                    }
                    1 => {
                        r.observe_foreground(t, vault(), true, &mut out);
                        (observed, blocked) = (true, true);
                    }
                    2 => {
                        r.observe_foreground(t, Foreground::Unknown, true, &mut out);
                        (observed, blocked) = (true, true);
                    }
                    3 => {
                        locked = rng.next(2) == 0;
                        r.set_locked(t, locked, &mut out);
                    }
                    4 => {
                        if let Ok(q) = r.focus_begin(t) {
                            let a = [Some(true), Some(false), None][rng.next(3) as usize];
                            r.focus_answer(q, t, a, &mut out);
                        }
                    }
                    5 => r.focus_invalidate(t, rng.next(2) == 0),
                    6 | 7 => {
                        let vk = 65 + rng.next(4) as u32;
                        let down = rng.next(2) == 0;
                        let state = r.focus_state(t);
                        let v = r.key(t, vk, down, &mut out);
                        if down && (was_redacted || state != FocusState::NotSecure) {
                            assert_eq!(v, InputVerdict::Redact, "seed {seed}");
                        }
                    }
                    8 => {
                        let v = r.pointer(t, rng.next(2) == 0);
                        assert_eq!(v == InputVerdict::Redact, was_redacted, "seed {seed}");
                    }
                    9 => {
                        let shown = r.video_resumed(t, &mut out);
                        assert_eq!(shown, !r.screen_redacted());
                    }
                    _ => r.tick(t, &mut out),
                }
                // The video is never shown while the walk knows of a
                // reason not to.
                if !observed || blocked || locked {
                    assert!(
                        matches!(r.video_gate(), VideoGate::Black { .. }),
                        "seed {seed}"
                    );
                    assert!(r.screen_redacted(), "seed {seed}");
                }
                // And never redacted without a reason once it resumed.
                if r.video_gate() == VideoGate::Show {
                    assert!(observed && !blocked && !locked, "seed {seed}");
                }
                all.extend(out);
            }
            // Starts and ends alternate and agree, and times never go back.
            let mut open: Option<RedactionReason> = None;
            let mut last = Hns::MIN;
            for e in &all {
                assert!(e.t_hns >= last, "seed {seed}: {all:?}");
                last = e.t_hns;
                match &e.kind {
                    InputEventKind::RedactionStarted { reason, scope } => {
                        assert_eq!(open, None, "seed {seed}");
                        assert_eq!(*scope, reason.scope());
                        open = Some(*reason);
                    }
                    InputEventKind::RedactionEnded { reason, .. } => {
                        assert_eq!(open, Some(*reason), "seed {seed}");
                        open = None;
                    }
                    InputEventKind::InputRedacted {
                        start_hns,
                        duration_hns,
                        keys,
                        pointer,
                    } => {
                        assert!(open.is_some(), "seed {seed}: a count outside a redaction");
                        assert!(*duration_hns >= 0 && start_hns + duration_hns <= e.t_hns);
                        assert!(keys + pointer > 0);
                    }
                    other => panic!("unexpected event {other:?}"),
                }
            }
            assert_eq!(open, r.active(), "seed {seed}");
        }
    }
}
