//! Telling a blocked loop from a sleeping machine from a clock jump.
//!
//! The capture loops watch the session clock for discontinuities, because a
//! recording cannot continue across a suspend. A large step of the clock
//! alone does not say what happened, though. Three different things make
//! the clock run far ahead of a loop:
//!
//! - the machine slept. Devices come back in an unknown state: the session
//!   ends ([`StopReason::Suspend`](crate::stop::StopReason::Suspend)) and a
//!   new one starts after resume;
//! - one of our own calls took seconds (a driver call during a display
//!   hot-plug, a GPU timeout, an encoder rebuild, opening a Bluetooth audio
//!   endpoint). Nothing is wrong with the session: the loop resynchronises,
//!   and the time without media is declared as a gap;
//! - the process did not run although the machine was awake (frozen by a
//!   debugger, a paused virtual machine). The session ends with
//!   [`StopReason::ClockJump`](crate::stop::StopReason::ClockJump).
//!
//! Two clocks tell them apart. The session clock (QueryPerformanceCounter)
//! keeps counting while the machine sleeps; the unbiased interrupt time
//! does not. Their difference over an interval is the time spent asleep.
//! And a loop knows which part of an iteration it was in: its own short
//! sleep, or the work that calls into the OS. A long interval with the
//! machine awake is a blocked call when it covers the work, and a jump only
//! when it covers the sleep.

use crate::stop::DISCONTINUITY_THRESHOLD;
use segcap_core::model::{Hns, HNS_PER_SEC};

/// More wall time than awake time by this much means the machine slept.
/// The two clocks tick from the same hardware, so over one loop iteration
/// they differ by a clock interrupt period at most (about 16 ms).
pub const SLEEP_EVIDENCE: Hns = HNS_PER_SEC;

/// One reading of both clocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stamp {
    /// Session clock: counts through sleep.
    pub wall: Hns,
    /// Unbiased interrupt time: stands still while the machine sleeps. Any
    /// origin; only differences are used.
    pub awake: Hns,
}

impl Stamp {
    /// Read both clocks now.
    pub fn now(clock: &crate::clock::SessionClock) -> Self {
        Self {
            wall: clock.now(),
            awake: crate::clock::awake_now(),
        }
    }
}

/// The part of a loop iteration an interval covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// The loop's own sleep until the next deadline. `expected` is how long
    /// it meant to sleep.
    Idle { expected: Hns },
    /// Calls into capture, conversion, encoding or device management.
    Work,
}

/// What an interval between two stamps was.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Interval {
    /// Nothing to act on (lateness below the threshold is ordinary
    /// overload; the pacer skips slots for it).
    Normal,
    /// The machine was awake and our own calls took `took`: resynchronise
    /// and declare the gap. Never a reason to end the session.
    Blocked { took: Hns },
    /// The machine slept for about `asleep`.
    Slept { asleep: Hns },
    /// The loop slept `gap` longer than it meant to while the machine was
    /// awake: the process was frozen or the clock jumped.
    Jump { gap: Hns },
}

/// Classify the interval from `before` to `after`.
///
/// `suspend_notified` is true when the system reported a suspend or resume
/// since the last call. It turns a long interval into `Slept` even when the
/// two clocks show no sleep (a notification is the better witness), but it
/// never turns a short interval into anything.
pub fn classify(before: Stamp, after: Stamp, phase: Phase, suspend_notified: bool) -> Interval {
    let wall = after.wall.saturating_sub(before.wall);
    let awake = after.awake.saturating_sub(before.awake).max(0);
    let asleep = wall.saturating_sub(awake);
    if asleep > SLEEP_EVIDENCE {
        return Interval::Slept { asleep };
    }
    let excess = match phase {
        Phase::Idle { expected } => wall.saturating_sub(expected.max(0)),
        Phase::Work => wall,
    };
    if excess <= DISCONTINUITY_THRESHOLD {
        return Interval::Normal;
    }
    if suspend_notified {
        return Interval::Slept { asleep: excess };
    }
    match phase {
        Phase::Idle { .. } => Interval::Jump { gap: excess },
        Phase::Work => Interval::Blocked { took: wall },
    }
}

/// How much silence the audio loop may synthesise in one step while it
/// catches up after falling behind (a slow endpoint reopen). Bounded so the
/// PCM buffer never grows in proportion to the time lost.
pub const AUDIO_CATCH_UP_STEP: Hns = HNS_PER_SEC;

/// Catch-up steps per loop iteration: enough to recover faster than time
/// passes even when every iteration contains a slow call.
pub const AUDIO_CATCH_UP_STEPS: u32 = 8;

/// Delay before the next attempt to open the default audio endpoint after
/// `failures` consecutive failures: 1 s, doubling to 16 s. An endpoint that
/// takes seconds to refuse (a Bluetooth device out of range) must not be
/// asked every second.
pub fn audio_reopen_delay(failures: u32) -> std::time::Duration {
    std::time::Duration::from_secs(1 << failures.min(4))
}

