//! Keeps the audio track continuous and aligned with the session clock.
//!
//! WASAPI loopback delivers nothing while nothing is playing, and may report
//! discontinuities when the audio engine glitches. The muxer and players want
//! one gapless audio track starting at session time 0, so this tracks how
//! many output frames have been written and, for every packet (stamped with
//! its QPC capture time), decides how much silence to insert before it or how
//! much of it overlaps already-written audio and must be skipped. Timestamps
//! of the encoded audio are then derived purely from the written-frame count,
//! so they can never drift.
//!
//! Clock drift between the audio device and QPC (typically tens of ppm, so
//! a few milliseconds per minute) is corrected in steps rather than spread:
//! nothing happens until the error exceeds the tolerance (30 ms by default),
//! then the whole error is fixed at once by inserting silence or skipping
//! samples. A 30 ms step is roughly one video frame at 30 fps, below the
//! usual lip-sync detection threshold, and at realistic drift rates it
//! occurs every several minutes at most. Resampling to spread the
//! correction would hide even that, at the cost of a rate-adaptive
//! resampler; the step approach was chosen for simplicity and is the
//! documented behaviour.

use segcap_core::model::{Hns, HNS_PER_MS, HNS_PER_SEC};

#[derive(Debug, Clone)]
pub struct AudioTimeline {
    rate: u32,
    written: u64,
    /// Jitter below this is absorbed rather than corrected.
    tolerance_frames: u64,
}

/// The audio timeline would have to jump by `gap` to reach the requested
/// time; see [`AudioTimeline::try_fill_to`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Discontinuity {
    pub gap: Hns,
}

/// How to place a packet of `frames` frames on the timeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Placement {
    /// Silence frames to write before the packet.
    pub silence_before: u64,
    /// Frames to drop from the start of the packet (already covered).
    pub skip: u64,
}

impl AudioTimeline {
    /// Default jitter tolerance: 30 ms.
    pub const DEFAULT_TOLERANCE: Hns = 30 * HNS_PER_MS;

    pub fn new(rate: u32, tolerance: Hns) -> Self {
        assert!(rate > 0);
        Self {
            rate,
            written: 0,
            tolerance_frames: hns_to_frames(tolerance.max(0), rate),
        }
    }

    pub fn frames_written(&self) -> u64 {
        self.written
    }

    /// Session time of the next frame to be written.
    pub fn position(&self) -> Hns {
        frames_to_hns(self.written, self.rate)
    }

    /// Place a packet that was captured at session time `start` (`None` when
    /// the device flagged its timestamp as unreliable: then it is appended
    /// as is). Updates the written-frame count.
    pub fn place(&mut self, start: Option<Hns>, frames: u64) -> Placement {
        let mut p = Placement {
            silence_before: 0,
            skip: 0,
        };
        if let Some(start) = start {
            let start_frame = hns_to_frames(start.max(0), self.rate);
            if start_frame > self.written + self.tolerance_frames {
                p.silence_before = start_frame - self.written;
            } else if start_frame + self.tolerance_frames < self.written {
                p.skip = (self.written - start_frame).min(frames);
            }
        }
        self.written += p.silence_before + (frames - p.skip);
        p
    }

    /// How far session time `t` lies ahead of the timeline (negative when
    /// the timeline is already past it).
    pub fn gap_to(&self, t: Hns) -> Hns {
        t - self.position()
    }

    /// [`AudioTimeline::fill_to`], refusing gaps larger than `max_gap`: the
    /// timeline is left untouched and the gap is returned, so the caller
    /// never produces silence in proportion to a clock jump (hours of sleep
    /// would otherwise become hundreds of megabytes of PCM). A caller that
    /// wants to cross a large gap uses [`AudioTimeline::fill_toward`].
    pub fn try_fill_to(&mut self, t: Hns, max_gap: Hns) -> Result<u64, Discontinuity> {
        let gap = self.gap_to(t);
        if gap > max_gap {
            return Err(Discontinuity { gap });
        }
        Ok(self.fill_to(t))
    }

    /// [`AudioTimeline::place`], refusing a packet that starts more than
    /// `max_gap` ahead of the timeline (see [`AudioTimeline::try_fill_to`]).
    pub fn try_place(
        &mut self,
        start: Option<Hns>,
        frames: u64,
        max_gap: Hns,
    ) -> Result<Placement, Discontinuity> {
        if let Some(start) = start {
            let gap = self.gap_to(start);
            if gap > max_gap {
                return Err(Discontinuity { gap });
            }
        }
        Ok(self.place(start, frames))
    }

