//! Upload bandwidth limiting and rate measurement.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Token bucket shared by all concurrent uploads. Callers ask for `n`
/// bytes before sending them and are delayed so the long-run rate stays at
/// or below the limit. Burst is one second's worth. A limit of 0 means
/// unlimited. The limit can be changed while uploads run
/// ([`Throttle::set_rate`]); the next chunk goes by the new one.
pub struct Throttle {
    /// Bytes per second; 0 is unlimited.
    rate: AtomicU64,
    state: Mutex<(f64, Instant)>,
}

impl Throttle {
    pub fn new(bytes_per_sec: u64) -> Self {
        Self {
            rate: AtomicU64::new(bytes_per_sec),
            state: Mutex::new((bytes_per_sec as f64, Instant::now())),
        }
    }

    /// The limit in bytes per second; 0 is unlimited.
    pub fn rate(&self) -> u64 {
        self.rate.load(Ordering::Relaxed)
    }

    /// Changes the limit. What was sent under the old limit is not
    /// counted against the new one: the bucket starts full, so a lower
    /// limit takes hold within a second and a higher one at once.
    pub fn set_rate(&self, bytes_per_sec: u64) {
        if self.rate.swap(bytes_per_sec, Ordering::Relaxed) != bytes_per_sec {
            *self.state.lock().unwrap_or_else(|e| e.into_inner()) =
                (bytes_per_sec as f64, Instant::now());
        }
    }

    /// How long to wait before `n` bytes may be sent, reserving them.
    fn reserve(&self, n: u64, now: Instant) -> Duration {
        let rate = self.rate() as f64;
        if rate == 0.0 {
            return Duration::ZERO;
        }
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let (tokens, at) = &mut *s;
        *tokens = (*tokens + now.saturating_duration_since(*at).as_secs_f64() * rate).min(rate);
        *at = now;
        // Debt is allowed: the bucket goes negative and later callers wait.
        *tokens -= n as f64;
        if *tokens >= 0.0 {
            Duration::ZERO
        } else {
            Duration::from_secs_f64(-*tokens / rate)
        }
    }

    pub async fn acquire(&self, n: u64) {
        let wait = self.reserve(n, Instant::now());
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
    }
}

/// Counts uploaded bytes and derives a smoothed rate.
#[derive(Default)]
pub struct RateMeter {
    total: AtomicU64,
    sample: Mutex<Option<(Instant, u64, f64)>>,
}

impl RateMeter {
    pub fn add(&self, n: u64) {
        self.total.fetch_add(n, Ordering::Relaxed);
    }

    pub fn total(&self) -> u64 {
        self.total.load(Ordering::Relaxed)
    }

    /// Exponentially weighted rate in bytes/s, updated on each call.
    pub fn rate(&self) -> f64 {
        self.rate_at(Instant::now())
    }

    fn rate_at(&self, now: Instant) -> f64 {
        let total = self.total();
        let mut s = self.sample.lock().unwrap_or_else(|e| e.into_inner());
        match *s {
            None => {
                *s = Some((now, total, 0.0));
                0.0
            }
            Some((at, prev, ewma)) => {
                let dt = now.saturating_duration_since(at).as_secs_f64();
                if dt < 0.2 {
                    return ewma;
                }
                let inst = (total - prev) as f64 / dt;
                // ~3 s time constant.
                let alpha = 1.0 - (-dt / 3.0).exp();
                let next = ewma + alpha * (inst - ewma);
                *s = Some((now, total, next));
                next
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn throttle_reserves() {
        let t = Throttle::new(1000);
        let t0 = Instant::now();
        assert_eq!(t.reserve(1000, t0), Duration::ZERO);
        assert_eq!(t.reserve(500, t0), Duration::from_millis(500));
        // Half a second later the debt is paid; another 500 waits 0.5 s.
        let w = t.reserve(500, t0 + Duration::from_millis(500));
        assert!((w.as_secs_f64() - 0.5).abs() < 1e-6, "{w:?}");
    }

    #[test]
    fn the_limit_can_change_while_uploads_run() {
        let t = Throttle::new(0);
        let t0 = Instant::now();
        assert_eq!(t.reserve(1 << 30, t0), Duration::ZERO);
        // A cap is set: one second's worth goes at once, then it waits.
        t.set_rate(1000);
        let t1 = Instant::now();
        assert_eq!(t.reserve(1000, t1), Duration::ZERO);
        let w = t.reserve(2000, t1);
        assert!((w.as_secs_f64() - 2.0).abs() < 0.05, "{w:?}");
        // Raised: the debt made under the old cap is forgotten.
        t.set_rate(1_000_000);
        assert_eq!(t.reserve(1000, Instant::now()), Duration::ZERO);
        // Setting the same value again does not refill the bucket.
        let t2 = Instant::now();
        assert_eq!(t.reserve(600_000, t2), Duration::ZERO);
        t.set_rate(1_000_000);
        assert!(t.reserve(600_000, t2) > Duration::ZERO);
        // Lifted.
        t.set_rate(0);
        assert_eq!(t.rate(), 0);
        assert_eq!(t.reserve(u64::MAX / 16, Instant::now()), Duration::ZERO);
    }

    #[test]
    fn zero_is_unlimited() {
        let t = Throttle::new(0);
        let t0 = Instant::now();
        for _ in 0..10 {
            assert_eq!(t.reserve(u64::MAX / 16, t0), Duration::ZERO);
        }
    }

    #[test]
    fn meter_converges() {
        let m = RateMeter::default();
        let t0 = Instant::now();
        assert_eq!(m.rate_at(t0), 0.0);
        let mut r = 0.0;
        for i in 1..=30 {
            m.add(1000);
            r = m.rate_at(t0 + Duration::from_secs(i));
        }
        assert!((r - 1000.0).abs() < 10.0, "{r}");
    }
}