/// A short, stable tag for an audio endpoint, derived from its device id:
/// `ep-` and eight hex digits. It lets a reader of `audio_endpoint` events
/// tell one device from another without the device's name, which is
/// personal text (it usually contains the owner's name) and would be
/// recorded even while input logging is paused.
pub fn endpoint_tag(device_id: &str) -> String {
    // FNV-1a, 64 bit, folded to 32: stable across runs and builds.
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in device_id.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("ep-{:08x}", (h >> 32) as u32 ^ h as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: Hns = HNS_PER_SEC;
    const FRAME: Hns = S / 30;

    fn at(wall: Hns, awake: Hns) -> Stamp {
        Stamp { wall, awake }
    }

    #[test]
    fn ordinary_iterations_are_normal() {
        let idle = Phase::Idle { expected: FRAME };
        // On time, a little late, and late by seconds of overload.
        for late in [0, FRAME / 2, S, DISCONTINUITY_THRESHOLD] {
            let after = at(FRAME + late, FRAME + late);
            assert_eq!(
                classify(at(0, 0), after, idle, false),
                Interval::Normal,
                "{late}"
            );
        }
        // Work that takes up to the threshold.
        for took in [FRAME / 4, S, DISCONTINUITY_THRESHOLD] {
            assert_eq!(
                classify(at(0, 0), at(took, took), Phase::Work, false),
                Interval::Normal
            );
        }
        // A stale suspend notice does not turn a short interval into sleep.
        assert_eq!(
            classify(at(0, 0), at(FRAME, FRAME), idle, true),
            Interval::Normal
        );
    }

    #[test]
    fn a_blocked_call_is_not_a_jump() {
        // check_topology during a hot-plug, a GPU timeout, an encoder
        // rebuild: 8, 20 and 90 seconds inside our own calls, machine awake.
        for took in [8 * S, 20 * S, 90 * S] {
            assert_eq!(
                classify(
                    at(100 * S, 40 * S),
                    at(100 * S + took, 40 * S + took),
                    Phase::Work,
                    false
                ),
                Interval::Blocked { took }
            );
        }
        // The awake clock is coarse (one interrupt period): still blocked.
        let took = 6 * S;
        assert_eq!(
            classify(at(0, 0), at(took, took - 160_000), Phase::Work, false),
            Interval::Blocked { took }
        );
    }

    #[test]
    fn sleep_is_seen_in_either_phase() {
        // Three hours asleep across the loop's own sleep.
        let asleep = 3 * 3600 * S;
        assert_eq!(
            classify(
                at(0, 0),
                at(asleep + FRAME, FRAME),
                Phase::Idle { expected: FRAME },
                false
            ),
            Interval::Slept { asleep }
        );
        // The machine went to sleep while a call was in progress.
        assert_eq!(
            classify(at(0, 0), at(asleep + S, S), Phase::Work, false),
            Interval::Slept { asleep }
        );
        // A short sleep (lid closed and opened) still counts: devices were
        // powered down.
        assert_eq!(
            classify(at(0, 0), at(3 * S, S / 2), Phase::Work, false),
            Interval::Slept {
                asleep: 3 * S - S / 2
            }
        );
        // The system said so, and the clocks do not show it (they are read
        // from the same source on some virtual machines).
        assert_eq!(
            classify(at(0, 0), at(30 * S, 30 * S), Phase::Work, true),
            Interval::Slept { asleep: 30 * S }
        );
    }

    #[test]
    fn a_frozen_process_is_a_jump_only_across_the_sleep() {
        // Awake machine, the loop asked for one frame of sleep and got 12 s.
        let gap = 12 * S;
        assert_eq!(
            classify(
                at(0, 0),
                at(FRAME + gap, FRAME + gap),
                Phase::Idle { expected: FRAME },
                false
            ),
            Interval::Jump { gap }
        );
        // One unit past the threshold is a jump, the threshold itself not.
        let idle = Phase::Idle { expected: 0 };
        let t = DISCONTINUITY_THRESHOLD;
        assert_eq!(classify(at(0, 0), at(t, t), idle, false), Interval::Normal);
        assert_eq!(
            classify(at(0, 0), at(t + 1, t + 1), idle, false),
            Interval::Jump { gap: t + 1 }
        );
        // The same 12 s inside the work phase is a blocked call.
        assert_eq!(
            classify(at(0, 0), at(gap, gap), Phase::Work, false),
            Interval::Blocked { took: gap }
        );
    }

    #[test]
    fn odd_clock_readings_do_not_panic_or_invent_sleep() {
        // The awake clock ran ahead of the wall clock (rounding).
        assert_eq!(
            classify(at(0, 0), at(S, S + 200_000), Phase::Work, false),
            Interval::Normal
        );
        // The awake clock went backwards (never observed; must not wrap).
        assert_eq!(
            classify(at(0, 10 * S), at(FRAME, 0), Phase::Work, false),
            Interval::Normal
        );
        // Extremes saturate.
        let i = classify(at(i64::MIN, 0), at(i64::MAX, 0), Phase::Work, false);
        assert!(matches!(i, Interval::Slept { .. }));
    }

    #[test]
    fn endpoint_tags_are_stable_and_carry_no_name() {
        let id = "{0.0.0.00000000}.{6f1c3b0a-27a4-4b1e-9a57-3c7d6c1f2e11}";
        let tag = endpoint_tag(id);
        assert_eq!(tag, endpoint_tag(id));
        assert_eq!(tag.len(), 11);
        assert!(tag.starts_with("ep-"));
        assert!(tag[3..].chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(tag, endpoint_tag("{0.0.0.00000000}.{other}"));
        // Whatever goes in, only the tag shape comes out.
        let named = endpoint_tag("Anna's AirPods Pro");
        assert!(!named.contains("Anna") && named.len() == 11);
        // Pinned: tags must not change between builds.
        assert_eq!(endpoint_tag(""), "ep-4fd0bfc1");
    }

    #[test]
    fn audio_reopen_backs_off() {
        let secs = |n| audio_reopen_delay(n).as_secs();
        assert_eq!(
            (0..6).map(secs).collect::<Vec<_>>(),
            vec![1, 2, 4, 8, 16, 16]
        );
        assert_eq!(secs(u32::MAX), 16);
    }
}
