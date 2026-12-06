//! Every frame slot that has no frame of its own in the file is declared.
//!
//! The video is paced at a constant frame rate: slot `n` is at
//! `n * 10^7 / fps` (see `pacing`), and each slot gets a frame. A slot
//! whose screen did not change gets the previous frame again, so an idle
//! desktop leaves no hole. A slot can still end up without a frame of its
//! own:
//!
//! - the capture loop did not get to it: it woke late (a busy or throttled
//!   CPU, a slow conversion or encode call), a call blocked, the graphics
//!   device was rebuilt;
//! - the encoder took the frame but never returned it: an asynchronous
//!   hardware encoder that does not ask for input in time has its oldest
//!   queued frame dropped, and an encoder may skip a frame under rate
//!   control; output that cannot be written (before the first keyframe, a
//!   timestamp that does not increase) is dropped as well;
//! - the disk could not keep up and whole GOPs were dropped
//!   (`gate::VideoThrottle`).
//!
//! In the file the previous frame is then shown for longer. That is a hole
//! all the same, and it is declared: [`VideoHoles`] watches the slots of
//! the frames that reach the segmenter, and every time one or more slots
//! were passed over it returns a [`Hole`] for a `video_gap` event, however
//! short. The contract is that every gap is declared, never hidden.
//!
//! Which of the three it was is worked out from what was handed to the
//! encoder ([`VideoHoles::submitted`]) and from the back-pressure policy:
//! a hole that ends with the keyframe that resumed video after the disk
//! caught up is `writer_backpressure`; one whose slots were all handed to
//! the encoder is `encoder_dropped`; anything else is `capture_stalled`.

use segcap_core::model::{Hns, HNS_PER_SEC};
use std::collections::VecDeque;

/// Why slots have no frame of their own. The `cause` of a `video_gap`
/// session event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GapCause {
    /// The capture loop produced no frame for these slots: it was late or
    /// blocked.
    CaptureStalled,
    /// Frames for these slots were handed to the encoder and did not come
    /// out of it in a form that could be written.
    EncoderDropped,
    /// The disk could not keep up; whole GOPs were dropped.
    WriterBackpressure,
}

impl GapCause {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CaptureStalled => "capture_stalled",
            Self::EncoderDropped => "encoder_dropped",
            Self::WriterBackpressure => "writer_backpressure",
        }
    }
}

/// One stretch of slots without a frame of their own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hole {
    /// Time of the first slot without a frame: the end of the last frame
    /// before the hole, at its nominal duration.
    pub start: Hns,
    /// Up to the frame that ends the hole.
    pub duration: Hns,
    /// Slots without a frame.
    pub dropped_frames: u32,
    pub cause: GapCause,
}

/// Most submitted slots remembered while their output is outstanding. An
/// encoder holds a few frames; this only bounds memory if one swallows
/// everything.
const MAX_OUTSTANDING: usize = 4096;

/// Finds the slots that have no frame of their own. See the module
/// documentation.
#[derive(Debug, Clone)]
pub struct VideoHoles {
    fps: u32,
    /// The slot the next delivered frame is expected for.
    expected: u64,
    /// Slot of the last frame that reached the segmenter.
    last: Option<u64>,
    /// Slots handed to the encoder whose frame has not been delivered or
    /// passed over yet, oldest first.
    submitted: VecDeque<u64>,
}

impl VideoHoles {
    /// `first_slot`: the first slot the capture loop paces, the one the
    /// session's first frame is expected for.
    pub fn new(fps: u32, first_slot: u64) -> Self {
        assert!(fps > 0);
        Self {
            fps,
            expected: first_slot,
            last: None,
            submitted: VecDeque::new(),
        }
    }

    fn slot_time(&self, n: u64) -> Hns {
        ((n as i128 * HNS_PER_SEC as i128) / self.fps as i128) as Hns
    }

    /// The slot whose time is nearest to `pts`. Slot times are exact, so
    /// this is the slot a frame was stamped with; an encoder that keeps
    /// its own times is rounded to the nearest slot.
    pub fn slot_of(&self, pts: Hns) -> u64 {
        let t = pts.max(0) as i128;
        let fps = self.fps as i128;
        ((t * fps + HNS_PER_SEC as i128 / 2) / HNS_PER_SEC as i128) as u64
    }

    /// A frame for `slot` was handed to the encoder.
    pub fn submitted(&mut self, slot: u64) {
        if self.submitted.back().is_some_and(|&s| s >= slot) {
            return;
        }
        if self.submitted.len() >= MAX_OUTSTANDING {
            self.submitted.pop_front();
        }
        self.submitted.push_back(slot);
    }

