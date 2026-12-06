//! Live counters shared between the pipeline threads and the handle.

use crate::stop::StopReason;
use segcap_core::model::Hns;
use segcap_core::redaction::RedactionReason;
use serde::Serialize;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering::Relaxed};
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
    /// Video frames dropped because the segmenter could not keep up.
    pub frames_dropped_backpressure: AtomicU64,
    pub video_gaps: AtomicU64,
    /// Times one of the capture loops was blocked inside its own calls for
    /// longer than the discontinuity threshold and carried on.
    pub loop_stalls: AtomicU64,
    /// AAC frames dropped because the segmenter could not keep up.
    pub audio_frames_dropped: AtomicU64,
    /// Times the hooks stopped receiving input the OS was reporting.
    pub input_blind_episodes: AtomicU64,
    /// Workstation lock state: 0 unknown, 1 unlocked, 2 locked.
    pub session_lock: AtomicU32,
    /// A suspend or resume notification arrived and no capture loop has
    /// looked at it yet. Read with [`Counters::take_suspend_notice`].
    pub suspend_seen: AtomicBool,
    /// Time asleep that a capture loop measured on its clocks when it
    /// found that the machine had slept, in HNS. See [`Counters::slept`].
    pub slept_noticed: AtomicI64,
    /// Both clocks (wall, awake; see [`clock_pair`]) at the moment the
    /// stop reason was set.
    pub stopped_at: Mutex<Option<(Hns, Hns)>>,
    /// The open redaction, as [`redaction_code`] (0: none).
    pub redaction: AtomicU32,
    /// Redactions started so far.
    pub redaction_spans: AtomicU64,
    /// Video frames encoded black instead of the screen.
    pub frames_redacted: AtomicU64,
    pub failed: AtomicBool,
    /// The segmenter thread sealed (or gave up on) the last segment.
    pub segmenter_done: AtomicBool,
    pub stop_reason: Mutex<Option<StopReason>>,
    /// Why the caller stopped a healthy pipeline, when it said
    /// (`RecorderHandle::stop_because`). The pipeline's own reason, if it
    /// stopped on its own first, wins.
    pub asked_reason: Mutex<Option<StopReason>>,
    /// Things the user should know that are not errors (fallbacks, limits).
    pub notices: Mutex<Vec<String>>,
    pub encoder: Mutex<Option<crate::EncoderInfo>>,
    pub capture_method: Mutex<Option<String>>,
    /// The current display geometry and a counter that changes with it.
    pub geometry: Mutex<Option<segcap_core::model::DisplayGeometry>>,
    pub geometry_generation: AtomicU32,
    pub error: Mutex<Option<String>>,
    /// Encoder submission to output, per frame (see [`crate::latency`]).
    pub encode_latency: Mutex<crate::latency::LatencyHistogram>,
}

/// A redaction reason as a number an atomic can hold; 0 is "none".
pub fn redaction_code(reason: Option<RedactionReason>) -> u32 {
    match reason {
        None => 0,
        Some(RedactionReason::PasswordField) => 1,
        Some(RedactionReason::BlockedApp) => 2,
        Some(RedactionReason::NotAllowedApp) => 3,
        Some(RedactionReason::SecureDesktop) => 4,
        Some(RedactionReason::UnknownApp) => 5,
        Some(RedactionReason::UnknownFocus) => 6,
        Some(RedactionReason::Other) => 7,
    }
}

/// The inverse of [`redaction_code`].
pub fn redaction_from_code(code: u32) -> Option<RedactionReason> {
    Some(match code {
        1 => RedactionReason::PasswordField,
        2 => RedactionReason::BlockedApp,
        3 => RedactionReason::NotAllowedApp,
        4 => RedactionReason::SecureDesktop,
        5 => RedactionReason::UnknownApp,
        6 => RedactionReason::UnknownFocus,
        7 => RedactionReason::Other,
        _ => return None,
    })
}

impl Counters {
    pub fn add(c: &AtomicU64, n: u64) {
        c.fetch_add(n, Relaxed);
    }

