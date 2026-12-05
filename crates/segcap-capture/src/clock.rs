//! The session clock.
//!
//! Every timestamp in a session (video frames, audio packets, input events)
//! is expressed in HNS (100 ns units) since the session origin. On Windows the
//! origin is a QueryPerformanceCounter reading. The OS hands us QPC-derived
//! times in two shapes, and both are mapped onto that one origin here:
//!
//! - raw QPC ticks (our own `QueryPerformanceCounter` calls in hooks),
//! - QPC already converted to HNS by the OS: WGC `SystemRelativeTime` and
//!   WASAPI `qpcPosition` are both `qpc * 10^7 / frequency`.
//!
//! To keep the two mappings bit-identical, the origin is converted with the
//! same `ticks * 10^7 / frequency` formula the OS uses.

use segcap_core::model::{Hns, HNS_PER_SEC};

/// Convert a tick count at `freq` ticks per second to HNS without overflow
/// (QPC values reach 2^50+ on long-running machines; `ticks * 10^7` would
/// overflow i64).
pub fn ticks_to_hns(ticks: i64, freq: i64) -> Hns {
    debug_assert!(freq > 0);
    ((ticks as i128 * HNS_PER_SEC as i128) / freq as i128) as i64
}

/// Session-relative clock. Cheap to copy; share it across threads by value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionClock {
    origin_ticks: i64,
    freq: i64,
    /// `ticks_to_hns(origin_ticks, freq)`, cached.
    origin_hns: Hns,
}

impl SessionClock {
    /// Build a clock from an explicit origin; used by tests and by `start`.
    pub fn from_origin(origin_ticks: i64, freq: i64) -> Self {
        assert!(freq > 0, "clock frequency must be positive");
        Self {
            origin_ticks,
            freq,
            origin_hns: ticks_to_hns(origin_ticks, freq),
        }
    }

    /// Start a new session clock at the current instant.
    pub fn start() -> Self {
        let (ticks, freq) = raw_now();
        Self::from_origin(ticks, freq)
    }

    /// HNS elapsed since the origin.
    pub fn now(&self) -> Hns {
        self.ticks_to_session(raw_now().0)
    }

    /// Map an absolute raw tick reading (QPC on Windows) onto the session.
    pub fn ticks_to_session(&self, ticks: i64) -> Hns {
        ticks_to_hns(ticks, self.freq) - self.origin_hns
    }

    /// Map an OS-provided QPC time already expressed in HNS (WGC
    /// `SystemRelativeTime`, WASAPI `qpcPosition`) onto the session.
    pub fn qpc_hns_to_session(&self, qpc_hns: i64) -> Hns {
        qpc_hns - self.origin_hns
    }

    pub fn origin_ticks(&self) -> i64 {
        self.origin_ticks
    }

    pub fn frequency(&self) -> i64 {
        self.freq
    }
}

/// Current raw tick reading and its frequency.
#[cfg(windows)]
pub fn raw_now() -> (i64, i64) {
    use std::sync::OnceLock;
    use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
    static FREQ: OnceLock<i64> = OnceLock::new();
    let freq = *FREQ.get_or_init(|| {
        let mut f = 0i64;
        // SAFETY: valid out pointer; QPF cannot fail on Windows XP and later.
        let _ = unsafe { QueryPerformanceFrequency(&mut f) };
        f.max(1)
    });
    let mut t = 0i64;
    // SAFETY: valid out pointer; QPC cannot fail on Windows XP and later.
    let _ = unsafe { QueryPerformanceCounter(&mut t) };
    (t, freq)
}

/// Current raw tick reading and its frequency (nanoseconds since the first
/// call; only used by tests and tools on non-Windows hosts).
#[cfg(not(windows))]
pub fn raw_now() -> (i64, i64) {
    use std::sync::OnceLock;
    use std::time::Instant;
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    let epoch = *EPOCH.get_or_init(Instant::now);
    // Offset so tick values are large like real QPC readings.
    (
        epoch.elapsed().as_nanos() as i64 + 1_000_000_000,
        1_000_000_000,
    )
}

/// Time the machine has been awake, in HNS from an arbitrary origin: like
/// the session clock, except that it stands still while the system sleeps
/// or hibernates (`QueryUnbiasedInterruptTime`). Comparing the two over an
/// interval tells a suspend from a slow call; see [`crate::stall`].
#[cfg(windows)]
pub fn awake_now() -> Hns {
    use windows::Win32::System::WindowsProgramming::QueryUnbiasedInterruptTime;
    let mut t = 0u64;
    // SAFETY: valid out pointer. The value is in 100 ns units already.
    if unsafe { QueryUnbiasedInterruptTime(&mut t) }.as_bool() {
        t as Hns
    } else {
        // No witness for sleep: fall back to the wall clock, which makes
        // the difference zero ("never slept").
        let (ticks, freq) = raw_now();
        ticks_to_hns(ticks, freq)
    }
}

/// See the Windows version. Other hosts (tests and tools only) have no
/// separate awake clock; the wall clock stands in, so nothing ever looks
/// like sleep.
#[cfg(not(windows))]
pub fn awake_now() -> Hns {
    let (ticks, freq) = raw_now();
    ticks_to_hns(ticks, freq)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ticks_conversion_is_exact_and_overflow_safe() {
        assert_eq!(ticks_to_hns(10_000_000, 10_000_000), HNS_PER_SEC);
        assert_eq!(ticks_to_hns(3, 3), HNS_PER_SEC);
        // 2^55 ticks at 10 MHz: would overflow if multiplied in i64.
        let big = 1i64 << 55;
        assert_eq!(ticks_to_hns(big, 10_000_000), big);
        // 24 MHz QPC (common on newer systems).
        assert_eq!(
            ticks_to_hns(24_000_000 * 3600, 24_000_000),
            3600 * HNS_PER_SEC
        );
    }

    #[test]
    fn both_mappings_share_one_origin() {
        let freq = 24_000_000;
        let origin = 987_654_321_000;
        let clock = SessionClock::from_origin(origin, freq);
        let later_ticks = origin + freq / 2; // 0.5 s later
        let via_ticks = clock.ticks_to_session(later_ticks);
        // What WASAPI/WGC would report for the same instant.
        let os_hns = ticks_to_hns(later_ticks, freq);
        let via_os = clock.qpc_hns_to_session(os_hns);
        assert_eq!(via_ticks, HNS_PER_SEC / 2);
        assert_eq!(via_ticks, via_os);
        assert_eq!(clock.ticks_to_session(origin), 0);
    }

    #[test]
    fn now_is_monotonic_and_near_zero() {
        let c = SessionClock::start();
        let a = c.now();
        let b = c.now();
        assert!(a >= 0 && b >= a && b < HNS_PER_SEC);
    }
}
