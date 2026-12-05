//! Constant-frame-rate pacing.
//!
//! The capture loop is driven by the clock, not by the capture API: output
//! frame `n` has presentation time `n * 10^7 / fps` exactly, computed from the
//! slot number so there is no accumulated rounding drift. At each slot the
//! loop takes the newest captured frame:
//!
//! - several frames arrived since the last slot: encode the newest, the
//!   older ones count as dropped (source faster than target fps);
//! - no frame arrived (WGC sends nothing while the desktop is idle): encode
//!   the previous frame again, counted as duplicated;
//! - the loop woke up late by more than a slot (encoder too slow): skip the
//!   missed slots instead of bursting, so latency stays bounded. The muxer
//!   derives the previous sample's duration from the next dts, so a skipped
//!   slot simply makes one frame last longer.

use crate::stop::DISCONTINUITY_THRESHOLD;
use segcap_core::model::{Hns, HNS_PER_SEC};

/// The clock is further past the next slot than any overload explains: the
/// machine was suspended or the clock jumped. See
/// [`crate::stop::DISCONTINUITY_THRESHOLD`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClockJump {
    /// How far past the due slot the clock is.
    pub gap: Hns,
}

#[derive(Debug, Clone)]
pub struct FramePacer {
    fps: u32,
    next_slot: u64,
}

/// What the loop should do for one slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tick {
    pub slot: u64,
    pub pts: Hns,
    pub duration: Hns,
    /// Slots that were skipped because the loop woke up late.
    pub skipped: u64,
}

impl FramePacer {
    /// Start pacing at the first slot at or after `now`.
    pub fn new(fps: u32, now: Hns) -> Self {
        assert!(fps > 0);
        let mut p = Self { fps, next_slot: 0 };
        p.next_slot = p.first_slot_at_or_after(now.max(0));
        p
    }

    pub fn fps(&self) -> u32 {
        self.fps
    }

    /// Presentation time of slot `n`.
    pub fn slot_time(&self, n: u64) -> Hns {
        ((n as i128 * HNS_PER_SEC as i128) / self.fps as i128) as i64
    }

    /// Nominal frame interval (rounded down).
    pub fn interval(&self) -> Hns {
        HNS_PER_SEC / self.fps as i64
    }

    fn last_slot_at_or_before(&self, t: Hns) -> u64 {
        if t <= 0 {
            return 0;
        }
        ((t as i128 * self.fps as i128) / HNS_PER_SEC as i128) as u64
    }

    fn first_slot_at_or_after(&self, t: Hns) -> u64 {
        let n = self.last_slot_at_or_before(t);
        if self.slot_time(n) < t {
            n + 1
        } else {
            n
        }
    }

    /// Session time at which the next slot is due.
    pub fn next_deadline(&self) -> Hns {
        self.slot_time(self.next_slot)
    }

    /// Like [`FramePacer::on_tick`], but refuses to skip across a clock
    /// discontinuity: when `now` is more than the discontinuity threshold
    /// past the due slot, nothing is emitted, the pacer is left untouched
    /// and the gap is reported so the caller can end the recording. Without
    /// this a resume from sleep would stretch one frame over the whole time
    /// the machine was off.
    pub fn try_tick(&mut self, now: Hns) -> Result<Tick, ClockJump> {
        let gap = now - self.next_deadline();
        if gap > DISCONTINUITY_THRESHOLD {
            return Err(ClockJump { gap });
        }
        Ok(self.on_tick(now))
    }

    /// Restart pacing at the first slot at or after `now`, never moving
    /// backwards. For a pause the pipeline itself caused and already
    /// accounts for (rebuilding the capture stack after device loss), so it
    /// is not mistaken for a clock jump. Returns the slots passed over.
    pub fn resync(&mut self, now: Hns) -> u64 {
        let next = self.first_slot_at_or_after(now.max(0)).max(self.next_slot);
        let skipped = next - self.next_slot;
        self.next_slot = next;
        skipped
    }

    /// Call when `now >= next_deadline()`. Returns the slot to emit.
    pub fn on_tick(&mut self, now: Hns) -> Tick {
        let latest = self.last_slot_at_or_before(now).max(self.next_slot);
        let skipped = latest - self.next_slot;
        let pts = self.slot_time(latest);
        let duration = self.slot_time(latest + 1) - pts;
        self.next_slot = latest + 1;
        Tick {
            slot: latest,
            pts,
            duration,
            skipped,
        }
    }
}

/// Decision for one slot given how many new frames the source produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlotAction {
    /// Convert and encode the newest frame; `dropped` older ones were discarded.
    EncodeNew { dropped: u32 },
    /// Re-encode the previous frame (constant frame rate while idle).
    Duplicate,
    /// Nothing captured yet; emit nothing (the stream must start with a real frame).
    Wait,
}

pub fn decide(new_frames: u32, have_previous: bool) -> SlotAction {
    match (new_frames, have_previous) {
        (0, true) => SlotAction::Duplicate,
        (0, false) => SlotAction::Wait,
        (n, _) => SlotAction::EncodeNew { dropped: n - 1 },
    }
}

