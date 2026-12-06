//! Pure input-event helpers used by the hook thread: mouse-move coalescing,
//! modifier tracking, the pointer-on-captured-monitor flag and the hook
//! health watchdog.

use segcap_core::model::{Hns, InputEvent, InputEventKind, Modifiers, HNS_PER_MS, HNS_PER_SEC};

/// Limits mouse-move events to at most one per frame interval while never
/// losing the final resting position.
///
/// - A move at least `interval` after the last emitted move is emitted at once.
/// - Otherwise it replaces the pending move.
/// - The pending move is emitted by [`MouseCoalescer::poll`] once the interval
///   has elapsed (a timer drives this), and by [`MouseCoalescer::flush`]
///   before any other event so ordering is preserved (a click at a position
///   always follows the move to that position).
#[derive(Debug, Clone)]
pub struct MouseCoalescer {
    interval: Hns,
    last_emit: Option<Hns>,
    pending: Option<(Hns, i32, i32)>,
}

impl MouseCoalescer {
    pub fn new(interval: Hns) -> Self {
        Self {
            interval: interval.max(0),
            last_emit: None,
            pending: None,
        }
    }

    fn due(&self, t: Hns) -> bool {
        self.last_emit.is_none_or(|last| t - last >= self.interval)
    }

    pub fn on_move(&mut self, t: Hns, x: i32, y: i32) -> Option<InputEvent> {
        if self.due(t) {
            self.pending = None;
            self.last_emit = Some(t);
            Some(mv(t, x, y))
        } else {
            self.pending = Some((t, x, y));
            None
        }
    }

    /// Emit the pending move if its interval has elapsed by `now`.
    pub fn poll(&mut self, now: Hns) -> Option<InputEvent> {
        if self.pending.is_some() && self.due(now) {
            self.flush()
        } else {
            None
        }
    }

    /// Emit the pending move unconditionally (before a non-move event).
    pub fn flush(&mut self) -> Option<InputEvent> {
        let (t, x, y) = self.pending.take()?;
        self.last_emit = Some(t);
        Some(mv(t, x, y))
    }
}

fn mv(t: Hns, x: i32, y: i32) -> InputEvent {
    InputEvent {
        t_hns: t,
        kind: InputEventKind::MouseMove { x, y },
    }
}

/// Virtual-key codes for modifier keys (WinUser.h).
pub mod vk {
    pub const SHIFT: u32 = 0x10;
    pub const CONTROL: u32 = 0x11;
    pub const MENU: u32 = 0x12;
    pub const LWIN: u32 = 0x5B;
    pub const RWIN: u32 = 0x5C;
    pub const LSHIFT: u32 = 0xA0;
    pub const RSHIFT: u32 = 0xA1;
    pub const LCONTROL: u32 = 0xA2;
    pub const RCONTROL: u32 = 0xA3;
    pub const LMENU: u32 = 0xA4;
    pub const RMENU: u32 = 0xA5;
}

/// The modifier keys in the order of [`ModifierTracker`]'s state.
const MODIFIER_KEYS: [u32; 8] = [
    vk::LSHIFT,
    vk::RSHIFT,
    vk::LCONTROL,
    vk::RCONTROL,
    vk::LMENU,
    vk::RMENU,
    vk::LWIN,
    vk::RWIN,
];

/// Low-level hooks report the sided codes (VK_LSHIFT, ...); the generic
/// codes are mapped to the left key.
fn modifier_slot(vk_code: u32) -> Option<usize> {
    let sided = match vk_code {
        vk::SHIFT => vk::LSHIFT,
        vk::CONTROL => vk::LCONTROL,
        vk::MENU => vk::LMENU,
        other => other,
    };
    MODIFIER_KEYS.iter().position(|k| *k == sided)
}

