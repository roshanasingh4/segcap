//! Small in-memory token-bucket limiter, keyed by client network.
//!
//! Only `POST /v1/devices` uses it: that is the one route an attacker
//! without a token can hit to guess the enrollment key. Per-process state
//! is fine for that purpose; a multi-instance deployment gets N times the
//! budget, which is still far below anything useful for guessing.
//!
//! Keys are IPv4 addresses and IPv6 /64 prefixes (one host usually owns a
//! whole /64, so per-address keys would be free to rotate). The map is
//! bounded: once [`MAX_KEYS`] clients are tracked and none can be pruned,
//! new clients share a single overflow bucket.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Key {
    V4([u8; 4]),
    V6Net([u8; 8]),
    Overflow,
}

impl Key {
    fn of(ip: IpAddr) -> Self {
        match ip {
            IpAddr::V4(v4) => Key::V4(v4.octets()),
            IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
                Some(v4) => Key::V4(v4.octets()),
                None => {
                    let o = v6.octets();
                    let mut net = [0u8; 8];
                    net.copy_from_slice(&o[..8]);
                    Key::V6Net(net)
                }
            },
        }
    }
}

pub struct RateLimiter {
    burst: f64,
    per_sec: f64,
    buckets: Mutex<HashMap<Key, (f64, Instant)>>,
}

/// Most clients tracked at once.
pub const MAX_KEYS: usize = 10_000;

impl RateLimiter {
    /// `burst` requests at once, refilling one every `interval`.
    pub fn new(burst: u32, interval: Duration) -> Self {
        Self {
            burst: f64::from(burst),
            per_sec: 1.0 / interval.as_secs_f64(),
            buckets: Mutex::new(HashMap::new()),
        }
    }

    pub fn check(&self, ip: IpAddr) -> bool {
        self.check_at(Key::of(ip), Instant::now())
    }

    fn check_at(&self, key: Key, now: Instant) -> bool {
        let mut map = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        let mut key = key;
        if !map.contains_key(&key) && map.len() >= MAX_KEYS {
            // Drop buckets that have refilled completely: they carry no
            // information.
            let (burst, rate) = (self.burst, self.per_sec);
            map.retain(|k, (tokens, at)| {
                *k == Key::Overflow
                    || *tokens + now.saturating_duration_since(*at).as_secs_f64() * rate < burst
            });
            if map.len() >= MAX_KEYS {
                key = Key::Overflow;
            }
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

    #[cfg(test)]
    fn len(&self) -> usize {
        self.buckets.lock().unwrap().len()
    }
}

/// The client address to rate-limit. Behind a trusted reverse proxy that
/// is the last `X-Forwarded-For` entry (the one the proxy appended; earlier
/// entries are client-controlled). Otherwise the socket peer.
pub fn client_ip(peer: Option<IpAddr>, forwarded_for: Option<&str>, trusted_proxy: bool) -> IpAddr {
    let fallback = peer.unwrap_or(IpAddr::from([0, 0, 0, 0]));
    if !trusted_proxy {
        return fallback;
    }
    forwarded_for
        .and_then(|v| v.rsplit(',').next())
        .and_then(|last| last.trim().parse().ok())
        .unwrap_or(fallback)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn k(s: &str) -> Key {
        Key::of(s.parse().unwrap())
    }

    #[test]
    fn burst_then_refill() {
        let l = RateLimiter::new(3, Duration::from_secs(10));
        let (ip, other) = (k("10.0.0.1"), k("10.0.0.2"));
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

    #[test]
    fn ipv6_is_keyed_by_64() {
        assert_eq!(k("2001:db8:1:2::1"), k("2001:db8:1:2:ffff::9"));
        assert_ne!(k("2001:db8:1:2::1"), k("2001:db8:1:3::1"));
        assert_eq!(k("::ffff:10.0.0.1"), k("10.0.0.1"));
    }

    #[test]
    fn map_is_bounded() {
        let l = RateLimiter::new(1, Duration::from_secs(3600));
        let t0 = Instant::now();
        for i in 0..MAX_KEYS as u32 {
            assert!(l.check_at(Key::V4(i.to_be_bytes()), t0));
        }
        // Nothing can be pruned: newcomers share the overflow bucket.
        assert!(l.check_at(k("192.0.2.1"), t0));
        assert!(!l.check_at(k("192.0.2.2"), t0));
        assert!(l.len() <= MAX_KEYS + 1);
        // Once buckets refill they are pruned and newcomers get their own.
        let later = t0 + Duration::from_secs(7200);
        assert!(l.check_at(k("192.0.2.3"), later));
        assert!(l.len() <= 3, "{}", l.len());
    }

    #[test]
    fn forwarded_for_only_behind_a_trusted_proxy() {
        let peer: IpAddr = "10.0.0.9".parse().unwrap();
        let xff = Some("1.2.3.4, 5.6.7.8");
        assert_eq!(client_ip(Some(peer), xff, false), peer);
        assert_eq!(
            client_ip(Some(peer), xff, true),
            "5.6.7.8".parse::<IpAddr>().unwrap()
        );
        assert_eq!(client_ip(Some(peer), Some("garbage"), true), peer);
        assert_eq!(client_ip(Some(peer), None, true), peer);
    }
}
