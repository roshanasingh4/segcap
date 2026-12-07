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
//!
//! With one exception: a call that has not returned after [`MAX_BLOCKED`]
//! is no longer treated as a slow call. A process frozen in the middle of
//! its work looks exactly like that from the inside, and a session with a
//! hole of minutes or hours in it is not one recording. Past the bound the
//! interval is a jump, and the session ends restartably.

use crate::stop::DISCONTINUITY_THRESHOLD;
use segcap_core::model::{Hns, HNS_PER_SEC};

/// More wall time than awake time by this much means the machine slept.
/// The two clocks tick from the same hardware, so over one loop iteration
/// they differ by a clock interrupt period at most (about 16 ms).
pub const SLEEP_EVIDENCE: Hns = HNS_PER_SEC;

/// The longest time inside the loop's own calls that still counts as a
/// blocked call. Longer than that, with the machine awake, is a
/// [`Interval::Jump`].
///
/// 90 seconds is beyond every wait these calls are known for (a display
/// driver during a hot-plug, a GPU timeout and reset, an encoder rebuild:
/// seconds to a few tens of seconds), so a slow machine does not lose its
/// session to it. And it is short enough that what is left when it is
/// exceeded, a process that was frozen while it happened to be working (a
/// debugger, a paused virtual machine, a suspended process), ends the
/// session like the same freeze caught in the loop's sleep does, instead
/// of continuing it with one `video_gap` as long as the freeze.
pub const MAX_BLOCKED: Hns = 90 * HNS_PER_SEC;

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
    /// The machine was awake and our own calls took `took`, at most
    /// [`MAX_BLOCKED`]: resynchronise and declare the gap. Never a reason
    /// to end the session.
    Blocked { took: Hns },
    /// The machine slept for about `asleep`.
    Slept { asleep: Hns },
    /// The loop did not run for `gap` while the machine was awake: it
    /// slept that much longer than it meant to, or its work took longer
    /// than [`MAX_BLOCKED`]. The process was frozen or the clock jumped.
    Jump { gap: Hns },
}

/// How long the machine slept between `before` and `after`, as the two
/// clocks measure it: the wall time the awake clock did not count. Zero
/// when that is not more than [`SLEEP_EVIDENCE`].
///
/// This is narrower than [`Interval::Slept`], which [`classify`] also
/// answers for a long interval that coincided with a suspend or resume
/// notice although the clocks show no sleep. Such an interval ends the
/// session as a suspend, but it is no measured sleep: whoever restarts
/// the recording must not be told that the machine slept.
pub fn measured_sleep(before: Stamp, after: Stamp) -> Hns {
    let wall = after.wall.saturating_sub(before.wall);
    let awake = after.awake.saturating_sub(before.awake).max(0);
    let asleep = wall.saturating_sub(awake);
    if asleep > SLEEP_EVIDENCE {
        asleep
    } else {
        0
    }
}

/// Classify the interval from `before` to `after`.
///
/// `suspend_notified` is true when the system reported a suspend or resume
/// since the last call. It turns a long interval into `Slept` even when the
/// two clocks show no sleep (a notification is the better witness), but it
/// never turns a short interval into anything.
pub fn classify(before: Stamp, after: Stamp, phase: Phase, suspend_notified: bool) -> Interval {
    let wall = after.wall.saturating_sub(before.wall);
    let asleep = measured_sleep(before, after);
    if asleep > 0 {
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
        Phase::Work if wall > MAX_BLOCKED => Interval::Jump { gap: wall },
        Phase::Work => Interval::Blocked { took: wall },
    }
}

/// What to do with a slot once the calls that fetch its frame returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AfterCapture {
    /// The slot's time is still right for the frame: encode it there.
    Keep,
    /// The calls blocked for longer than a frame may be held: the frame
    /// they returned belongs to now, not to the slot that was due when
    /// they began. Take the slot that is due now and encode it there.
    Retick,
    /// The calls took longer than [`MAX_BLOCKED`]: encode nothing. The
    /// loop classifies the interval next and ends the session.
    Abandon,
}

/// Decide that for a slot whose presentation time is `slot_pts`, with the
/// session clock reading `now` after the capture calls. `max_hold` is the
/// longest one frame may be shown
/// (`segcap_core::segmenter::MAX_VIDEO_HOLD`).
///
/// The slot is chosen before the display layout is checked and the source
/// is polled. Either can block for seconds, and the frame that comes back
/// shows the screen as it is afterwards. Stamped with the slot chosen
/// before, it would appear in the recording seconds before it existed,
/// in front of the very gap it follows.
pub fn after_capture(slot_pts: Hns, now: Hns, max_hold: Hns) -> AfterCapture {
    let late = now.saturating_sub(slot_pts);
    if late > MAX_BLOCKED {
        AfterCapture::Abandon
    } else if late > max_hold {
        AfterCapture::Retick
    } else {
        AfterCapture::Keep
    }
}