/// Tracks left/right modifier state from the low-level key stream itself
/// (`GetKeyState` is not updated yet when a low-level hook runs).
///
/// A modifier whose press was redacted (it was typed into a password
/// field, or while a blocked application was in front) is tracked but not
/// reported: the `modifiers` of the key events that are recorded, and
/// what a reader derives from them for mouse actions, say nothing about a
/// key press that is not in the recording.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ModifierTracker {
    down: [bool; 8],
    /// Down, by a press that was not recorded.
    hidden: [bool; 8],
}

impl ModifierTracker {
    /// Apply a key transition that is recorded, or would be if input
    /// logging were on.
    pub fn update(&mut self, vk_code: u32, down: bool) {
        self.apply(vk_code, down, true);
    }

    /// Apply a key transition. `recorded`: the event goes into the
    /// recording. A press that does not is hidden until the key is
    /// released; an auto-repeat does not change what its press was.
    pub fn apply(&mut self, vk_code: u32, down: bool, recorded: bool) {
        let Some(slot) = modifier_slot(vk_code) else {
            return;
        };
        if down && !self.down[slot] {
            self.hidden[slot] = !recorded;
        } else if !down {
            self.hidden[slot] = false;
        }
        self.down[slot] = down;
    }

    /// Replace the tracked state with what the keyboard reports right now
    /// (`is_down` wraps `GetAsyncKeyState`). Key-up events that never reach
    /// the hook (Win+L locks the workstation before the release, an
    /// elevated window had the focus) otherwise leave a modifier stuck down
    /// on every following key event. Returns true when anything changed.
    /// A modifier whose press was hidden stays hidden for as long as it
    /// is held.
    pub fn resync(&mut self, is_down: impl Fn(u32) -> bool) -> bool {
        let before = *self;
        for (slot, key) in MODIFIER_KEYS.iter().enumerate() {
            self.down[slot] = is_down(*key);
            self.hidden[slot] &= self.down[slot];
        }
        *self != before
    }

    fn shown(&self, slot: usize) -> bool {
        self.down[slot] && !self.hidden[slot]
    }

    pub fn modifiers(&self) -> Modifiers {
        Modifiers {
            shift: self.shown(0) || self.shown(1),
            ctrl: self.shown(2) || self.shown(3),
            alt: self.shown(4) || self.shown(5),
            win: self.shown(6) || self.shown(7),
        }
    }
}

/// Remembers whether the pointer is on the recorded monitor and reports
/// transitions, so the event stream carries one flag event per crossing
/// instead of a flag on every mouse event.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PointerTracker {
    on_captured: Option<bool>,
}

impl PointerTracker {
    /// `Some(on)` when the state changed (the first observation counts).
    pub fn update(&mut self, on: bool) -> Option<bool> {
        if self.on_captured == Some(on) {
            return None;
        }
        self.on_captured = Some(on);
        Some(on)
    }

    /// As [`PointerTracker::update`], for the caller that knows whether
    /// the screen is being redacted. While it is, or before the foreground
    /// has been looked at for the first time, nothing about the pointer is
    /// reported, not even which monitor it is on; the state is forgotten,
    /// so the first observation afterwards is reported afresh.
    pub fn observe(&mut self, on: bool, screen_redacted: bool) -> Option<bool> {
        if screen_redacted {
            self.reset();
            return None;
        }
        self.update(on)
    }

    /// Forget the state (the recorded monitor moved): the next observation
    /// is reported again.
    pub fn reset(&mut self) {
        self.on_captured = None;
    }
}

/// What the hook thread should do after a watchdog check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchdogAction {
    Nothing,
    /// The hooks went blind: record it and reinstall them.
    Blind,
    /// Still blind a while later: try reinstalling once more.
    Reinstall,
}

