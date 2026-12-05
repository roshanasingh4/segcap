//! Pure input-event helpers used by the hook thread: mouse-move coalescing
//! and modifier tracking.

use segcap_core::model::{Hns, InputEvent, InputEventKind, Modifiers};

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

/// Tracks left/right modifier state from the low-level key stream itself
/// (`GetKeyState` is not updated yet when a low-level hook runs).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ModifierTracker {
    lshift: bool,
    rshift: bool,
    lctrl: bool,
    rctrl: bool,
    lalt: bool,
    ralt: bool,
    lwin: bool,
    rwin: bool,
}

impl ModifierTracker {
    /// Apply a key transition. Low-level hooks report the sided codes
    /// (VK_LSHIFT, ...); the generic codes are mapped to the left key.
    pub fn update(&mut self, vk_code: u32, down: bool) {
        match vk_code {
            vk::LSHIFT | vk::SHIFT => self.lshift = down,
            vk::RSHIFT => self.rshift = down,
            vk::LCONTROL | vk::CONTROL => self.lctrl = down,
            vk::RCONTROL => self.rctrl = down,
            vk::LMENU | vk::MENU => self.lalt = down,
            vk::RMENU => self.ralt = down,
            vk::LWIN => self.lwin = down,
            vk::RWIN => self.rwin = down,
            _ => {}
        }
    }

    pub fn modifiers(&self) -> Modifiers {
        Modifiers {
            ctrl: self.lctrl || self.rctrl,
            shift: self.lshift || self.rshift,
            alt: self.lalt || self.ralt,
            win: self.lwin || self.rwin,
        }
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
}
