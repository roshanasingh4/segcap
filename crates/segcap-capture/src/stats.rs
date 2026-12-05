//! Live counters shared between the pipeline threads and the handle.

use serde::Serialize;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::Mutex;

/// Lock-free counters updated by the pipeline threads.
#[derive(Debug, Default)]
pub struct Counters {
    pub frames_captured: AtomicU64,
    pub frames_encoded: AtomicU64,
    pub frames_dropped: AtomicU64,
    pub frames_duplicated: AtomicU64,
    pub slots_skipped: AtomicU64,
    pub keyframes: AtomicU64,
    pub video_bytes: AtomicU64,
    pub audio_frames_encoded: AtomicU64,
    pub audio_silence_frames: AtomicU64,
    pub input_events: AtomicU64,
    pub input_events_dropped: AtomicU64,
    pub segments_sealed: AtomicU64,
    pub current_segment: AtomicU32,
    pub device_recoveries: AtomicU32,
    pub failed: AtomicBool,
    pub encoder: Mutex<Option<crate::EncoderInfo>>,
    pub capture_method: Mutex<Option<String>>,
    pub error: Mutex<Option<String>>,
    /// Encoder submission to output, per frame (see [`crate::latency`]).
    pub encode_latency: Mutex<crate::latency::LatencyHistogram>,
}

impl Counters {
    pub fn add(c: &AtomicU64, n: u64) {
        c.fetch_add(n, Relaxed);
    }

    pub fn set_error(&self, e: String) {
        self.failed.store(true, Relaxed);
        let mut g = self.error.lock().unwrap_or_else(|p| p.into_inner());
        if g.is_none() {
            *g = Some(e);
        }
    }

    pub fn snapshot(&self, cpu_percent: Option<f64>) -> RecorderStats {
        let encoder = self
            .encoder
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        RecorderStats {
            frames_captured: self.frames_captured.load(Relaxed),
            frames_encoded: self.frames_encoded.load(Relaxed),
            frames_dropped: self.frames_dropped.load(Relaxed),
            frames_duplicated: self.frames_duplicated.load(Relaxed),
            slots_skipped: self.slots_skipped.load(Relaxed),
            keyframes: self.keyframes.load(Relaxed),
            video_bytes: self.video_bytes.load(Relaxed),
            audio_frames_encoded: self.audio_frames_encoded.load(Relaxed),
            audio_silence_frames: self.audio_silence_frames.load(Relaxed),
            input_events: self.input_events.load(Relaxed),
            input_events_dropped: self.input_events_dropped.load(Relaxed),
            encoder_name: encoder.as_ref().map(|e| e.name.clone()),
            hardware_encoder: encoder.as_ref().map(|e| e.hardware),
            capture_method: self
                .capture_method
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone(),
            segments_sealed: self.segments_sealed.load(Relaxed),
            current_segment: self.current_segment.load(Relaxed),
            device_recoveries: self.device_recoveries.load(Relaxed),
            process_cpu_percent: cpu_percent,
            encode_latency: self
                .encode_latency
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .summary(),
            error: self.error.lock().unwrap_or_else(|p| p.into_inner()).clone(),
        }
    }
}

/// Point-in-time view of the recorder, serialisable for the CLI.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct RecorderStats {
    /// New frames delivered by the capture source.
    pub frames_captured: u64,
    /// Video access units produced by the encoder.
    pub frames_encoded: u64,
    /// Captured frames discarded because a newer one arrived in the same slot.
    pub frames_dropped: u64,
    /// Slots filled by repeating the previous frame (idle desktop).
    pub frames_duplicated: u64,
    /// Slots skipped because the pipeline fell behind (overload).
    pub slots_skipped: u64,
    pub keyframes: u64,
    pub video_bytes: u64,
    pub audio_frames_encoded: u64,
    /// 48 kHz frames of silence inserted to keep the audio timeline continuous.
    pub audio_silence_frames: u64,
    pub input_events: u64,
    pub input_events_dropped: u64,
    pub encoder_name: Option<String>,
    pub hardware_encoder: Option<bool>,
    pub capture_method: Option<String>,
    pub segments_sealed: u64,
    pub current_segment: u32,
    pub device_recoveries: u32,
    /// Process CPU usage since the previous `stats()` call, as a percentage
    /// of all logical processors (0..=100).
    pub process_cpu_percent: Option<f64>,
    /// Time from handing a frame to the encoder until its access unit came
    /// out, over the whole session so far. `None` until a frame was matched.
    pub encode_latency: Option<crate::latency::LatencySummary>,
    pub error: Option<String>,
}

/// CPU usage as a percentage of all logical processors.
pub fn cpu_percent(cpu_delta_hns: u64, wall_delta_hns: u64, logical_cpus: u32) -> Option<f64> {
    if wall_delta_hns == 0 || logical_cpus == 0 {
        return None;
    }
    let pct = cpu_delta_hns as f64 * 100.0 / (wall_delta_hns as f64 * logical_cpus as f64);
    Some(pct.clamp(0.0, 100.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_math() {
        assert_eq!(cpu_percent(10, 0, 4), None);
        assert_eq!(cpu_percent(10_000_000, 10_000_000, 4), Some(25.0));
        assert_eq!(cpu_percent(80_000_000, 10_000_000, 4), Some(100.0));
    }

    #[test]
    fn first_error_wins() {
        let c = Counters::default();
        c.set_error("a".into());
        c.set_error("b".into());
        let s = c.snapshot(None);
        assert_eq!(s.error.as_deref(), Some("a"));
        assert!(c.failed.load(Relaxed));
    }
}
