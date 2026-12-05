//! Whether and when to start a new session after a recording was
//! interrupted by something a new session recovers from: the machine
//! slept, the recorded display went away, the graphics device was reset,
//! the encoder changed, the process was frozen.
//!
//! Everything here is plain arithmetic on two clocks the engine supplies,
//! so it is tested without a recorder:
//!
//! - `wall`: monotonic time that keeps counting while the machine sleeps;
//! - `awake`: monotonic time that stands still while it sleeps.
//!
//! Their difference over an interval is the time spent asleep. That is how
//! "after resume" is recognised for a suspend: the session ends when the
//! system announces the suspend, a moment before the machine actually
//! sleeps, and a session started in that moment would only be interrupted
//! again.

use segcap_capture::StopReason;
use segcap_core::model::SessionId;
use std::collections::VecDeque;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// The numbers behind automatic restarts.
#[derive(Debug, Clone)]
pub struct RestartPolicy {
    /// At most this many automatic restarts...
    pub max_restarts: usize,
    /// ...in any window of this length, counted in awake time: time the
    /// machine spends asleep does not clear the count. Beyond that
    /// something is wrong that restarting does not fix, and the user is
    /// told.
    ///
    /// A suspend after which the machine really slept is not counted:
    /// closing the lid six times in ten minutes is use, not a fault. A
    /// suspend notice with no sleep behind it is counted like any other
    /// interruption.
    pub window: Duration,
    /// Wait before the first attempt, for interruptions other than a
    /// suspend: lets the display stack settle. Counted from the moment
    /// the interruption was noticed, before the recording is sealed, so
    /// the time the seal takes is part of it.
    pub first_delay: Duration,
    /// After a suspend: how long the machine must have been back before
    /// the new session starts (devices reappear over the first seconds).
    pub resume_settle: Duration,
    /// After a suspend notice with no sleep observed (the suspend was
    /// cancelled): start anyway once the machine has been awake this long.
    pub suspend_fallback: Duration,
    /// Delay after a failed attempt; doubles with each further failure...
    pub retry_delay: Duration,
    /// ...up to this.
    pub max_retry_delay: Duration,
    /// Stop trying once attempts have been failing for this much awake
    /// time (a display that never comes back).
    pub give_up_after: Duration,
}

impl Default for RestartPolicy {
    fn default() -> Self {
        Self {
            max_restarts: 5,
            window: Duration::from_secs(600),
            first_delay: Duration::from_secs(2),
            resume_settle: Duration::from_secs(3),
            suspend_fallback: Duration::from_secs(20),
            retry_delay: Duration::from_secs(2),
            max_retry_delay: Duration::from_secs(30),
            give_up_after: Duration::from_secs(600),
        }
    }
}

/// One reading of both clocks, each from its own arbitrary origin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Clocks {
    pub wall: Duration,
    pub awake: Duration,
}

/// Both clocks as the machine has them. The wall clock is the process's
/// monotonic clock (the performance counter on Windows, which counts
/// through sleep); the awake clock is the capture crate's. Where the two
/// are the same clock (hosts other than Windows) nothing ever looks like
/// sleep, and a suspend restart goes by `suspend_fallback`.
pub fn system_clocks() -> Clocks {
    static ORIGIN: OnceLock<Instant> = OnceLock::new();
    let wall = ORIGIN.get_or_init(Instant::now).elapsed();
    let awake_hns = segcap_capture::clock::awake_now().max(0) as u64;
    Clocks {
        wall,
        awake: Duration::from_nanos(awake_hns.saturating_mul(100)),
    }
}

/// More wall time than awake time by this much means the machine slept.
const SLEEP_EVIDENCE: Duration = Duration::from_secs(1);

/// Automatic restarts as a rate: at most `max_restarts` in any `window`.
/// The engine feeds it the awake clock, so a night asleep does not hand
/// back restarts that failures used up just before.
#[derive(Debug, Default)]
pub struct RestartBudget {
    taken: VecDeque<Duration>,
}