/// Detects hooks that silently stopped receiving input.
///
/// Windows removes a low-level hook whose callback was too slow, and does
/// not call hooks at all while an elevated window has the focus. Either way
/// the OS keeps counting user input (`GetLastInputInfo`) that the recorder
/// never sees. The watchdog compares the two on the hook thread's timer:
/// when the OS input time keeps advancing for [`InputWatchdog::BLIND_AFTER`]
/// without a single hook callback, the hooks are blind.
#[derive(Debug, Clone, Default)]
pub struct InputWatchdog {
    last_hook: Option<Hns>,
    last_os_input: Option<u32>,
    /// Start of the current run of OS input that no hook callback matched.
    unseen_since: Option<Hns>,
    last_unseen: Option<Hns>,
    blind: bool,
    last_reinstall: Option<Hns>,
}

impl InputWatchdog {
    /// Unseen input must persist this long before the hooks count as blind.
    pub const BLIND_AFTER: Hns = 2 * HNS_PER_SEC;
    /// A hook callback this recent explains an advance of the OS input time.
    const HOOK_RECENT: Hns = 500 * HNS_PER_MS;
    /// A pause this long in the unseen input starts the measurement over,
    /// so two isolated events minutes apart never add up to "blind".
    const RUN_BREAK: Hns = 5 * HNS_PER_SEC;
    /// While blind, hooks are reinstalled at most this often.
    pub const REINSTALL_EVERY: Hns = 30 * HNS_PER_SEC;

    pub fn is_blind(&self) -> bool {
        self.blind
    }

    /// A hook callback fired at `now`. Returns true when this ends a blind
    /// episode (the caller records `input_restored`).
    pub fn on_hook(&mut self, now: Hns) -> bool {
        self.last_hook = Some(now);
        self.unseen_since = None;
        self.last_unseen = None;
        std::mem::take(&mut self.blind)
    }

    /// Timer check at `now`; `os_input_tick` is the `dwTime` of
    /// `GetLastInputInfo` (any value that changes when the OS sees input).
    pub fn on_timer(&mut self, now: Hns, os_input_tick: u32) -> WatchdogAction {
        let advanced = self.last_os_input.is_some_and(|t| t != os_input_tick);
        self.last_os_input = Some(os_input_tick);
        if !advanced {
            return WatchdogAction::Nothing;
        }
        if self.last_hook.is_some_and(|h| now - h < Self::HOOK_RECENT) {
            return WatchdogAction::Nothing;
        }
        if self.last_unseen.is_none_or(|t| now - t > Self::RUN_BREAK) {
            self.unseen_since = Some(now);
        }
        self.last_unseen = Some(now);
        let since = self.unseen_since.unwrap_or(now);
        if now - since < Self::BLIND_AFTER {
            return WatchdogAction::Nothing;
        }
        if !self.blind {
            self.blind = true;
            self.last_reinstall = Some(now);
            return WatchdogAction::Blind;
        }
        if self
            .last_reinstall
            .is_none_or(|t| now - t >= Self::REINSTALL_EVERY)
        {
            self.last_reinstall = Some(now);
            return WatchdogAction::Reinstall;
        }
        WatchdogAction::Nothing
    }
}

/// Notifications that arrived while their handler could not run, kept in
/// order until it can. The input thread's state is borrowed while one of
/// its callbacks runs, and some Win32 calls made inside a callback dispatch
/// further messages (a window procedure is re-entered): what arrives then
/// must wait, not be dropped. Bounded: beyond `cap` the oldest entry goes.
#[derive(Debug)]
pub struct Deferred<T> {
    queue: std::collections::VecDeque<T>,
    cap: usize,
    dropped: u64,
}

impl<T> Deferred<T> {
    pub fn new(cap: usize) -> Self {
        Self {
            queue: std::collections::VecDeque::new(),
            cap: cap.max(1),
            dropped: 0,
        }
    }

    pub fn push(&mut self, item: T) {
        if self.queue.len() >= self.cap {
            self.queue.pop_front();
            self.dropped += 1;
        }
        self.queue.push_back(item);
    }