/// The calls one frame slot's work is made of, timed separately so that a
/// slot that took long can say which of them held it up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlotStage {
    /// Comparing the desktop layout with the recorded geometry.
    Topology,
    /// Taking the newest frame from the capture source.
    Poll,
    /// Asking the redaction state whether the slot may show the screen.
    Redaction,
    /// Colour conversion (or the black frame) on the graphics device.
    Convert,
    /// Handing the frame to the encoder and passing on its output.
    Encode,
}

impl SlotStage {
    const ALL: [SlotStage; 5] = [
        Self::Topology,
        Self::Poll,
        Self::Redaction,
        Self::Convert,
        Self::Encode,
    ];

    fn index(self) -> usize {
        match self {
            Self::Topology => 0,
            Self::Poll => 1,
            Self::Redaction => 2,
            Self::Convert => 3,
            Self::Encode => 4,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Topology => "topology",
            Self::Poll => "poll",
            Self::Redaction => "redaction",
            Self::Convert => "convert",
            Self::Encode => "encode",
        }
    }
}

/// Work on one frame slot that takes this long holds up the slots after
/// it: at 60 fps, fifteen of them. Such a slot is logged with the call
/// that took the time ([`SlotTimes::slow`]); the slots it held up are
/// declared as `video_gap` either way.
pub const SLOW_SLOT: Hns = 250 * segcap_core::model::HNS_PER_MS;

/// How long each [`SlotStage`] of one slot's work took.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SlotTimes {
    took: [Hns; 5],
}

impl SlotTimes {
    /// `stage` took `took` (more time for a stage that ran twice).
    pub fn add(&mut self, stage: SlotStage, took: Hns) {
        self.took[stage.index()] += took.max(0);
    }

    /// The stage that took longest and how long, when it took any time.
    pub fn slowest(&self) -> Option<(SlotStage, Hns)> {
        SlotStage::ALL
            .into_iter()
            .map(|s| (s, self.took[s.index()]))
            .filter(|&(_, t)| t > 0)
            .max_by_key(|&(_, t)| t)
    }

    /// For work on a slot that took `work` in all: the stage to blame,
    /// with its time, when the work took [`SLOW_SLOT`] or more. When no
    /// timed stage accounts for half of it, the time went elsewhere (the
    /// thread did not run, or between the calls) and no stage is blamed:
    /// `None` for the stage.
    pub fn slow(&self, work: Hns) -> Option<(Option<SlotStage>, Hns)> {
        if work < SLOW_SLOT {
            return None;
        }
        Some(match self.slowest() {
            Some((stage, took)) if took * 2 >= work => (Some(stage), took),
            _ => (None, work - self.took.iter().sum::<Hns>()),
        })
    }
}

