//! Encode latency accounting: how long a frame spends inside the encoder.
//!
//! The video thread notes the instant it hands a frame to the encoder
//! ([`SubmitTracker::submit`]) and the instant the matching access unit comes
//! back ([`SubmitTracker::complete`]); the difference goes into a fixed-size
//! [`LatencyHistogram`], so a recorder that runs all day uses constant
//! memory. Percentiles are therefore quantised to [`BUCKET_MICROS`].
//!
//! What this measures: encoder submission to encoder output, on the video
//! thread. For a synchronous software MFT that is the encode time itself;
//! for an asynchronous hardware MFT it includes the time the frame waits in
//! the encoder's queue. It does not include capture or colour conversion.

use serde::Serialize;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Width of one histogram bucket.
pub const BUCKET_MICROS: u64 = 100;
/// Latencies at or above this land in the overflow bucket (the exact
/// maximum is still tracked separately).
pub const RANGE_MICROS: u64 = 500_000;
const BUCKETS: usize = (RANGE_MICROS / BUCKET_MICROS) as usize;

/// Fixed-memory latency histogram (100 microsecond buckets up to 500 ms).
#[derive(Debug, Clone)]
pub struct LatencyHistogram {
    buckets: Vec<u32>,
    overflow: u64,
    count: u64,
    sum_micros: u64,
    max_micros: u64,
}

impl Default for LatencyHistogram {
    fn default() -> Self {
        Self {
            buckets: vec![0; BUCKETS],
            overflow: 0,
            count: 0,
            sum_micros: 0,
            max_micros: 0,
        }
    }
}

impl LatencyHistogram {
    pub fn record(&mut self, d: Duration) {
        let us = d.as_micros().min(u64::MAX as u128) as u64;
        match self.buckets.get_mut((us / BUCKET_MICROS) as usize) {
            Some(b) => *b = b.saturating_add(1),
            None => self.overflow += 1,
        }
        self.count += 1;
        self.sum_micros = self.sum_micros.saturating_add(us);
        self.max_micros = self.max_micros.max(us);
    }

    pub fn count(&self) -> u64 {
        self.count
    }

    /// Nearest-rank percentile in microseconds: the upper edge of the bucket
    /// holding the sample of that rank (never above the exact maximum).
    fn percentile_micros(&self, p: f64) -> u64 {
        let rank = ((p / 100.0) * self.count as f64).ceil().max(1.0) as u64;
        let mut seen = 0u64;
        for (i, &b) in self.buckets.iter().enumerate() {
            seen += b as u64;
            if seen >= rank {
                return ((i as u64 + 1) * BUCKET_MICROS).min(self.max_micros);
            }
        }
        self.max_micros
    }

    /// `None` until at least one latency was recorded.
    pub fn summary(&self) -> Option<LatencySummary> {
        if self.count == 0 {
            return None;
        }
        let ms = |us: u64| us as f64 / 1000.0;
        Some(LatencySummary {
            samples: self.count,
            mean_ms: self.sum_micros as f64 / self.count as f64 / 1000.0,
            p50_ms: ms(self.percentile_micros(50.0)),
            p95_ms: ms(self.percentile_micros(95.0)),
            p99_ms: ms(self.percentile_micros(99.0)),
            max_ms: ms(self.max_micros),
            resolution_ms: ms(BUCKET_MICROS),
        })
    }
}

/// Encoder submission to encoder output, in milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct LatencySummary {
    /// Number of frames the figures are computed from.
    pub samples: u64,
    pub mean_ms: f64,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub p99_ms: f64,
    /// Exact (not quantised).
    pub max_ms: f64,
    /// Quantisation of the percentiles (histogram bucket width).
    pub resolution_ms: f64,
}

/// Matches encoder outputs back to the instant their input was submitted,
/// by presentation timestamp.
#[derive(Debug, Default)]
pub struct SubmitTracker {
    pending: VecDeque<(i64, Instant)>,
}

impl SubmitTracker {
    /// More frames in flight than any encoder holds; older entries belong to
    /// frames the encoder dropped.
    const MAX_PENDING: usize = 512;

    pub fn submit(&mut self, pts: i64, now: Instant) {
        if self.pending.len() >= Self::MAX_PENDING {
            self.pending.pop_front();
        }
        self.pending.push_back((pts, now));
    }

    /// Latency of the output with timestamp `pts`, if its submission is
    /// known. Entries for earlier frames that never produced an output are
    /// discarded.
    pub fn complete(&mut self, pts: i64, now: Instant) -> Option<Duration> {
        while let Some(&(p, at)) = self.pending.front() {
            if p > pts {
                break;
            }
            self.pending.pop_front();
            if p == pts {
                return Some(now.saturating_duration_since(at));
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_histogram_has_no_summary() {
        assert_eq!(LatencyHistogram::default().summary(), None);
    }

    #[test]
    fn percentiles_use_bucket_upper_edges() {
        let mut h = LatencyHistogram::default();
        for ms in 1..=100u64 {
            h.record(Duration::from_millis(ms));
        }
        let s = h.summary().unwrap();
        assert_eq!(s.samples, 100);
        assert!((s.mean_ms - 50.5).abs() < 1e-9);
        // The 50th sample is 50.0 ms, which sits in bucket [50.0, 50.1).
        assert!((s.p50_ms - 50.1).abs() < 1e-9, "{}", s.p50_ms);
        assert!((s.p95_ms - 95.1).abs() < 1e-9, "{}", s.p95_ms);
        assert!((s.p99_ms - 99.1).abs() < 1e-9, "{}", s.p99_ms);
        assert_eq!(s.max_ms, 100.0);
    }

    #[test]
    fn percentiles_never_exceed_the_exact_maximum() {
        let mut h = LatencyHistogram::default();
        h.record(Duration::from_micros(1_234));
        let s = h.summary().unwrap();
        assert_eq!(s.max_ms, 1.234);
        assert_eq!(s.p50_ms, 1.234);
        assert_eq!(s.p99_ms, 1.234);
    }

    #[test]
    fn overflow_counts_and_keeps_the_maximum() {
        let mut h = LatencyHistogram::default();
        h.record(Duration::from_millis(2));
        h.record(Duration::from_secs(3));
        let s = h.summary().unwrap();
        assert_eq!(s.samples, 2);
        assert_eq!(s.max_ms, 3000.0);
        assert_eq!(s.p99_ms, 3000.0);
        assert!((s.p50_ms - 2.1).abs() < 1e-9);
    }

    #[test]
    fn tracker_matches_by_timestamp_and_skips_lost_frames() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut t = SubmitTracker::default();
        t.submit(100, at(0));
        t.submit(200, at(10));
        t.submit(300, at(20));
        // The encoder skipped pts 100.
        assert_eq!(t.complete(200, at(25)), Some(Duration::from_millis(15)));
        assert_eq!(t.complete(250, at(26)), None);
        assert_eq!(t.complete(300, at(40)), Some(Duration::from_millis(20)));
        assert_eq!(t.complete(300, at(41)), None);
    }

    #[test]
    fn tracker_is_bounded() {
        let now = Instant::now();
        let mut t = SubmitTracker::default();
        for pts in 0..10_000 {
            t.submit(pts, now);
        }
        assert_eq!(t.pending.len(), SubmitTracker::MAX_PENDING);
    }
}