impl RestartBudget {
    /// Take one restart at time `now` (the engine passes awake time).
    /// False, taking nothing, when the budget is used up.
    pub fn try_take(&mut self, now: Duration, policy: &RestartPolicy) -> bool {
        while self
            .taken
            .front()
            .is_some_and(|&t| now.saturating_sub(t) >= policy.window)
        {
            self.taken.pop_front();
        }
        if self.taken.len() >= policy.max_restarts {
            return false;
        }
        self.taken.push_back(now);
        true
    }

    /// Restarts taken in the current window (as of the last `try_take`).
    pub fn used(&self) -> usize {
        self.taken.len()
    }
}

/// A restart that is waiting for its moment.
#[derive(Debug, Clone)]
pub struct PendingRestart {
    pub reason: StopReason,
    /// The session that was interrupted; the new one names it.
    pub previous: SessionId,
    /// When the interruption was noticed.
    since: Clocks,
    /// Sleep that was already over when the interruption was noticed: the
    /// recorder saw it, these clocks never will. See [`Self::slept_before`].
    slept_before: Duration,
    /// Wall time before which no attempt is made.
    not_before: Duration,
    /// Sleep seen since the interruption, and the wall time it last grew.
    asleep: Duration,
    asleep_changed: Duration,
    /// Awake time of the first failed attempt.
    failing_since: Option<Duration>,
    failures: u32,
    /// The restart budget was charged for this restart, or need not be.
    charged: bool,
    /// An attempt is running right now.
    pub in_flight: bool,
}

impl PendingRestart {
    /// `charged`: the restart budget was already charged for this
    /// restart. A suspend is created uncharged; see [`Self::owes_budget`].
    pub fn new(
        reason: StopReason,
        previous: SessionId,
        now: Clocks,
        p: &RestartPolicy,
        charged: bool,
    ) -> Self {
        let first_delay = match reason {
            // Decided from the clocks in `ready`, not by a fixed delay.
            StopReason::Suspend => Duration::ZERO,
            _ => p.first_delay,
        };
        Self {
            reason,
            previous,
            since: now,
            slept_before: Duration::ZERO,
            not_before: now.wall + first_delay,
            asleep: Duration::ZERO,
            asleep_changed: now.wall,
            failing_since: None,
            failures: 0,
            charged,
            in_flight: false,
        }
    }

    /// The recorder reports that the machine slept for `slept` around the
    /// end of the recording, before `now` was read in [`Self::new`].
    ///
    /// An interruption is often only noticed after the sleep: the capture
    /// loop finds the step on its clocks once the machine is back, or the
    /// suspend was announced and the machine was asleep before anyone got
    /// to seal the recording. From `now` on the clocks then show no sleep
    /// at all, and without this the restart would look like a suspend
    /// that never happened: it would wait out `suspend_fallback` and be
    /// charged to the budget.
    pub fn slept_before(mut self, slept: Duration) -> Self {
        self.slept_before = slept;
        self
    }

    /// The machine slept, before the interruption was noticed or since.
    fn slept(&self) -> bool {
        self.slept_before >= SLEEP_EVIDENCE || self.asleep >= SLEEP_EVIDENCE
    }

    /// Whether the budget must be charged before the first attempt: the
    /// restart was not charged when it was created (a suspend) and the
    /// machine was not seen asleep, by the recorder before the
    /// interruption was noticed or on the clocks since, so this is not
    /// the expected sleep and resume. Ask after `ready` returned true.
    pub fn owes_budget(&self) -> bool {
        !self.charged && !self.slept()
    }

    /// The budget question is settled for this restart.
    pub fn charged(&mut self) {
        self.charged = true;
    }

