//! Why a recording ended, and the small rate limiters that decide when a
//! recoverable condition stops being recoverable.
//!
//! Every fatal path in the pipeline is classified into a [`StopReason`]. A
//! supervisor uses [`StopReason::restartable`] to tell an interruption it
//! should answer by starting a new session (the machine slept, the monitor
//! was unplugged, the GPU driver was replaced) from an error that a restart
//! would only repeat (the disk is full or hung, no encoder works).

use segcap_core::model::{Hns, HNS_PER_SEC};
use serde::Serialize;
use std::collections::VecDeque;
use std::fmt;
use std::time::Duration;

/// A step of the session clock larger than this, between two readings a
/// capture loop takes, is looked at: [`crate::stall::classify`] decides
/// whether the machine slept (the session ends, restartable), the process
/// was frozen (likewise), or one of our own calls was slow (the loop carries
/// on and declares the gap). Smaller steps are ordinary overload.
pub const DISCONTINUITY_THRESHOLD: Hns = 5 * HNS_PER_SEC;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    /// `RecorderHandle::stop` was called while the pipeline was healthy.
    Requested,
    /// Windows ended the user's session (sign-out, restart, shutdown), or
    /// an installer asked the app to close through the Restart Manager,
    /// and the caller stopped the recording for that
    /// (`RecorderHandle::stop_because`). A stop like `Requested`, by the
    /// system instead of the user.
    SessionEnd,
    /// The caller stopped the recording to install an update of itself
    /// (`RecorderHandle::stop_because`). A stop like `Requested`.
    AppUpdate,
    /// The system is suspending (or resumed from a suspend we did not see
    /// coming). Start a new session after resume.
    Suspend,
    /// The video loop slept more than [`DISCONTINUITY_THRESHOLD`] longer
    /// than it asked to while the machine was awake (process frozen,
    /// debugger, VM pause). Time spent inside our own calls never counts.
    ClockJump,
    /// The recorded monitor went away (unplugged, disabled, session
    /// disconnected). A new session must pick a monitor again.
    DisplayLost,
    /// The graphics device was lost more often than the recovery budget
    /// allows, or could not be rebuilt.
    DeviceLost,
    /// The encoder changed its parameter sets (SPS/PPS) mid-session, which a
    /// session's segments cannot express. A new session starts clean.
    EncoderChanged,
    /// The disk writer accepted nothing for too long.
    SegmenterStall,
    /// Writing a segment or the journal failed.
    WriteError,
    /// Anything else.
    Error,
}

impl StopReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Requested => "requested",
            Self::SessionEnd => "session_end",
            Self::AppUpdate => "app_update",
            Self::Suspend => "suspend",
            Self::ClockJump => "clock_jump",
            Self::DisplayLost => "display_lost",
            Self::DeviceLost => "device_lost",
            Self::EncoderChanged => "encoder_changed",
            Self::SegmenterStall => "segmenter_stall",
            Self::WriteError => "write_error",
            Self::Error => "error",
        }
    }

    /// True for interruptions after which starting a new session is the
    /// right response. False for a requested stop and for errors a restart
    /// would repeat.
    pub fn restartable(self) -> bool {
        matches!(
            self,
            Self::Suspend
                | Self::ClockJump
                | Self::DisplayLost
                | Self::DeviceLost
                | Self::EncoderChanged
        )
    }

    /// True for a stop the caller asked for while the pipeline was
    /// healthy: by the user (`Requested`) or on their behalf
    /// (`SessionEnd`, `AppUpdate`).
    pub fn is_asked_for(self) -> bool {
        matches!(self, Self::Requested | Self::SessionEnd | Self::AppUpdate)
    }

    /// True unless the stop was asked for (see [`StopReason::is_asked_for`]).
    pub fn is_abnormal(self) -> bool {
        !self.is_asked_for()
    }
}

impl fmt::Display for StopReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// An error that carries its classification. Created with [`stop_err`] and
/// recovered anywhere up the `anyhow` chain with [`reason_of`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StopError {
    pub reason: StopReason,
    pub message: String,
}