/// Time since `t`, in the session clock's units (100 ns), for
/// [`SlotTimes::add`].
pub fn hns_since(t: std::time::Instant) -> Hns {
    (t.elapsed().as_nanos() / 100).min(Hns::MAX as u128) as Hns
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
    fn a_call_that_never_seems_to_return_is_a_jump() {
        let work = |took| {
            classify(
                at(7 * S, 3 * S),
                at(7 * S + took, 3 * S + took),
                Phase::Work,
                false,
            )
        };
        // Up to the bound, the bound included: a blocked call.
        assert_eq!(
            work(MAX_BLOCKED - 1),
            Interval::Blocked {
                took: MAX_BLOCKED - 1
            }
        );
        assert_eq!(work(MAX_BLOCKED), Interval::Blocked { took: MAX_BLOCKED });
        // One unit more: the process was frozen in its work phase.
        assert_eq!(
            work(MAX_BLOCKED + 1),
            Interval::Jump {
                gap: MAX_BLOCKED + 1
            }
        );
        // Frozen for six hours while the machine counted as awake.
        let hours = 6 * 3600 * S;
        assert_eq!(work(hours), Interval::Jump { gap: hours });
        // Real sleep is still sleep, however long.
        assert_eq!(
            classify(at(0, 0), at(hours, 10 * S), Phase::Work, false),
            Interval::Slept {
                asleep: hours - 10 * S
            }
        );
        // And so is a long interval the system announced as a suspend.
        assert_eq!(
            classify(at(0, 0), at(hours, hours), Phase::Work, true),
            Interval::Slept { asleep: hours }
        );
        assert_eq!(MAX_BLOCKED, 90 * S);
        const { assert!(MAX_BLOCKED > DISCONTINUITY_THRESHOLD) };
    }

    #[test]
    fn a_frame_fetched_after_a_blocked_call_is_not_stamped_before_it() {
        let hold = 2 * S;
        let pts = 100 * S;
        // The calls returned at once, or within what a frame may be held:
        // the slot stands (ordinary lateness, the pacer skips slots).
        for late in [0, FRAME, S, hold] {
            assert_eq!(
                after_capture(pts, pts + late, hold),
                AfterCapture::Keep,
                "{late}"
            );
        }
        // Longer: the frame belongs to a fresh slot.
        for late in [hold + 1, 8 * S, MAX_BLOCKED] {
            assert_eq!(
                after_capture(pts, pts + late, hold),
                AfterCapture::Retick,
                "{late}"
            );
        }
        // Past the bound nothing is encoded at all.
        for late in [MAX_BLOCKED + 1, 3600 * S] {
            assert_eq!(
                after_capture(pts, pts + late, hold),
                AfterCapture::Abandon,
                "{late}"
            );
        }
        // A clock reading before the slot (never observed) keeps the slot.
        assert_eq!(after_capture(pts, pts - S, hold), AfterCapture::Keep);
        assert_eq!(after_capture(i64::MAX, i64::MIN, hold), AfterCapture::Keep);
        assert_eq!(
            after_capture(i64::MIN, i64::MAX, hold),
            AfterCapture::Abandon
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
    fn only_sleep_the_clocks_show_is_measured_sleep() {
        use crate::stats::Counters;
        // The clocks show it: the same figure `classify` gives.
        let (before, after) = (at(0, 0), at(3 * S, S / 2));
        assert_eq!(measured_sleep(before, after), 3 * S - S / 2);
        assert_eq!(
            classify(before, after, Phase::Work, false),
            Interval::Slept {
                asleep: measured_sleep(before, after)
            }
        );
        // A stall of 30 s next to a suspend or resume notice, with the
        // machine awake all along: the session ends as a suspend, but no
        // sleep was measured, and none is reported to whoever restarts
        // the recording. That restart then counts against the budget like
        // any suspend notice with no sleep behind it.
        let (before, after) = (at(0, 0), at(30 * S, 30 * S));
        for phase in [Phase::Work, Phase::Idle { expected: FRAME }] {
            assert!(matches!(
                classify(before, after, phase, true),
                Interval::Slept { .. }
            ));
        }
        assert_eq!(measured_sleep(before, after), 0);
        let c = Counters::default();
        c.note_sleep(measured_sleep(before, after));
        assert_eq!(c.slept_as_of((30 * S, 30 * S)), 0);
        // Up to the evidence threshold the clocks may simply disagree.
        assert_eq!(measured_sleep(at(0, 0), at(6 * S, 5 * S)), 0);
        assert_eq!(measured_sleep(at(0, 0), at(6 * S + 1, 5 * S)), S + 1);
        // The awake clock never runs backwards into sleep.
        assert_eq!(measured_sleep(at(0, 10 * S), at(S / 2, 9 * S)), 0);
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

    #[test]
    fn a_slow_slot_names_the_call_that_took_the_time() {
        const MS: Hns = segcap_core::model::HNS_PER_MS;
        let mut t = SlotTimes::default();
        t.add(SlotStage::Poll, MS);
        t.add(SlotStage::Convert, 2_300 * MS);
        t.add(SlotStage::Encode, 3 * MS);
        // Ordinary work is not reported, however it is spread.
        assert_eq!(t.slow(SLOW_SLOT - 1), None);
        assert_eq!(t.slowest(), Some((SlotStage::Convert, 2_300 * MS)));
        assert_eq!(
            t.slow(2_310 * MS),
            Some((Some(SlotStage::Convert), 2_300 * MS))
        );
        // A stage that ran twice in one slot (a converter fallback)
        // counts with both runs.
        t.add(SlotStage::Encode, 2_400 * MS);
        assert_eq!(
            t.slow(4_710 * MS),
            Some((Some(SlotStage::Encode), 2_403 * MS))
        );
    }

    #[test]
    fn time_no_call_accounts_for_is_not_blamed_on_one() {
        const MS: Hns = segcap_core::model::HNS_PER_MS;
        let mut t = SlotTimes::default();
        t.add(SlotStage::Redaction, 50 * MS);
        t.add(SlotStage::Encode, 40 * MS);
        // 400 ms of work, 90 ms of it in the calls: the thread was held
        // up somewhere else.
        assert_eq!(t.slow(400 * MS), Some((None, 310 * MS)));
        assert_eq!(
            SlotTimes::default().slow(SLOW_SLOT),
            Some((None, SLOW_SLOT))
        );
        assert_eq!(SlotTimes::default().slowest(), None);
        // Negative readings (a clock read out of order) count as nothing.
        t.add(SlotStage::Topology, -5);
        assert_eq!(t.slowest(), Some((SlotStage::Redaction, 50 * MS)));
    }

    #[test]
    fn time_since_is_in_session_clock_units() {
        let t = std::time::Instant::now();
        std::thread::sleep(std::time::Duration::from_millis(5));
        let took = hns_since(t);
        assert!(took >= 5 * segcap_core::model::HNS_PER_MS, "{took}");
        assert!(took < 10 * HNS_PER_SEC, "{took}");
        assert_eq!(SlotStage::Poll.as_str(), "poll");
    }
}