    /// A frame stamped `pts` reached the segmenter. `after_backpressure`:
    /// it is the keyframe that resumed video after frames were dropped
    /// for the disk. Returns the hole in front of it, if there is one.
    pub fn delivered(&mut self, pts: Hns, after_backpressure: bool) -> Option<Hole> {
        let slot = self.slot_of(pts);
        if self.last.is_some_and(|last| slot <= last) {
            // Never written: the segmenter refuses a time that does not
            // increase, and the caller drops it before.
            return None;
        }
        let expected = self.expected;
        let hole = (slot > expected).then(|| {
            let missing = slot - expected;
            let handed_over = self
                .submitted
                .iter()
                .filter(|&&s| s >= expected && s < slot)
                .count() as u64;
            let cause = if after_backpressure {
                GapCause::WriterBackpressure
            } else if handed_over == missing {
                GapCause::EncoderDropped
            } else {
                GapCause::CaptureStalled
            };
            let start = self.slot_time(expected);
            Hole {
                start,
                duration: self.slot_time(slot) - start,
                dropped_frames: missing.min(u32::MAX as u64) as u32,
                cause,
            }
        });
        while self.submitted.front().is_some_and(|&s| s <= slot) {
            self.submitted.pop_front();
        }
        self.last = Some(slot);
        self.expected = slot + 1;
        hole
    }
}

/// Most declarations waiting for room in the channel to the segmenter.
pub const MAX_UNSENT: usize = 1024;

/// Declarations on their way to the segmenter.
///
/// The channel to the segmenter is bounded and the capture loop never
/// waits on it for a frame. A hole is found right after the frame that
/// ends it was queued, and that frame may have taken the last place: the
/// declaration then waits here and goes with the next chance, instead of
/// being dropped. Only if [`MAX_UNSENT`] wait (the segmenter accepts
/// nothing at all) is the oldest given up, and counted.
#[derive(Debug)]
pub struct Outbox<T> {
    queue: VecDeque<T>,
    lost: u64,
}

impl<T> Default for Outbox<T> {
    fn default() -> Self {
        Self {
            queue: VecDeque::new(),
            lost: 0,
        }
    }
}

impl<T> Outbox<T> {
    pub fn push(&mut self, msg: T) {
        if self.queue.len() >= MAX_UNSENT {
            self.queue.pop_front();
            self.lost += 1;
        }
        self.queue.push_back(msg);
    }

    /// Hands the waiting messages to `offer` in order. `offer` gives a
    /// message back when there is no room; it and everything after it
    /// wait for the next call.
    pub fn flush(&mut self, mut offer: impl FnMut(T) -> Option<T>) {
        while let Some(msg) = self.queue.pop_front() {
            if let Some(back) = offer(msg) {
                self.queue.push_front(back);
                return;
            }
        }
    }