impl fmt::Display for StopError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for StopError {}

pub fn stop_err(reason: StopReason, message: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(StopError {
        reason,
        message: message.into(),
    })
}

/// The classification of `e`: the outermost [`StopError`] in its chain, or
/// [`StopReason::Error`] when nothing classified it.
pub fn reason_of(e: &anyhow::Error) -> StopReason {
    e.chain()
        .find_map(|c| c.downcast_ref::<StopError>().map(|s| s.reason))
        .unwrap_or(StopReason::Error)
}

/// `reason_of`, with unclassified errors mapped to `default`.
pub fn reason_or(e: &anyhow::Error, default: StopReason) -> StopReason {
    e.chain()
        .find_map(|c| c.downcast_ref::<StopError>().map(|s| s.reason))
        .unwrap_or(default)
}

/// A budget expressed as a rate: at most `max` uses in any `window`. Unlike
/// a lifetime count, a long session that loses its device once a day never
/// runs out, while a device that is lost over and over still does.
#[derive(Debug, Clone)]
pub struct RecoveryBudget {
    max: usize,
    window: Duration,
    used: VecDeque<Duration>,
}

impl RecoveryBudget {
    pub fn new(max: usize, window: Duration) -> Self {
        Self {
            max,
            window,
            used: VecDeque::new(),
        }
    }

    /// Device recoveries: three per ten minutes.
    pub fn device_recovery() -> Self {
        Self::new(3, Duration::from_secs(600))
    }

    /// Take one use at monotonic time `now` (time since any fixed origin).
    /// Returns false, taking nothing, when the budget is exhausted.
    pub fn try_take(&mut self, now: Duration) -> bool {
        while self
            .used
            .front()
            .is_some_and(|&t| now.saturating_sub(t) >= self.window)
        {
            self.used.pop_front();
        }
        if self.used.len() >= self.max {
            return false;
        }
        self.used.push_back(now);
        true
    }

    pub fn used(&self) -> usize {
        self.used.len()
    }
}

/// How long a rebuild after device loss keeps looking for the recorded
/// monitor (and for a device that can be created) before giving up. A mode
/// change, a driver restart or a dock being plugged in makes the monitor
/// disappear from the enumeration for a moment.
pub const REBUILD_RETRY_FOR: Duration = Duration::from_secs(3);
/// Pause between two rebuild attempts.
pub const REBUILD_RETRY_EVERY: Duration = Duration::from_millis(250);

/// Whether a failed rebuild attempt should be repeated. `reason` classifies
/// the failure, `elapsed` is the time since the first attempt. A missing
/// monitor and an unclassified failure (the device is not back yet) are
/// worth waiting for; anything else has already been decided.
pub fn retry_rebuild(reason: StopReason, elapsed: Duration) -> bool {
    matches!(reason, StopReason::DisplayLost | StopReason::Error) && elapsed < REBUILD_RETRY_FOR
}

/// Lets a repeating condition log its first occurrence and then at most
/// once per `interval`, counting what was suppressed in between.
#[derive(Debug, Clone)]
pub struct LogThrottle {
    interval: Duration,
    last: Option<Duration>,
    suppressed: u64,
}

impl LogThrottle {
    pub fn new(interval: Duration) -> Self {
        Self {
            interval,
            last: None,
            suppressed: 0,
        }
    }

    /// `Some(n)` when the caller should log now; `n` occurrences were
    /// suppressed since the previous log line.
    pub fn check(&mut self, now: Duration) -> Option<u64> {
        match self.last {
            Some(last) if now.saturating_sub(last) < self.interval => {
                self.suppressed += 1;
                None
            }
            _ => {
                self.last = Some(now);
                Some(std::mem::take(&mut self.suppressed))
            }
        }
    }