    /// Move the timeline towards session time `t` by at most `max_frames`
    /// of silence. Returns the frames to write (zero when the timeline is
    /// already there). Calling it repeatedly catches up with any backlog in
    /// bounded steps, so the caller can encode each step before producing
    /// the next and never holds more than one step of PCM.
    pub fn fill_toward(&mut self, t: Hns, max_frames: u64) -> u64 {
        let target = hns_to_frames(t.max(0), self.rate);
        let n = target.saturating_sub(self.written).min(max_frames);
        self.written += n;
        n
    }

    /// Whole frames the timeline still lacks to reach session time `t`
    /// (zero once it is there). Unlike [`AudioTimeline::gap_to`] this
    /// counts in frames: a timeline that holds every whole frame up to `t`
    /// is not behind it, although its position (rounded down to a frame)
    /// can lie a fraction of a frame before `t`.
    pub fn frames_short_of(&self, t: Hns) -> u64 {
        hns_to_frames(t.max(0), self.rate).saturating_sub(self.written)
    }

    /// Silence frames needed so the timeline reaches session time `t`
    /// (zero if it is already there). Updates the written-frame count.
    pub fn fill_to(&mut self, t: Hns) -> u64 {
        let target = hns_to_frames(t.max(0), self.rate);
        if target <= self.written {
            return 0;
        }
        let n = target - self.written;
        self.written = target;
        n
    }
}

pub fn hns_to_frames(t: Hns, rate: u32) -> u64 {
    ((t.max(0) as i128 * rate as i128) / HNS_PER_SEC as i128) as u64
}

