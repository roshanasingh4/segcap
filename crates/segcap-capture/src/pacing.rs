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
//!   slot makes the frame before it last longer. Every skipped slot is a
//!   hole all the same and is declared with a `video_gap` event, however
//!   short (see `holes`). After a pause of more than two seconds the
//!   segmenter also starts a new segment.

use segcap_core::model::{Hns, HNS_PER_SEC};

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

    /// The next slot to be paced.
    pub fn next_slot(&self) -> u64 {
        self.next_slot
    }

    /// Session time at which the next slot is due.
    pub fn next_deadline(&self) -> Hns {
        self.slot_time(self.next_slot)
    }

    /// Restart pacing at the first slot at or after `now`, never moving
    /// backwards. For a pause the pipeline itself caused (a call that
    /// blocked, rebuilding the capture stack after device loss): the slots
    /// that passed meanwhile are not owed. Returns how many were passed
    /// over.
    pub fn resync(&mut self, now: Hns) -> u64 {
        let next = self.first_slot_at_or_after(now.max(0)).max(self.next_slot);
        let skipped = next - self.next_slot;
        self.next_slot = next;
        skipped
    }

    /// Replace `stale`, the tick taken last and not used, by the slot that
    /// is due at `now`. For a frame that was fetched by calls that
    /// blocked: it belongs to now. `skipped` of the result counts the
    /// slots given up by this call: `stale`'s own and those after it.
    pub fn retick(&mut self, stale: Tick, now: Hns) -> Tick {
        let mut tick = self.on_tick(now.max(stale.pts));
        tick.skipped += 1;
        tick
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

/// The shortest interval between two frames worth asking a capture source
/// for when recording at `fps`: half a frame period, at least 1 ms. A full
/// period would beat against the pacer's slots (two clocks of the same rate
/// and an arbitrary phase), repeating a frame whenever a delivery lands
/// just after a slot.
pub fn min_update_interval(fps: u32) -> Hns {
    (HNS_PER_SEC / fps.max(1) as i64 / 2).max(segcap_core::model::HNS_PER_MS)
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
    fn any_lateness_skips_slots_and_never_bursts() {
        // Whether a long pause ends the session is decided by `stall`, from
        // more than the clock; the pacer only ever skips.
        let mut p = FramePacer::new(30, 0);
        for _ in 0..90 {
            let due = p.next_deadline();
            p.on_tick(due);
        }
        let before = p.next_deadline();
        let t = p.on_tick(before + 2 * HNS_PER_SEC);
        assert_eq!(t.skipped, 60);
        let due = p.next_deadline();
        // Half a slot of slack: slot times are rounded down to HNS.
        let t = p.on_tick(due + 40 * HNS_PER_SEC + p.interval() / 2);
        assert_eq!(t.skipped, 40 * 30);
        assert_eq!(t.pts, p.slot_time(t.slot));
        // The next slot follows directly.
        assert_eq!(p.on_tick(p.next_deadline()).skipped, 0);
    }

    #[test]
    fn a_stale_tick_is_replaced_by_the_slot_due_now() {
        let mut p = FramePacer::new(30, 0);
        for _ in 0..30 {
            p.on_tick(p.next_deadline());
        }
        // Slot 30 is due; the calls that fetch its frame block for 8 s.
        let stale = p.on_tick(p.next_deadline());
        assert_eq!((stale.slot, stale.pts), (30, HNS_PER_SEC));
        let now = 9 * HNS_PER_SEC + p.interval() / 2;
        let fresh = p.retick(stale, now);
        assert_eq!(fresh.slot, 270);
        assert_eq!(fresh.pts, 9 * HNS_PER_SEC);
        assert!(fresh.pts <= now && now - fresh.pts < p.interval());
        // Slots 30 to 269 were given up.
        assert_eq!(fresh.skipped, 240);
        assert_eq!(fresh.duration, p.slot_time(271) - fresh.pts);
        // Pacing continues from there without a burst.
        assert_eq!(p.next_deadline(), p.slot_time(271));
        assert_eq!(p.on_tick(p.next_deadline()).skipped, 0);
        // A clock that reads before the stale tick still moves forward.
        let stale = p.on_tick(p.next_deadline());
        let fresh = p.retick(stale, 0);
        assert_eq!(fresh.slot, stale.slot + 1);
        assert_eq!(fresh.skipped, 1);
    }

    #[test]
    fn resync_moves_forward_only() {
        let mut p = FramePacer::new(30, 0);
        p.on_tick(0);
        // A 7 s rebuild pause: resync, then ticking works without a jump.
        let now = 7 * HNS_PER_SEC + 5;
        assert_eq!(p.resync(now), 210);
        assert!(p.next_deadline() >= now);
        let t = p.on_tick(p.next_deadline());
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
    fn source_interval_is_half_a_frame_period() {
        assert_eq!(min_update_interval(30), HNS_PER_SEC / 60);
        assert_eq!(min_update_interval(60), HNS_PER_SEC / 120);
        // Never below 1 ms, and a zero rate does not divide by zero.
        assert_eq!(min_update_interval(5000), 10_000);
        assert_eq!(min_update_interval(0), HNS_PER_SEC / 2);
        // Two deliveries fit in every slot.
        for fps in [15, 24, 30, 60] {
            let p = FramePacer::new(fps, 0);
            assert!(2 * min_update_interval(fps) <= p.interval());
        }
    }

    #[test]
    fn decisions() {
        assert_eq!(decide(0, false), SlotAction::Wait);
        assert_eq!(decide(0, true), SlotAction::Duplicate);
        assert_eq!(decide(1, false), SlotAction::EncodeNew { dropped: 0 });
        assert_eq!(decide(3, true), SlotAction::EncodeNew { dropped: 2 });
    }
}