    /// Forget the history so the next occurrence logs immediately.
    pub fn reset(&mut self) {
        self.last = None;
        self.suppressed = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context;

    #[test]
    fn restartable_reasons() {
        use StopReason::*;
        for r in [Suspend, ClockJump, DisplayLost, DeviceLost, EncoderChanged] {
            assert!(r.restartable(), "{r}");
            assert!(r.is_abnormal());
        }
        for r in [SegmenterStall, WriteError, Error] {
            assert!(!r.restartable(), "{r}");
            assert!(r.is_abnormal());
        }
        assert!(!Requested.restartable());
        assert!(!Requested.is_abnormal());
        // Asked for on the user's behalf: not an interruption the
        // recorder's caller answers itself, and not an error.
        for (r, s) in [(SessionEnd, "session_end"), (AppUpdate, "app_update")] {
            assert!(
                r.is_asked_for() && !r.is_abnormal() && !r.restartable(),
                "{r}"
            );
            assert_eq!(r.as_str(), s);
            assert_eq!(serde_json::to_value(r).unwrap(), s);
        }
        assert_eq!(serde_json::to_value(ClockJump).unwrap(), "clock_jump");
        assert_eq!(Requested.to_string(), "requested");
    }

    #[test]
    fn classification_survives_context() {
        let e = stop_err(StopReason::DisplayLost, "monitor gone");
        assert_eq!(reason_of(&e), StopReason::DisplayLost);
        let wrapped = Err::<(), _>(e).context("capturing").unwrap_err();
        assert_eq!(reason_of(&wrapped), StopReason::DisplayLost);
        assert!(format!("{wrapped:#}").contains("monitor gone"));
        let plain = anyhow::anyhow!("boom");
        assert_eq!(reason_of(&plain), StopReason::Error);
        assert_eq!(
            reason_or(&plain, StopReason::WriteError),
            StopReason::WriteError
        );
    }

    #[test]
    fn budget_is_a_rate_not_a_lifetime_count() {
        let m = |min: u64| Duration::from_secs(min * 60);
        let mut b = RecoveryBudget::device_recovery();
        // Three in quick succession are allowed, the fourth is not.
        assert!(b.try_take(m(0)));
        assert!(b.try_take(m(1)));
        assert!(b.try_take(m(2)));
        assert!(!b.try_take(m(3)));
        assert!(!b.try_take(m(9)));
        // A refused attempt takes nothing; ten minutes after the first use
        // one slot is free again.
        assert!(b.try_take(m(10)));
        assert!(!b.try_take(m(10)));
        // One loss per hour for a week never exhausts it.
        let mut b = RecoveryBudget::device_recovery();
        for h in 0..(24 * 7) {
            assert!(b.try_take(m(60 * h)), "hour {h}");
            assert!(b.used() <= 1);
        }
    }

    #[test]
    fn rebuild_waits_a_few_seconds_for_the_monitor() {
        let ms = Duration::from_millis;
        // Tried again for three seconds, not once after 500 ms.
        for t in [0, 500, 1500, 2999] {
            assert!(retry_rebuild(StopReason::DisplayLost, ms(t)), "{t}");
            assert!(retry_rebuild(StopReason::Error, ms(t)), "{t}");
        }
        assert!(!retry_rebuild(StopReason::DisplayLost, REBUILD_RETRY_FOR));
        assert!(!retry_rebuild(StopReason::Error, ms(10_000)));
        // Decided failures are not repeated.
        for r in [
            StopReason::EncoderChanged,
            StopReason::Suspend,
            StopReason::WriteError,
            StopReason::SegmenterStall,
        ] {
            assert!(!retry_rebuild(r, ms(0)), "{r}");
        }
        let attempts = REBUILD_RETRY_FOR.as_millis() / REBUILD_RETRY_EVERY.as_millis();
        assert!((8..=20).contains(&attempts));
    }

    #[test]
    fn throttle_logs_first_then_once_per_interval() {
        let s = Duration::from_secs;
        let mut t = LogThrottle::new(s(60));
        assert_eq!(t.check(s(0)), Some(0));
        assert_eq!(t.check(s(1)), None);
        assert_eq!(t.check(s(59)), None);
        assert_eq!(t.check(s(60)), Some(2));
        assert_eq!(t.check(s(61)), None);
        t.reset();
        assert_eq!(t.check(s(62)), Some(0));
    }
}