    /// Whether to attempt a start now. Call on every tick: it also follows
    /// the clocks to notice the machine sleeping and coming back.
    pub fn ready(&mut self, now: Clocks, p: &RestartPolicy) -> bool {
        let wall = now.wall.saturating_sub(self.since.wall);
        let awake = now.awake.saturating_sub(self.since.awake);
        let asleep = wall.saturating_sub(awake);
        if asleep > self.asleep + SLEEP_EVIDENCE / 2 {
            // The machine slept (again) since the last look.
            self.asleep = asleep;
            self.asleep_changed = now.wall;
        }
        if self.in_flight || now.wall < self.not_before {
            return false;
        }
        if self.reason != StopReason::Suspend || self.failures > 0 {
            return true;
        }
        // A sleep that was over before the interruption was noticed
        // settles from the moment it was noticed.
        let resumed =
            self.slept() && now.wall.saturating_sub(self.asleep_changed) >= p.resume_settle;
        // No sleep seen at all: the suspend did not happen, or the clocks
        // cannot show it. Do not wait for ever.
        let never_slept = !self.slept() && awake >= p.suspend_fallback;
        resumed || never_slept
    }

    /// An attempt failed at `now`. True: try again later (the delay is
    /// already applied). False: give up.
    pub fn attempt_failed(&mut self, now: Clocks, p: &RestartPolicy) -> bool {
        self.in_flight = false;
        let first = *self.failing_since.get_or_insert(now.awake);
        if now.awake.saturating_sub(first) >= p.give_up_after {
            return false;
        }
        let factor = 1u32 << self.failures.min(16);
        let delay = p
            .retry_delay
            .checked_mul(factor)
            .map_or(p.max_retry_delay, |d| d.min(p.max_retry_delay));
        self.failures = self.failures.saturating_add(1);
        self.not_before = now.wall + delay;
        true
    }

    pub fn failures(&self) -> u32 {
        self.failures
    }
}

/// The transient state shown while a restart is pending.
pub fn resuming_label(reason: StopReason) -> &'static str {
    match reason {
        StopReason::Suspend => "Resuming after sleep",
        StopReason::DisplayLost => "Waiting for the display to come back",
        StopReason::DeviceLost => "Restarting after a graphics device reset",
        StopReason::EncoderChanged => "Restarting after the video encoder changed",
        StopReason::ClockJump => "Restarting after the recorder was held up",
        _ => "Restarting the recording",
    }
}

/// What interrupted the recording, as part of a sentence.
pub fn cause(reason: StopReason) -> &'static str {
    match reason {
        StopReason::Suspend => "the computer went to sleep",
        StopReason::DisplayLost => "the recorded display was disconnected",
        StopReason::DeviceLost => "the graphics device was reset",
        StopReason::EncoderChanged => "the video encoder changed",
        StopReason::ClockJump => "the recorder was held up",
        _ => "the recording was interrupted",
    }
}

/// Said once in the new session's status after a restart worked.
pub fn resumed_notice(reason: StopReason) -> String {
    format!(
        "Recording continued in a new session after {}.",
        cause(reason)
    )
}

/// The message when the budget is used up.
pub fn budget_message(reason: StopReason, p: &RestartPolicy) -> String {
    format!(
        "Recording stopped: it was interrupted more than {} times in {} minutes (last: {}), so it was not restarted again. Everything recorded was kept. Press Record to start again.",
        p.max_restarts,
        p.window.as_secs() / 60,
        cause(reason)
    )
}

