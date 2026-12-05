//! Small in-memory token-bucket limiter, keyed by client IP.
//!
//! Only `POST /v1/devices` uses it: that is the one route an attacker
//! without a token can hit to guess the enrollment key. Per-process state
//! is fine for that purpose; a multi-instance deployment gets N times the
//! budget, which is still far below anything useful for guessing.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub struct RateLimiter {
    burst: f64,
    per_sec: f64,
    buckets: Mutex<HashMap<IpAddr, (f64, Instant)>>,
}

/// Above this many tracked clients, idle (full) buckets are dropped.
const PRUNE_AT: usize = 10_000;

impl RateLimiter {
    /// `burst` requests at once, refilling one every `interval`.
    pub fn new(burst: u32, interval: Duration) -> Self {
        Self {
            burst: f64::from(burst),
            per_sec: 1.0 / interval.as_secs_f64(),
            buckets: Mutex::new(HashMap::new()),
        }
    }

    pub fn check(&self, key: IpAddr) -> bool {
        self.check_at(key, Instant::now())
    }

    fn check_at(&self, key: IpAddr, now: Instant) -> bool {
        let mut map = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        if map.len() >= PRUNE_AT {
            let (burst, rate) = (self.burst, self.per_sec);
            map.retain(|_, (tokens, at)| {
                *tokens + now.duration_since(*at).as_secs_f64() * rate < burst
            });
        }
        let (tokens, at) = map.entry(key).or_insert((self.burst, now));
        *tokens = (*tokens + now.saturating_duration_since(*at).as_secs_f64() * self.per_sec)
            .min(self.burst);
        *at = now;
        if *tokens >= 1.0 {
            *tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn burst_then_refill() {
        let l = RateLimiter::new(3, Duration::from_secs(10));
        let ip: IpAddr = "10.0.0.1".parse().unwrap();
        let other: IpAddr = "10.0.0.2".parse().unwrap();
        let t0 = Instant::now();
        assert!(l.check_at(ip, t0));
        assert!(l.check_at(ip, t0));
        assert!(l.check_at(ip, t0));
        assert!(!l.check_at(ip, t0));
        assert!(l.check_at(other, t0), "keys are independent");
        assert!(!l.check_at(ip, t0 + Duration::from_secs(5)));
        assert!(l.check_at(ip, t0 + Duration::from_secs(11)));
        assert!(!l.check_at(ip, t0 + Duration::from_secs(11)));
    }
}