    /// Record an unclassified error. See [`Counters::set_stop`].
    pub fn set_error(&self, e: String) {
        self.set_stop(StopReason::Error, e);
    }

    /// Record why the pipeline is stopping on its own. The first reason
    /// wins: later ones are usually consequences of it. Sets the flag behind
    /// `RecorderHandle::is_failed`, so the caller knows to call `stop()`.
    /// Returns true when this call set the reason.
    pub fn set_stop(&self, reason: StopReason, message: String) -> bool {
        let mut r = self.stop_reason.lock().unwrap_or_else(|p| p.into_inner());
        let first = r.is_none();
        if first {
            *r = Some(reason);
            *self.stopped_at.lock().unwrap_or_else(|p| p.into_inner()) = Some(clock_pair());
            let mut g = self.error.lock().unwrap_or_else(|p| p.into_inner());
            if g.is_none() {
                *g = Some(message);
            }
        }
        drop(r);
        self.failed.store(true, Relaxed);
        first
    }

    pub fn stop_reason(&self) -> Option<StopReason> {
        *self.stop_reason.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The caller is stopping the pipeline for `reason`.
    pub fn ask_stop(&self, reason: StopReason) {
        *self.asked_reason.lock().unwrap_or_else(|p| p.into_inner()) = Some(reason);
    }

    /// Why the session ended: what ended it on its own, else why the
    /// caller stopped it, else `Requested`.
    pub fn final_reason(&self) -> StopReason {
        self.stop_reason()
            .or(*self.asked_reason.lock().unwrap_or_else(|p| p.into_inner()))
            .unwrap_or(StopReason::Requested)
    }

    /// A capture loop found on its clocks that the machine slept for about
    /// `asleep` before the loop ran again. Only for sleep the clocks
    /// measured (`stall::measured_sleep`), never for an interval that was
    /// taken for a suspend on the strength of a notification alone.
    pub fn note_sleep(&self, asleep: Hns) {
        self.slept_noticed.fetch_add(asleep.max(0), Relaxed);
    }

    /// How long the machine is known to have slept around the end of the
    /// session, in HNS, at least: what a capture loop measured when it
    /// noticed the sleep after the fact, or the sleep since the pipeline
    /// began to stop on its own (a suspend is announced a moment before
    /// the machine sleeps, and the caller may only get to `stop()` after
    /// it is back), whichever is longer. The two can be the same sleep,
    /// seen both ways, so they are not added. Zero for a session that is
    /// healthy or ended without a sleep.
    ///
    /// Whoever restarts the recording needs this: by the time it looks at
    /// the clocks itself, the sleep is over and they show none.
    pub fn slept(&self) -> Hns {
        self.slept_as_of(clock_pair())
    }

    /// [`Counters::slept`] with the clocks reading `now` (wall, awake).
    pub fn slept_as_of(&self, now: (Hns, Hns)) -> Hns {
        let since_stop = match *self.stopped_at.lock().unwrap_or_else(|p| p.into_inner()) {
            Some((wall, awake)) => {
                let wall = now.0.saturating_sub(wall);
                let awake = now.1.saturating_sub(awake).max(0);
                wall.saturating_sub(awake).max(0)
            }
            None => 0,
        };
        self.slept_noticed.load(Relaxed).max(since_stop)
    }

    /// Whether the system reported a suspend or resume since the last call.
    /// Consuming it keeps a notification from explaining a clock step that
    /// happens hours later for another reason.
    pub fn take_suspend_notice(&self) -> bool {
        self.suspend_seen.swap(false, Relaxed)
    }

    pub fn add_notice(&self, notice: String) {
        let mut g = self.notices.lock().unwrap_or_else(|p| p.into_inner());
        if g.len() < 32 && !g.contains(&notice) {
            g.push(notice);
        }
    }

    /// Publish the display geometry (read by the handle and the input thread).
    pub fn set_geometry(&self, g: segcap_core::model::DisplayGeometry) {
        *self.geometry.lock().unwrap_or_else(|p| p.into_inner()) = Some(g);
        self.geometry_generation.fetch_add(1, Relaxed);
    }

    pub fn geometry(&self) -> Option<segcap_core::model::DisplayGeometry> {
        self.geometry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    pub fn set_session_locked(&self, locked: bool) {
        self.session_lock.store(if locked { 2 } else { 1 }, Relaxed);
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
            frames_dropped_backpressure: self.frames_dropped_backpressure.load(Relaxed),
            video_gaps: self.video_gaps.load(Relaxed),
            loop_stalls: self.loop_stalls.load(Relaxed),
            audio_frames_dropped: self.audio_frames_dropped.load(Relaxed),
            input_blind_episodes: self.input_blind_episodes.load(Relaxed),
            session_locked: match self.session_lock.load(Relaxed) {
                1 => Some(false),
                2 => Some(true),
                _ => None,
            },
            redaction: redaction_from_code(self.redaction.load(Relaxed)),
            redaction_spans: self.redaction_spans.load(Relaxed),
            frames_redacted: self.frames_redacted.load(Relaxed),
            stop_reason: self.stop_reason(),
            restartable: self.stop_reason().is_some_and(StopReason::restartable),
            notices: self
                .notices
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone(),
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

/// One reading of both clocks in HNS, each from its own origin: the wall
/// clock, which keeps counting while the machine sleeps, and the awake
/// clock, which stands still. Their difference over an interval is the
/// time spent asleep (see [`crate::stall`]).
pub fn clock_pair() -> (Hns, Hns) {
    let (ticks, freq) = crate::clock::raw_now();
    (
        crate::clock::ticks_to_hns(ticks, freq),
        crate::clock::awake_now(),
    )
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
    /// Video frames dropped (in whole GOPs) because the disk writer could
    /// not keep up.
    pub frames_dropped_backpressure: u64,
    /// Declared holes in the video (`video_gap` events): from dropping
    /// under back-pressure, or from a capture loop that was blocked.
    pub video_gaps: u64,
    /// Times a capture loop spent more than five seconds inside its own
    /// calls (a slow driver or device call) and carried on.
    pub loop_stalls: u64,
    pub audio_frames_dropped: u64,
    /// Times the input hooks went blind (see the `input_blind` event).
    pub input_blind_episodes: u64,
    /// Whether the workstation is locked. `None` until the first lock or
    /// unlock notification. The recorder does not pause on lock; the caller
    /// decides.
    pub session_locked: Option<bool>,
    /// Why the recording is being redacted right now (see
    /// `docs/privacy.md`); `None` while nothing is.
    pub redaction: Option<RedactionReason>,
    /// Redactions started so far (`redaction_started` events).
    pub redaction_spans: u64,
    /// Video frames encoded black instead of the screen.
    pub frames_redacted: u64,
    /// Why the pipeline stopped on its own, once it has. `None` while it is
    /// healthy. After `stop()` the summary carries the final reason.
    pub stop_reason: Option<StopReason>,
    /// True when `stop_reason` is an interruption that a new session
    /// recovers from (suspend, clock jump, display or device lost).
    pub restartable: bool,
    /// Notices that are not errors: encoder fallbacks, applied limits.
    pub notices: Vec<String>,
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
    fn redaction_codes_round_trip() {
        assert_eq!(redaction_from_code(redaction_code(None)), None);
        for r in [
            RedactionReason::PasswordField,
            RedactionReason::BlockedApp,
            RedactionReason::NotAllowedApp,
            RedactionReason::SecureDesktop,
            RedactionReason::UnknownApp,
            RedactionReason::UnknownFocus,
            RedactionReason::Other,
        ] {
            assert_ne!(redaction_code(Some(r)), 0);
            assert_eq!(redaction_from_code(redaction_code(Some(r))), Some(r));
        }
        let c = Counters::default();
        assert_eq!(c.snapshot(None).redaction, None);
        c.redaction
            .store(redaction_code(Some(RedactionReason::BlockedApp)), Relaxed);
        assert_eq!(
            c.snapshot(None).redaction,
            Some(RedactionReason::BlockedApp)
        );
    }

    #[test]
    fn first_error_wins() {
        let c = Counters::default();
        c.set_error("a".into());
        c.set_error("b".into());
        let s = c.snapshot(None);
        assert_eq!(s.error.as_deref(), Some("a"));
        assert!(c.failed.load(Relaxed));
        assert_eq!(s.stop_reason, Some(StopReason::Error));
        assert!(!s.restartable);
    }

    #[test]
    fn first_stop_reason_wins_and_marks_restartable() {
        let c = Counters::default();
        assert_eq!(c.snapshot(None).stop_reason, None);
        // A suspend notice is consumed by the first reader.
        assert!(!c.take_suspend_notice());
        c.suspend_seen.store(true, Relaxed);
        assert!(c.take_suspend_notice());
        assert!(!c.take_suspend_notice());
        assert!(c.set_stop(StopReason::Suspend, "system is suspending".into()));
        // Consequences of the stop (a producer finding the segmenter gone)
        // do not replace it.
        assert!(!c.set_stop(StopReason::Error, "segmenter thread is gone".into()));
        let s = c.snapshot(None);
        assert_eq!(s.stop_reason, Some(StopReason::Suspend));
        assert!(s.restartable);
        assert_eq!(s.error.as_deref(), Some("system is suspending"));
        assert!(c.failed.load(Relaxed));
    }

    #[test]
    fn sleep_around_the_stop_is_reported_however_it_was_noticed() {
        use segcap_core::model::HNS_PER_SEC as S;
        // A healthy session has not slept.
        let c = Counters::default();
        assert_eq!(c.slept_as_of((500 * S, 400 * S)), 0);

        // The suspend was announced, the reason set, and then the machine
        // slept for an hour before anyone called stop().
        let c = Counters::default();
        assert!(c.set_stop(StopReason::Suspend, "system is suspending".into()));
        *c.stopped_at.lock().unwrap() = Some((100 * S, 50 * S));
        assert_eq!(c.slept_as_of((100 * S, 50 * S)), 0);
        assert_eq!(c.slept_as_of((3702 * S, 52 * S)), 3600 * S);
        // Time awake since then is not sleep.
        assert_eq!(c.slept_as_of((3760 * S, 110 * S)), 3600 * S);

        // No announcement: the loop found the sleep on its clocks after
        // resume and only then set the reason. Nothing sleeps after that.
        let c = Counters::default();
        c.note_sleep(1200 * S);
        assert!(c.set_stop(StopReason::Suspend, "the system was suspended".into()));
        *c.stopped_at.lock().unwrap() = Some((5000 * S, 900 * S));
        assert_eq!(c.slept_as_of((5003 * S, 903 * S)), 1200 * S);

        // Announced and also found on the clocks after resume: one sleep,
        // not two.
        let c = Counters::default();
        assert!(c.set_stop(StopReason::Suspend, "system is suspending".into()));
        *c.stopped_at.lock().unwrap() = Some((100 * S, 50 * S));
        c.note_sleep(3599 * S);
        assert_eq!(c.slept_as_of((3702 * S, 52 * S)), 3600 * S);

        // An interruption with no sleep anywhere reports none.
        let c = Counters::default();
        assert!(c.set_stop(StopReason::DisplayLost, "the monitor is gone".into()));
        *c.stopped_at.lock().unwrap() = Some((10 * S, 10 * S));
        assert_eq!(c.slept_as_of((40 * S, 40 * S)), 0);
        // The real clocks, read a moment apart, show none either.
        assert!(Counters::default().slept() < S);
    }

    #[test]
    fn notices_are_deduplicated_and_lock_state_is_tristate() {
        let c = Counters::default();
        c.add_notice("a".into());
        c.add_notice("a".into());
        c.add_notice("b".into());
        assert_eq!(c.snapshot(None).notices, vec!["a", "b"]);
        assert_eq!(c.snapshot(None).session_locked, None);
        c.set_session_locked(true);
        assert_eq!(c.snapshot(None).session_locked, Some(true));
        c.set_session_locked(false);
        assert_eq!(c.snapshot(None).session_locked, Some(false));
    }
}