pub fn frames_to_hns(frames: u64, rate: u32) -> Hns {
    ((frames as i128 * HNS_PER_SEC as i128) / rate as i128) as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    const R: u32 = 48_000;

    #[test]
    fn late_start_is_filled_with_silence() {
        let mut t = AudioTimeline::new(R, AudioTimeline::DEFAULT_TOLERANCE);
        // First packet captured 500 ms into the session.
        let p = t.place(Some(500 * HNS_PER_MS), 480);
        assert_eq!(p.silence_before, 24_000);
        assert_eq!(p.skip, 0);
        assert_eq!(t.frames_written(), 24_480);
    }

    #[test]
    fn jitter_is_absorbed() {
        let mut t = AudioTimeline::new(R, AudioTimeline::DEFAULT_TOLERANCE);
        t.place(Some(0), 480);
        // 10 ms later +/- 5 ms jitter: written as is.
        let p = t.place(Some(15 * HNS_PER_MS), 480);
        assert_eq!(
            p,
            Placement {
                silence_before: 0,
                skip: 0
            }
        );
        let p = t.place(Some(15 * HNS_PER_MS), 480);
        assert_eq!(
            p,
            Placement {
                silence_before: 0,
                skip: 0
            }
        );
        assert_eq!(t.frames_written(), 1440);
    }

    #[test]
    fn overlap_is_skipped() {
        let mut t = AudioTimeline::new(R, AudioTimeline::DEFAULT_TOLERANCE);
        assert_eq!(t.fill_to(HNS_PER_SEC), 48_000);
        // A packet stamped 900 ms with 200 ms of audio: first 100 ms overlap.
        let p = t.place(Some(900 * HNS_PER_MS), 9_600);
        assert_eq!(p.skip, 4_800);
        assert_eq!(t.frames_written(), 48_000 + 4_800);
        // Fully covered packet is skipped entirely.
        let p = t.place(Some(0), 480);
        assert_eq!(p.skip, 480);
        assert_eq!(t.frames_written(), 52_800);
    }

    #[test]
    fn untimed_packets_append() {
        let mut t = AudioTimeline::new(R, AudioTimeline::DEFAULT_TOLERANCE);
        let p = t.place(None, 100);
        assert_eq!(
            p,
            Placement {
                silence_before: 0,
                skip: 0
            }
        );
        assert_eq!(t.frames_written(), 100);
    }

    #[test]
    fn fill_to_is_idempotent_and_never_rewinds() {
        let mut t = AudioTimeline::new(R, AudioTimeline::DEFAULT_TOLERANCE);
        assert_eq!(t.fill_to(10 * HNS_PER_MS), 480);
        assert_eq!(t.fill_to(10 * HNS_PER_MS), 0);
        assert_eq!(t.fill_to(5 * HNS_PER_MS), 0);
        assert_eq!(t.position(), 10 * HNS_PER_MS);
    }

    #[test]
    fn clock_jump_is_refused_without_allocating() {
        use crate::stop::DISCONTINUITY_THRESHOLD as MAX;
        let mut t = AudioTimeline::new(R, AudioTimeline::DEFAULT_TOLERANCE);
        assert_eq!(t.try_fill_to(HNS_PER_SEC, MAX), Ok(48_000));
        // Ordinary idle silence, up to and including the threshold, fills.
        assert_eq!(t.try_fill_to(HNS_PER_SEC + MAX, MAX), Ok(5 * 48_000));
        let before = t.frames_written();
        // The injected clock jumps eight hours (resume from sleep): refused,
        // and the timeline did not move.
        let jump = t.position() + 8 * 3600 * HNS_PER_SEC;
        assert_eq!(
            t.try_fill_to(jump, MAX),
            Err(Discontinuity {
                gap: 8 * 3600 * HNS_PER_SEC
            })
        );
        assert_eq!(t.frames_written(), before);
        // Same for a packet stamped after the jump.
        assert!(t.try_place(Some(jump), 480, MAX).is_err());
        assert_eq!(t.frames_written(), before);
        // A packet at the current position, an untimed one and one in the
        // past are unaffected.
        assert!(t.try_place(Some(t.position()), 480, MAX).is_ok());
        assert!(t.try_place(None, 480, MAX).is_ok());
        assert_eq!(t.try_place(Some(0), 480, MAX).unwrap().skip, 480);
        assert_eq!(t.gap_to(t.position() + 7), 7);
    }

    #[test]
    fn a_backlog_is_filled_in_bounded_steps() {
        // An endpoint reopen blocked the loop for 23.5 s.
        let mut t = AudioTimeline::new(R, AudioTimeline::DEFAULT_TOLERANCE);
        assert_eq!(t.fill_to(HNS_PER_SEC), 48_000);
        let target = t.position() + 23 * HNS_PER_SEC + HNS_PER_SEC / 2;
        let step = 48_000;
        let mut steps = Vec::new();
        loop {
            let n = t.fill_toward(target, step);
            if n == 0 {
                break;
            }
            assert!(n <= step);
            steps.push(n);
        }
        // 23 whole seconds and the half, never more than one step at once.
        assert_eq!(steps.len(), 24);
        assert_eq!(steps.iter().sum::<u64>(), 23 * 48_000 + 24_000);
        assert_eq!(t.position(), target);
        // Already there, or a target in the past: nothing, and no rewind.
        assert_eq!(t.fill_toward(target, step), 0);
        assert_eq!(t.fill_toward(0, step), 0);
        assert_eq!(t.position(), target);
        // A packet stamped far ahead of a lagging timeline is refused (the
        // caller drops it and keeps filling); one within a step is placed.
        let far = t.position() + 3 * HNS_PER_SEC;
        assert!(t.try_place(Some(far), 480, HNS_PER_SEC).is_err());
        assert_eq!(t.fill_toward(far, step), step);
        assert_eq!(t.fill_toward(far, step), step);
        let p = t.try_place(Some(far), 480, HNS_PER_SEC).unwrap();
        assert_eq!(p.silence_before, 48_000);
        // Hours of backlog cost one step per call, whatever the distance.
        assert_eq!(t.fill_toward(i64::MAX, step), step);
    }

    #[test]
    fn a_timeline_filled_up_to_a_time_is_not_behind_it() {
        // The audio loop fills silence up to the clock and then asks
        // whether it is still behind. Its position is rounded down to a
        // whole frame, so it usually lies a fraction of a frame before
        // the clock: that is not "behind".
        let mut t = AudioTimeline::new(R, AudioTimeline::DEFAULT_TOLERANCE);
        let (mut fractional, mut widest) = (0, 0);
        for k in 1..2000i64 {
            // Clock readings 10 ms apart plus some jitter, in HNS.
            let now = k * 100_003 + (k * 37) % 1_000;
            t.fill_toward(now, 48_000);
            assert_eq!(t.frames_short_of(now), 0, "at {now}");
            if t.gap_to(now) > 0 {
                fractional += 1;
            }
            widest = widest.max(t.gap_to(now));
        }
        // The position read in HNS is indeed short of the clock most of
        // the time, by less than a frame; that is what made a filled
        // timeline look behind.
        assert!(fractional > 1000, "{fractional}");
        assert!(widest <= frames_to_hns(1, R) + 1, "{widest}");
        // A timeline that really is behind says by how many frames.
        let ahead = t.position() + 3 * HNS_PER_SEC;
        assert_eq!(t.fill_toward(ahead, 48_000), 48_000);
        assert_eq!(t.frames_short_of(ahead), 2 * 48_000);
        assert_eq!(t.frames_short_of(0), 0);
    }

    #[test]
    fn frame_time_roundtrip() {
        assert_eq!(frames_to_hns(48_000, R), HNS_PER_SEC);
        assert_eq!(hns_to_frames(HNS_PER_SEC, R), 48_000);
        assert_eq!(frames_to_hns(1024, R), 213_333);
    }
}