/// Keyframe cadence: an IDR is due when the slot about to be encoded lies in
/// a later whole second of session time than the previously encoded slot
/// (or nothing was encoded yet, or the encoder was just rebuilt:
/// `prev_slot` is `None`). Time based rather than frame-count based, so
/// skipped slots cannot stretch a GOP past one second.
pub fn keyframe_due(prev_slot: Option<u64>, slot: u64, fps: u32) -> bool {
    match prev_slot {
        None => true,
        Some(prev) => slot / fps as u64 != prev / fps as u64,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyframe_cadence_is_time_based() {
        assert!(keyframe_due(None, 0, 30));
        assert!(keyframe_due(None, 17, 30));
        assert!(!keyframe_due(Some(0), 1, 30));
        assert!(!keyframe_due(Some(28), 29, 30));
        assert!(keyframe_due(Some(29), 30, 30));
        // Skipped slots across a second boundary still produce an IDR.
        assert!(keyframe_due(Some(27), 33, 30));
        // Exactly one IDR per second at constant rate.
        let mut prev = None;
        let idrs = (0..300u64)
            .filter(|&n| {
                let due = keyframe_due(prev, n, 30);
                prev = Some(n);
                due
            })
            .count();
        assert_eq!(idrs, 10);
    }

    #[test]
    fn slot_times_do_not_drift() {
        let p = FramePacer::new(60, 0);
        assert_eq!(p.slot_time(0), 0);
        assert_eq!(p.slot_time(60), HNS_PER_SEC);
        assert_eq!(p.slot_time(60 * 3600), 3600 * HNS_PER_SEC);
        // 30000/1001-like rates are not used, but odd integer rates must also be exact.
        let p = FramePacer::new(7, 0);
        assert_eq!(p.slot_time(7 * 1000), 1000 * HNS_PER_SEC);
    }

    #[test]
    fn starts_at_first_slot_after_now() {
        let p = FramePacer::new(60, 1);
        assert_eq!(p.next_deadline(), p.slot_time(1));
        let p = FramePacer::new(60, 0);
        assert_eq!(p.next_deadline(), 0);
        let t = FramePacer::new(60, 0).slot_time(5);
        assert_eq!(FramePacer::new(60, t).next_deadline(), t);
    }

    #[test]
    fn on_time_ticks_are_contiguous() {
        let mut p = FramePacer::new(30, 0);
        let mut durations = 0;
        for n in 0..30u64 {
            let due = p.next_deadline();
            let t = p.on_tick(due + 10);
            assert_eq!(t.slot, n);
            assert_eq!(t.skipped, 0);
            durations += t.duration;
        }
        assert_eq!(durations, HNS_PER_SEC);
    }

    #[test]
    fn late_wakeup_skips_slots() {
        let mut p = FramePacer::new(60, 0);
        p.on_tick(0);
        // Wake up 3.5 slots late.
        let t = p.on_tick(p.slot_time(4) + p.interval() / 2);
        assert_eq!(t.slot, 4);
        assert_eq!(t.skipped, 3);
        assert_eq!(p.next_deadline(), p.slot_time(5));
    }

    #[test]
    fn clock_jump_is_reported_not_skipped() {
        let mut p = FramePacer::new(30, 0);
        for _ in 0..90 {
            let due = p.next_deadline();
            p.try_tick(due).unwrap();
        }
        let before = p.next_deadline();
        // Overload below the threshold still skips slots as before.
        let t = p.try_tick(before + 2 * HNS_PER_SEC).unwrap();
        assert_eq!(t.skipped, 60);
        // The machine slept for three hours: the injected clock is far past
        // the next slot. No tick, no state change, the gap is reported.
        let due = p.next_deadline();
        let woke = due + 3 * 3600 * HNS_PER_SEC;
        assert_eq!(
            p.try_tick(woke),
            Err(ClockJump {
                gap: 3 * 3600 * HNS_PER_SEC
            })
        );
        assert_eq!(p.next_deadline(), due);
        // Exactly at the threshold is still overload, one unit past is not.
        assert!(p.clone().try_tick(due + DISCONTINUITY_THRESHOLD).is_ok());
        assert!(p
            .clone()
            .try_tick(due + DISCONTINUITY_THRESHOLD + 1)
            .is_err());
    }

    #[test]
    fn resync_moves_forward_only() {
        let mut p = FramePacer::new(30, 0);
        p.on_tick(0);
        // A 7 s rebuild pause: resync, then ticking works without a jump.
        let now = 7 * HNS_PER_SEC + 5;
        assert_eq!(p.resync(now), 210);
        assert!(p.next_deadline() >= now);
        let t = p.try_tick(p.next_deadline()).unwrap();
        assert_eq!(t.skipped, 0);
        assert_eq!(t.slot, 211);
        // Resync to the past changes nothing.
        let d = p.next_deadline();
        assert_eq!(p.resync(0), 0);
        assert_eq!(p.next_deadline(), d);
    }

    #[test]
    fn early_tick_still_advances_one_slot() {
        let mut p = FramePacer::new(60, 0);
        let t = p.on_tick(-5);
        assert_eq!(t.slot, 0);
        let t = p.on_tick(0);
        assert_eq!(t.slot, 1);
    }

    #[test]
    fn decisions() {
        assert_eq!(decide(0, false), SlotAction::Wait);
        assert_eq!(decide(0, true), SlotAction::Duplicate);
        assert_eq!(decide(1, false), SlotAction::EncodeNew { dropped: 0 });
        assert_eq!(decide(3, true), SlotAction::EncodeNew { dropped: 2 });
    }
}
