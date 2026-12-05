//! Upload bandwidth limiting and rate measurement.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Token bucket shared by all concurrent uploads. Callers ask for `n`
/// bytes before sending them and are delayed so the long-run rate stays at
/// or below the limit. Burst is one second's worth. A limit of 0 means
/// unlimited.
pub struct Throttle {
    rate: f64,
    state: Mutex<(f64, Instant)>,
}

impl Throttle {
    pub fn new(bytes_per_sec: u64) -> Self {
        let rate = bytes_per_sec as f64;
        Self {
            rate,
            state: Mutex::new((rate, Instant::now())),
        }
    }

    /// How long to wait before `n` bytes may be sent, reserving them.
    fn reserve(&self, n: u64, now: Instant) -> Duration {
        if self.rate == 0.0 {
            return Duration::ZERO;
        }
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let (tokens, at) = &mut *s;
        *tokens =
            (*tokens + now.saturating_duration_since(*at).as_secs_f64() * self.rate).min(self.rate);
        *at = now;
        // Debt is allowed: the bucket goes negative and later callers wait.
        *tokens -= n as f64;
        if *tokens >= 0.0 {
            Duration::ZERO
        } else {
            Duration::from_secs_f64(-*tokens / self.rate)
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