    pub fn len(&self) -> usize {
        self.queue.len()
    }

    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    /// Messages given up because too many waited.
    pub fn lost(&self) -> u64 {
        self.lost
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FPS: u32 = 60;

    fn at(n: u64) -> Hns {
        ((n as i128 * HNS_PER_SEC as i128) / FPS as i128) as Hns
    }

    #[test]
    fn contiguous_frames_leave_no_hole() {
        let mut h = VideoHoles::new(FPS, 0);
        for n in 0..600 {
            h.submitted(n);
            assert_eq!(h.delivered(at(n), false), None, "slot {n}");
        }
    }

    #[test]
    fn a_single_skipped_slot_is_a_hole() {
        let mut h = VideoHoles::new(FPS, 0);
        for n in [0, 1, 2] {
            h.submitted(n);
            assert_eq!(h.delivered(at(n), false), None);
        }
        // The loop woke late and went straight to slot 4.
        h.submitted(4);
        let hole = h.delivered(at(4), false).unwrap();
        assert_eq!(
            hole,
            Hole {
                start: at(3),
                duration: at(4) - at(3),
                dropped_frames: 1,
                cause: GapCause::CaptureStalled,
            }
        );
        h.submitted(5);
        assert_eq!(h.delivered(at(5), false), None);
    }

    #[test]
    fn frames_the_encoder_swallowed_are_its_hole() {
        let mut h = VideoHoles::new(FPS, 0);
        for n in 0..12 {
            h.submitted(n);
        }
        for n in [0, 1, 2, 3] {
            assert_eq!(h.delivered(at(n), false), None);
        }
        // 4, 5 and 6 went in and never came out.
        let hole = h.delivered(at(7), false).unwrap();
        assert_eq!(hole.cause, GapCause::EncoderDropped);
        assert_eq!(hole.dropped_frames, 3);
        assert_eq!((hole.start, hole.duration), (at(4), at(7) - at(4)));
        assert_eq!(h.delivered(at(8), false), None);
        assert_eq!(h.delivered(at(9), false), None);
        let hole = h.delivered(at(11), false).unwrap();
        assert_eq!(
            (hole.dropped_frames, hole.cause),
            (1, GapCause::EncoderDropped)
        );
        // 12 and 13 never reached the encoder.
        h.submitted(14);
        let hole = h.delivered(at(14), false).unwrap();
        assert_eq!(
            (hole.dropped_frames, hole.cause),
            (2, GapCause::CaptureStalled)
        );
        // A hole that mixes a skipped slot and a swallowed frame is the
        // loop's: not every slot reached the encoder.
        for n in [15, 17, 18] {
            h.submitted(n);
        }
        let hole = h.delivered(at(18), false).unwrap();
        assert_eq!(
            (hole.dropped_frames, hole.cause),
            (3, GapCause::CaptureStalled)
        );
    }

    #[test]
    fn the_keyframe_after_dropped_gops_names_the_disk() {
        let mut h = VideoHoles::new(FPS, 0);
        for n in 0..200 {
            h.submitted(n);
        }
        assert_eq!(h.delivered(at(0), false), None);
        let hole = h.delivered(at(120), true).unwrap();
        assert_eq!(hole.cause, GapCause::WriterBackpressure);
        assert_eq!(hole.dropped_frames, 119);
        assert_eq!(hole.start + hole.duration, at(120));
    }

    #[test]
    fn a_late_first_frame_leaves_a_hole_at_the_start() {
        let mut h = VideoHoles::new(FPS, 3);
        h.submitted(5);
        let hole = h.delivered(at(5), false).unwrap();
        assert_eq!(hole.start, at(3));
        assert_eq!(hole.dropped_frames, 2);
        // On time from the first slot: nothing.
        let mut h = VideoHoles::new(FPS, 3);
        h.submitted(3);
        assert_eq!(h.delivered(at(3), false), None);
    }

    #[test]
    fn times_that_do_not_increase_change_nothing() {
        let mut h = VideoHoles::new(FPS, 0);
        assert_eq!(h.delivered(at(0), false), None);
        assert_eq!(h.delivered(at(1), false), None);
        assert_eq!(h.delivered(at(1), false), None);
        assert_eq!(h.delivered(at(0), false), None);
        assert_eq!(h.delivered(at(2), false), None);
    }

    #[test]
    fn encoder_times_are_rounded_to_their_slot() {
        let h = VideoHoles::new(FPS, 0);
        for n in [0u64, 1, 59, 60, 61, 3600, 216_000] {
            assert_eq!(h.slot_of(at(n)), n);
            assert_eq!(h.slot_of(at(n) + 1), n);
            assert_eq!(h.slot_of(at(n) - 1), n);
        }
        let h = VideoHoles::new(30, 0);
        assert_eq!(h.slot_of(333_333), 1);
        assert_eq!(h.slot_of(666_666), 2);
        assert_eq!(h.slot_of(HNS_PER_SEC), 30);
    }

    #[test]
    fn a_declaration_waits_for_room_and_keeps_its_order() {
        let mut out = Outbox::default();
        out.push(1);
        out.push(2);
        out.push(3);
        // Room for one.
        let mut room = 1;
        let mut sent = Vec::new();
        let offer = |m: i32, room: &mut i32, sent: &mut Vec<i32>| {
            if *room == 0 {
                return Some(m);
            }
            *room -= 1;
            sent.push(m);
            None
        };
        out.flush(|m| offer(m, &mut room, &mut sent));
        assert_eq!(sent, vec![1]);
        assert_eq!(out.len(), 2);
        room = 5;
        out.push(4);
        out.flush(|m| offer(m, &mut room, &mut sent));
        assert_eq!(sent, vec![1, 2, 3, 4]);
        assert!(out.is_empty());
        assert_eq!(out.lost(), 0);
        // Bounded when nothing is ever accepted.
        for k in 0..(MAX_UNSENT + 3) {
            out.push(k as i32);
        }
        assert_eq!(out.len(), MAX_UNSENT);
        assert_eq!(out.lost(), 3);
    }

    #[test]
    fn what_the_encoder_holds_is_bounded() {
        let mut h = VideoHoles::new(FPS, 0);
        for n in 0..(MAX_OUTSTANDING as u64 * 3) {
            h.submitted(n);
        }
        assert_eq!(h.submitted.len(), MAX_OUTSTANDING);
        // Submitting the same or an older slot again is ignored.
        h.submitted(5);
        assert_eq!(h.submitted.len(), MAX_OUTSTANDING);
    }
}