    /// The oldest entry, to be handled now. Give it back with
    /// [`Deferred::put_back`] if the handler still cannot run.
    pub fn take(&mut self) -> Option<T> {
        self.queue.pop_front()
    }

    /// Return an entry obtained from [`Deferred::take`] to the front.
    pub fn put_back(&mut self, item: T) {
        self.queue.push_front(item);
    }

    pub fn len(&self) -> usize {
        self.queue.len()
    }

    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    /// Entries lost to the bound.
    pub fn dropped(&self) -> u64 {
        self.dropped
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const I: Hns = 166_666; // 60 fps

    fn xy(e: &InputEvent) -> (Hns, i32, i32) {
        match e.kind {
            InputEventKind::MouseMove { x, y } => (e.t_hns, x, y),
            _ => panic!("not a move"),
        }
    }

    #[test]
    fn first_move_emits_and_bursts_coalesce() {
        let mut c = MouseCoalescer::new(I);
        assert_eq!(xy(&c.on_move(0, 1, 1).unwrap()), (0, 1, 1));
        for k in 1..10 {
            assert!(c.on_move(k * 1000, k as i32, 0).is_none());
        }
        // Timer before the interval: nothing.
        assert!(c.poll(I - 1).is_none());
        // Timer after: the latest position, with its own timestamp.
        assert_eq!(xy(&c.poll(I).unwrap()), (9000, 9, 0));
        assert!(c.poll(10 * I).is_none());
    }

    #[test]
    fn at_most_one_move_per_interval() {
        let mut c = MouseCoalescer::new(I);
        let mut emitted = Vec::new();
        // 1 kHz mouse for one second, timer every 1 ms too.
        for ms in 0..1000i64 {
            let t = ms * 10_000;
            if let Some(e) = c.on_move(t, ms as i32, 0) {
                emitted.push(e.t_hns);
            }
            if let Some(e) = c.poll(t) {
                emitted.push(e.t_hns);
            }
        }
        for w in emitted.windows(2) {
            assert!(w[1] > w[0]);
        }
        assert!(emitted.len() <= 61, "{}", emitted.len());
        assert!(emitted.len() >= 50, "{}", emitted.len());
    }

    #[test]
    fn flush_preserves_order_before_click() {
        let mut c = MouseCoalescer::new(I);
        c.on_move(0, 0, 0);
        c.on_move(10, 5, 5);
        assert_eq!(xy(&c.flush().unwrap()), (10, 5, 5));
        assert!(c.flush().is_none());
    }

    #[test]
    fn modifier_tracking() {
        let mut m = ModifierTracker::default();
        m.update(vk::LCONTROL, true);
        m.update(vk::RSHIFT, true);
        assert_eq!(
            m.modifiers(),
            Modifiers {
                ctrl: true,
                shift: true,
                alt: false,
                win: false
            }
        );
        m.update(vk::LCONTROL, false);
        m.update(vk::RWIN, true);
        m.update(0x41, true); // 'A' does not change modifiers
        assert_eq!(
            m.modifiers(),
            Modifiers {
                ctrl: false,
                shift: true,
                alt: false,
                win: true
            }
        );
        // Both Ctrl keys: releasing one keeps ctrl held.
        m.update(vk::LCONTROL, true);
        m.update(vk::RCONTROL, true);
        m.update(vk::RCONTROL, false);
        assert!(m.modifiers().ctrl);
    }

    #[test]
    fn a_modifier_whose_press_was_redacted_is_not_reported() {
        let shift = Modifiers {
            shift: true,
            ..Modifiers::default()
        };
        let mut m = ModifierTracker::default();
        // Shift goes down while keys are redacted (a password field).
        m.apply(vk::LSHIFT, true, false);
        assert_eq!(m.modifiers(), Modifiers::default());
        // Its auto-repeat arrives after the redaction: still the press
        // that is not in the recording.
        m.apply(vk::LSHIFT, true, true);
        assert_eq!(m.modifiers(), Modifiers::default());
        // Looking at the keyboard does not bring it out either.
        m.resync(|k| k == vk::LSHIFT);
        assert_eq!(m.modifiers(), Modifiers::default());
        // The other Shift, pressed in the clear, is reported.
        m.apply(vk::RSHIFT, true, true);
        assert_eq!(m.modifiers(), shift);
        m.apply(vk::RSHIFT, false, true);
        assert_eq!(m.modifiers(), Modifiers::default());
        // Released and pressed again in the clear: an ordinary key.
        m.apply(vk::LSHIFT, false, false);
        m.apply(vk::LSHIFT, true, true);
        assert_eq!(m.modifiers(), shift);

        // The other way round: pressed in the clear, held into a
        // redaction. The press is in the recording, so the modifier
        // stays reported while its repeats are redacted, until the
        // release (which is recorded, see `Redactor::key`).
        let mut m = ModifierTracker::default();
        m.apply(vk::LCONTROL, true, true);
        m.apply(vk::LCONTROL, true, false);
        assert!(m.modifiers().ctrl);
        m.apply(vk::LCONTROL, false, true);
        assert_eq!(m.modifiers(), Modifiers::default());

        // A hidden modifier that was released without the hook seeing it
        // is forgotten by a look at the keyboard.
        let mut m = ModifierTracker::default();
        m.apply(vk::LMENU, true, false);
        assert!(m.resync(|_| false));
        m.resync(|k| k == vk::LMENU);
        assert!(m.modifiers().alt);
        // The generic codes count as the left key.
        let mut m = ModifierTracker::default();
        m.apply(vk::SHIFT, true, false);
        m.apply(vk::LSHIFT, true, true);
        assert_eq!(m.modifiers(), Modifiers::default());
    }

    #[test]
    fn resync_clears_stuck_modifiers() {
        let mut m = ModifierTracker::default();
        // Win+L: the Win key-down was seen, the workstation locked, and the
        // key-up went to the secure desktop.
        m.update(vk::LWIN, true);
        m.update(vk::LCONTROL, true);
        assert!(m.modifiers().win && m.modifiers().ctrl);
        // On unlock nothing is physically held.
        assert!(m.resync(|_| false));
        assert_eq!(m.modifiers(), Modifiers::default());
        assert!(!m.resync(|_| false));
        // Resync also picks up a key that is held right now.
        assert!(m.resync(|k| k == vk::RMENU));
        assert!(m.modifiers().alt && !m.modifiers().win);
    }

    #[test]
    fn pointer_flag_reports_transitions_only() {
        let mut p = PointerTracker::default();
        assert_eq!(p.update(true), Some(true));
        assert_eq!(p.update(true), None);
        assert_eq!(p.update(false), Some(false));
        assert_eq!(p.update(false), None);
        assert_eq!(p.update(true), Some(true));
        p.reset();
        assert_eq!(p.update(true), Some(true));
    }

    #[test]
    fn the_pointer_is_not_reported_while_the_screen_is_redacted() {
        // The input thread's start: the pointer position is asked for
        // once before any mouse event. Nothing is known about the
        // foreground yet, which counts as redacted.
        let mut p = PointerTracker::default();
        assert_eq!(p.observe(true, true), None);
        assert_eq!(p.observe(false, true), None);
        // After the first look found the screen clear, the first
        // observation is reported.
        assert_eq!(p.observe(true, false), Some(true));
        assert_eq!(p.observe(true, false), None);
        // A redaction forgets the state: nothing during it, and the
        // pointer is reported afresh afterwards even if it is where it
        // was.
        assert_eq!(p.observe(false, true), None);
        assert_eq!(p.observe(true, false), Some(true));
    }

    const MS: Hns = HNS_PER_MS;

    #[test]
    fn watchdog_stays_quiet_while_hooks_see_the_input() {
        let mut w = InputWatchdog::default();
        let mut tick = 1000u32;
        for step in 0..600i64 {
            let now = step * 16 * MS;
            // The user types: every OS input is preceded by a hook callback.
            if step % 3 == 0 {
                assert!(!w.on_hook(now - MS));
                tick += 48;
            }
            assert_eq!(w.on_timer(now, tick), WatchdogAction::Nothing);
        }
        // Idle: nothing advances, nothing happens.
        for step in 600..1200i64 {
            assert_eq!(w.on_timer(step * 16 * MS, tick), WatchdogAction::Nothing);
        }
        assert!(!w.is_blind());
    }

    #[test]
    fn watchdog_detects_blind_hooks_and_recovery() {
        let mut w = InputWatchdog::default();
        let mut tick = 0u32;
        let mut now = 0;
        assert_eq!(w.on_timer(now, tick), WatchdogAction::Nothing);
        w.on_hook(now);
        // An elevated window takes the focus: the OS keeps seeing input,
        // the hooks see none.
        let mut actions = Vec::new();
        for _ in 0..(40 * 1000 / 16) {
            now += 16 * MS;
            tick += 16;
            let a = w.on_timer(now, tick);
            if a != WatchdogAction::Nothing {
                actions.push((now, a));
            }
        }
        assert_eq!(actions.len(), 2, "{actions:?}");
        let (t_blind, a) = actions[0];
        assert_eq!(a, WatchdogAction::Blind);
        // Declared about two seconds after the last hook callback.
        assert!(t_blind >= InputWatchdog::BLIND_AFTER);
        assert!(t_blind <= InputWatchdog::BLIND_AFTER + SEC, "{t_blind}");
        assert_eq!(actions[1].1, WatchdogAction::Reinstall);
        assert!(actions[1].0 - t_blind >= InputWatchdog::REINSTALL_EVERY);
        assert!(w.is_blind());
        // Focus returns to a normal window: the first callback restores.
        assert!(w.on_hook(now + MS));
        assert!(!w.is_blind());
        assert!(!w.on_hook(now + 2 * MS));
        assert_eq!(w.on_timer(now + 3 * MS, tick + 1), WatchdogAction::Nothing);
    }

    const SEC: Hns = HNS_PER_SEC;

    #[test]
    fn isolated_unseen_events_do_not_add_up() {
        let mut w = InputWatchdog::default();
        assert_eq!(w.on_timer(0, 1), WatchdogAction::Nothing);
        // One unseen event per minute (say a touch the mouse hook does not
        // report): each starts a new run, none lasts two seconds.
        for k in 1..30i64 {
            assert_eq!(
                w.on_timer(k * 60 * SEC, 1 + k as u32),
                WatchdogAction::Nothing
            );
        }
        assert!(!w.is_blind());
        // A callback slightly before the OS time advances explains it.
        let now = 31 * 60 * SEC;
        w.on_hook(now);
        for k in 0..400i64 {
            let t = now + k * 16 * MS;
            if k % 20 == 0 {
                w.on_hook(t);
            }
            assert_eq!(w.on_timer(t + MS, 1000 + k as u32), WatchdogAction::Nothing);
        }
    }

    #[test]
    fn deferred_notifications_keep_their_order() {
        let mut q = Deferred::new(3);
        // Lock, then unlock, arrive while the handler is busy.
        q.push("lock");
        q.push("unlock");
        // First attempt: still busy, the entry goes back to the front.
        let first = q.take().unwrap();
        q.put_back(first);
        assert_eq!(q.len(), 2);
        // Later the handler runs: same order as they arrived.
        assert_eq!(q.take(), Some("lock"));
        assert_eq!(q.take(), Some("unlock"));
        assert_eq!(q.take(), None);
        assert!(q.is_empty());
        // Bounded: the oldest goes, and that is counted.
        for n in ["a", "b", "c", "d"] {
            q.push(n);
        }
        assert_eq!(q.dropped(), 1);
        assert_eq!(q.take(), Some("b"));
    }
}