/// The message when attempts kept failing until the time limit.
pub fn gave_up_message(reason: StopReason, last_error: &str) -> String {
    format!(
        "Recording could not resume after {}: {last_error}. Everything recorded before was kept. Press Record to try again.",
        cause(reason)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: Duration = Duration::from_secs(1);

    fn at(wall: u64, awake: u64) -> Clocks {
        Clocks {
            wall: S * wall as u32,
            awake: S * awake as u32,
        }
    }

    fn policy() -> RestartPolicy {
        RestartPolicy::default()
    }

    #[test]
    fn five_restarts_in_ten_minutes_then_no_more() {
        let p = policy();
        let mut b = RestartBudget::default();
        for minute in 0..5 {
            assert!(b.try_take(S * 60 * minute, &p), "{minute}");
        }
        assert!(!b.try_take(S * 60 * 5, &p));
        assert!(!b.try_take(S * 599, &p));
        // Ten minutes after the first one, one is free again.
        assert!(b.try_take(S * 600, &p));
        assert!(!b.try_take(S * 601, &p));
        // One interruption an hour never runs out.
        let mut b = RestartBudget::default();
        for hour in 0..200 {
            assert!(b.try_take(S * 3600 * hour, &p));
            assert_eq!(b.used(), 1);
        }
    }

    #[test]
    fn a_suspend_waits_for_the_machine_to_come_back() {
        let p = policy();
        let id = SessionId::new();
        // The suspend is announced at wall 100 s, awake 50 s.
        let mut r = PendingRestart::new(StopReason::Suspend, id, at(100, 50), &p, false);
        // The machine is still on its way to sleep: nothing starts.
        assert!(!r.ready(at(100, 50), &p));
        assert!(!r.ready(at(102, 52), &p));
        // It slept for an hour. First look after resume: not yet, devices
        // are still coming back.
        assert!(!r.ready(at(3702, 52), &p));
        assert!(!r.ready(at(3704, 54), &p));
        // Settled for three seconds: now.
        assert!(r.ready(at(3705, 55), &p));
        // While an attempt runs, no second one is started.
        r.in_flight = true;
        assert!(!r.ready(at(3706, 56), &p));
    }

    #[test]
    fn only_a_suspend_that_never_slept_owes_the_budget() {
        let p = policy();
        // Slept for an hour: expected, free.
        let mut r = PendingRestart::new(StopReason::Suspend, SessionId::new(), at(0, 0), &p, false);
        assert!(!r.ready(at(3600, 1), &p));
        assert!(r.ready(at(3603, 4), &p));
        assert!(!r.owes_budget());
        // Announced, never happened: counted when the fallback fires.
        let mut r = PendingRestart::new(StopReason::Suspend, SessionId::new(), at(0, 0), &p, false);
        assert!(r.ready(at(20, 20), &p));
        assert!(r.owes_budget());
        r.charged();
        assert!(!r.owes_budget());
        // Anything else was charged when it was interrupted.
        let mut r =
            PendingRestart::new(StopReason::DeviceLost, SessionId::new(), at(0, 0), &p, true);
        assert!(r.ready(at(2, 2), &p));
        assert!(!r.owes_budget());
    }

    #[test]
    fn a_sleep_noticed_only_after_resume_is_still_a_sleep() {
        let p = policy();
        // The capture loop found the sleep on its clocks after the machine
        // was back; the restart is created then, at wall 4000 s. From
        // here on the clocks run together.
        let mut r = PendingRestart::new(
            StopReason::Suspend,
            SessionId::new(),
            at(4000, 400),
            &p,
            false,
        )
        .slept_before(S * 3600);
        // Devices are still coming back.
        assert!(!r.ready(at(4000, 400), &p));
        assert!(!r.ready(at(4002, 402), &p));
        // Settled for three seconds, not the twenty of a suspend that
        // never happened.
        assert!(r.ready(at(4003, 403), &p));
        // And it is the expected kind: free.
        assert!(!r.owes_budget());

        // Less than a second is not evidence of sleep.
        let mut r = PendingRestart::new(StopReason::Suspend, SessionId::new(), at(0, 0), &p, false)
            .slept_before(Duration::from_millis(900));
        assert!(!r.ready(at(3, 3), &p));
        assert!(r.ready(at(20, 20), &p));
        assert!(r.owes_budget());

        // Asleep again right after it was noticed: the settling time
        // starts over when the machine is back.
        let mut r = PendingRestart::new(StopReason::Suspend, SessionId::new(), at(0, 0), &p, false)
            .slept_before(S * 60);
        assert!(!r.ready(at(1, 1), &p));
        assert!(!r.ready(at(601, 2), &p));
        assert!(!r.ready(at(603, 4), &p));
        assert!(r.ready(at(604, 5), &p));
        assert!(!r.owes_budget());
    }

    #[test]
    fn a_second_sleep_restarts_the_settling_time() {
        let p = policy();
        let mut r = PendingRestart::new(StopReason::Suspend, SessionId::new(), at(0, 0), &p, false);
        assert!(!r.ready(at(600, 1), &p));
        // Asleep again one second after waking, for another ten minutes.
        assert!(!r.ready(at(1200, 2), &p));
        assert!(!r.ready(at(1202, 4), &p));
        assert!(r.ready(at(1203, 5), &p));
    }

    #[test]
    fn a_suspend_that_never_happened_does_not_wait_for_ever() {
        let p = policy();
        let mut r =
            PendingRestart::new(StopReason::Suspend, SessionId::new(), at(10, 10), &p, false);
        assert!(!r.ready(at(11, 11), &p));
        assert!(!r.ready(at(29, 29), &p));
        // Awake for twenty seconds with no sleep at all.
        assert!(r.ready(at(30, 30), &p));
    }

    #[test]
    fn other_interruptions_wait_a_moment_then_try() {
        let p = policy();
        for reason in [
            StopReason::DisplayLost,
            StopReason::DeviceLost,
            StopReason::EncoderChanged,
            StopReason::ClockJump,
        ] {
            let mut r = PendingRestart::new(reason, SessionId::new(), at(100, 100), &p, true);
            assert!(!r.ready(at(100, 100), &p), "{reason}");
            assert!(!r.ready(at(101, 101), &p), "{reason}");
            assert!(r.ready(at(102, 102), &p), "{reason}");
        }
    }

    #[test]
    fn failed_attempts_back_off_and_end_after_the_time_limit() {
        let p = policy();
        let mut r = PendingRestart::new(
            StopReason::DisplayLost,
            SessionId::new(),
            at(0, 0),
            &p,
            true,
        );
        assert!(r.ready(at(2, 2), &p));
        // The display is not back: 2, 4, 8, 16, 30, 30 seconds between tries.
        let mut now = 2;
        for wait in [2, 4, 8, 16, 30, 30] {
            r.in_flight = true;
            assert!(r.attempt_failed(at(now, now), &p));
            assert!(!r.in_flight);
            assert!(!r.ready(at(now + wait - 1, now + wait - 1), &p), "{wait}");
            assert!(r.ready(at(now + wait, now + wait), &p), "{wait}");
            now += wait;
        }
        assert_eq!(r.failures(), 6);
        // Ten minutes of failing, counted in awake time: a night asleep in
        // between does not use it up.
        assert!(r.attempt_failed(at(now + 36_000, now + 300), &p));
        assert!(!r.attempt_failed(at(now + 36_600, now + 600), &p));
    }

    #[test]
    fn a_suspend_restart_that_failed_once_retries_on_the_backoff_alone() {
        let p = policy();
        let mut r = PendingRestart::new(StopReason::Suspend, SessionId::new(), at(0, 0), &p, false);
        assert!(!r.ready(at(100, 1), &p));
        assert!(r.ready(at(103, 4), &p));
        assert!(r.attempt_failed(at(103, 4), &p));
        assert!(!r.ready(at(104, 5), &p));
        assert!(r.ready(at(105, 6), &p));
    }

    #[test]
    fn every_restartable_reason_has_its_own_words() {
        use StopReason::*;
        let reasons = [Suspend, DisplayLost, DeviceLost, EncoderChanged, ClockJump];
        let mut labels: Vec<&str> = reasons.iter().map(|r| resuming_label(*r)).collect();
        labels.sort_unstable();
        labels.dedup();
        assert_eq!(labels.len(), reasons.len());
        assert_eq!(resuming_label(Suspend), "Resuming after sleep");
        for r in reasons {
            assert!(r.restartable());
            assert!(resumed_notice(r).starts_with("Recording continued in a new session after "));
        }
        let m = budget_message(DisplayLost, &policy());
        assert!(m.contains("more than 5 times in 10 minutes"), "{m}");
        assert!(m.contains("the recorded display was disconnected"), "{m}");
        let m = gave_up_message(DisplayLost, "no monitor is attached");
        assert!(m.contains("no monitor is attached"), "{m}");
    }
}
