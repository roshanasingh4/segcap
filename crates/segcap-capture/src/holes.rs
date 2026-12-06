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
//!
//! [`HoleDeclarations`] is what the video thread does with a frame that
//! comes out of the encoder: it hands it to the segmenter through the
//! back-pressure policy and declares the hole in front of it. Every hole
//! is an input event of its own (that is what readers and exports use).
//! The journal gets a summary per cause instead ([`GapSummary`]), at most
//! once a minute and at the end of the session, so a machine that misses
//! slots all the time does not also write a journal row for each one.

use crate::gate::{Delivery, MessageSink, SampleSink, SinkMsg, VideoThrottle};
use anyhow::Result;
use segcap_core::media::EncodedSample;
use segcap_core::model::{Hns, InputEvent, InputEventKind, HNS_PER_SEC};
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
    /// Every cause, in the order summaries are written.
    pub const ALL: [GapCause; 3] = [
        Self::CaptureStalled,
        Self::EncoderDropped,
        Self::WriterBackpressure,
    ];

    fn index(self) -> usize {
        match self {
            Self::CaptureStalled => 0,
            Self::EncoderDropped => 1,
            Self::WriterBackpressure => 2,
        }
    }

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

    /// The oldest waiting message.
    pub fn pop(&mut self) -> Option<T> {
        self.queue.pop_front()
    }

    /// Gives up everything that waits; returns how many that was.
    pub fn clear(&mut self) -> usize {
        let n = self.queue.len();
        self.queue.clear();
        n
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

/// The journal gets a `video_gaps` summary per cause at most this often
/// (session time), and once more when the session ends.
pub const GAP_SUMMARY_EVERY: Hns = 60 * HNS_PER_SEC;

/// The session event kind of a summary.
pub const GAP_SUMMARY_KIND: &str = "video_gaps";

/// The holes of one cause since the last summary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct GapTally {
    holes: u64,
    dropped_frames: u64,
    duration: Hns,
    longest: Hns,
    first_start: Hns,
    last_end: Hns,
}

/// Coalesces the holes for the journal: one `video_gaps` session event per
/// cause and window, the window opening with the first hole after the last
/// summary and closing a minute (session time) later or when the session
/// ends. The input events still declare every hole on its own.
#[derive(Debug, Default)]
pub struct GapSummary {
    tallies: [Option<GapTally>; 3],
    /// When the open window began: the session time the first hole in it
    /// was found at.
    since: Option<Hns>,
}

impl GapSummary {
    /// A hole was declared at session time `now`.
    pub fn add(&mut self, hole: &Hole, now: Hns) {
        self.since.get_or_insert(now);
        let end = hole.start + hole.duration;
        let t = self.tallies[hole.cause.index()].get_or_insert(GapTally {
            holes: 0,
            dropped_frames: 0,
            duration: 0,
            longest: 0,
            first_start: hole.start,
            last_end: end,
        });
        t.holes += 1;
        t.dropped_frames += u64::from(hole.dropped_frames);
        t.duration += hole.duration;
        t.longest = t.longest.max(hole.duration);
        t.first_start = t.first_start.min(hole.start);
        t.last_end = t.last_end.max(end);
    }

    /// The summaries to write at session time `now`: none until the open
    /// window is [`GAP_SUMMARY_EVERY`] old.
    pub fn due(&mut self, now: Hns) -> Vec<SinkMsg> {
        match self.since {
            Some(since) if now - since >= GAP_SUMMARY_EVERY => self.take(),
            _ => Vec::new(),
        }
    }

    /// The summaries of the open window, whatever its age (the end of the
    /// session).
    pub fn take(&mut self) -> Vec<SinkMsg> {
        self.since = None;
        GapCause::ALL
            .iter()
            .filter_map(|&cause| {
                let t = self.tallies[cause.index()].take()?;
                Some(SinkMsg::Notice {
                    kind: GAP_SUMMARY_KIND,
                    detail: serde_json::json!({
                        "cause": cause.as_str(),
                        "holes": t.holes,
                        "dropped_frames": t.dropped_frames,
                        "duration_hns": t.duration,
                        "longest_hns": t.longest,
                        "first_start_hns": t.first_start,
                        "last_end_hns": t.last_end,
                    }),
                })
            })
            .collect()
    }
}

/// The input event that declares `hole`, stamped at the frame that ends
/// it so the stream stays in time order.
pub fn gap_event(hole: &Hole) -> InputEvent {
    InputEvent {
        t_hns: hole.start + hole.duration,
        kind: InputEventKind::VideoGap {
            start_hns: hole.start,
            duration_hns: hole.duration,
            dropped_frames: hole.dropped_frames,
        },
    }
}

/// Finds the holes in the video a session writes and declares them: a
/// `video_gap` input event for each, a [`GapSummary`] for the journal.
/// Declarations that find the channel full wait in an [`Outbox`].
#[derive(Debug)]
pub struct HoleDeclarations {
    holes: VideoHoles,
    unsent: Outbox<SinkMsg>,
    summary: GapSummary,
    /// `unsent.lost()` already reported by `take_lost`.
    lost_reported: u64,
}

impl HoleDeclarations {
    /// See [`VideoHoles::new`].
    pub fn new(fps: u32, first_slot: u64) -> Self {
        Self {
            holes: VideoHoles::new(fps, first_slot),
            unsent: Outbox::default(),
            summary: GapSummary::default(),
            lost_reported: 0,
        }
    }

    /// A frame for `slot` was handed to the encoder.
    pub fn submitted(&mut self, slot: u64) {
        self.holes.submitted(slot);
    }

    /// Hand a frame that came out of the encoder to the segmenter through
    /// `throttle` (never waiting), and declare the hole in front of it if
    /// it was written. `now` is the session clock. Returns what became of
    /// the frame and the hole declared.
    pub fn deliver<S: SampleSink + MessageSink>(
        &mut self,
        throttle: &mut VideoThrottle,
        sink: &mut S,
        sample: EncodedSample,
        now: Hns,
    ) -> Result<(Delivery, Option<Hole>)> {
        // What waits goes first, so the declarations keep their order.
        self.send(sink);
        let pts = sample.pts;
        let delivery = throttle.deliver(sink, sample, now)?;
        let hole = match delivery {
            Delivery::Sent => self.holes.delivered(pts, false),
            // The hole runs from the last frame written to this keyframe;
            // it is measured on the slots, like every other one.
            Delivery::Resumed(_) => self.holes.delivered(pts, true),
            Delivery::Dropped => None,
        };
        if let Some(h) = &hole {
            self.unsent.push(SinkMsg::Event(gap_event(h)));
            self.summary.add(h, now);
        }
        for notice in self.summary.due(now) {
            self.unsent.push(notice);
        }
        self.send(sink);
        Ok((delivery, hole))
    }

    /// Queue the waiting declarations as far as the sink has room, without
    /// waiting.
    pub fn send(&mut self, sink: &mut impl MessageSink) {
        self.unsent.flush(|m| sink.queue(m));
    }

    /// Declarations given up since the last call because too many waited.
    pub fn take_lost(&mut self) -> u64 {
        let lost = self.unsent.lost() - self.lost_reported;
        self.lost_reported = self.unsent.lost();
        lost
    }

    /// Declarations waiting for room.
    pub fn waiting(&self) -> usize {
        self.unsent.len()
    }

    /// The end of the session: the last summaries join what waits, and
    /// everything is handed to `send` in order. `send` may wait a little
    /// and says whether the message was taken; after the first one that
    /// was not, nothing more is tried (the segmenter is stuck or gone) and
    /// the rest is given up. Returns how many were given up, including
    /// the one that failed.
    pub fn finish(&mut self, mut send: impl FnMut(SinkMsg) -> bool) -> u64 {
        for notice in self.summary.take() {
            self.unsent.push(notice);
        }
        while let Some(m) = self.unsent.pop() {
            if !send(m) {
                return 1 + self.unsent.clear() as u64;
            }
        }
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gate::Offer;
    use segcap_core::media::TrackKind;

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

    /// The channel to the segmenter. `full`: takes nothing;
    /// `no_messages`: takes samples, but the declarations find no room.
    #[derive(Default)]
    struct Sink {
        msgs: Vec<SinkMsg>,
        full: bool,
        no_messages: bool,
    }

    impl SampleSink for Sink {
        fn offer(&mut self, sample: EncodedSample) -> Offer {
            if self.full {
                return Offer::Full(sample);
            }
            self.msgs.push(SinkMsg::Sample(sample));
            Offer::Accepted
        }

        fn has_room(&self) -> bool {
            !self.full
        }
    }

    impl MessageSink for Sink {
        fn queue(&mut self, msg: SinkMsg) -> Option<SinkMsg> {
            if self.full || self.no_messages {
                return Some(msg);
            }
            self.msgs.push(msg);
            None
        }
    }

    fn frame(n: u64) -> EncodedSample {
        EncodedSample {
            track: TrackKind::Video,
            pts: at(n),
            dts: at(n),
            duration: at(1),
            keyframe: n.is_multiple_of(FPS as u64),
            data: vec![0, 0, 0, 1, 0x41],
        }
    }

    fn notices(msgs: &[SinkMsg]) -> Vec<&serde_json::Value> {
        msgs.iter()
            .filter_map(|m| match m {
                SinkMsg::Notice { kind, detail } => {
                    assert_eq!(*kind, GAP_SUMMARY_KIND);
                    Some(detail)
                }
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_burst_of_holes_declares_each_and_summarises_them_for_the_journal() {
        // Ten minutes at 60 fps with every other slot missing: 18 000
        // holes, some the loop's, some the encoder's.
        let minutes = 10u64;
        let slots = minutes * 60 * FPS as u64;
        let mut d = HoleDeclarations::new(FPS, 0);
        let mut throttle = VideoThrottle::default();
        let mut sink = Sink::default();
        let mut expected = Vec::new();
        for n in (0..slots).step_by(2) {
            if n % 14 == 12 {
                // Slot n - 1 went into the encoder and never came out.
                d.submitted(n - 1);
            }
            d.submitted(n);
            let (delivery, hole) = d
                .deliver(&mut throttle, &mut sink, frame(n), at(n))
                .unwrap();
            assert_eq!(delivery, Delivery::Sent);
            if n > 0 {
                let cause = if n % 14 == 12 {
                    GapCause::EncoderDropped
                } else {
                    GapCause::CaptureStalled
                };
                let h = Hole {
                    start: at(n - 1),
                    duration: at(n) - at(n - 1),
                    dropped_frames: 1,
                    cause,
                };
                assert_eq!(hole, Some(h));
                expected.push(h);
            } else {
                assert_eq!(hole, None);
            }
        }
        // Every hole is an input event of its own, exactly once, in order.
        let events: Vec<InputEvent> = sink
            .msgs
            .iter()
            .filter_map(|m| match m {
                SinkMsg::Event(e) => Some(e.clone()),
                _ => None,
            })
            .collect();
        let want: Vec<InputEvent> = expected.iter().map(gap_event).collect();
        assert_eq!(events, want);
        assert_eq!(events.len() as u64, slots / 2 - 1);

        // The journal gets at most one summary per cause and minute.
        let before_end = notices(&sink.msgs).len();
        let msgs_before_end = sink.msgs.len();
        assert!(
            before_end <= (minutes as usize) * 2,
            "{before_end} summaries"
        );
        let dropped = d.finish(|m| {
            sink.msgs.push(m);
            true
        });
        assert_eq!(dropped, 0);
        assert_eq!(d.waiting(), 0);
        let all = notices(&sink.msgs);
        // The last window is written at the end.
        assert!(all.len() > before_end);
        assert!(
            all.len() <= (minutes as usize + 1) * 2,
            "{} summaries",
            all.len()
        );
        // Nothing is lost in the summaries: they add up to the holes.
        for cause in [GapCause::CaptureStalled, GapCause::EncoderDropped] {
            let of: Vec<&Hole> = expected.iter().filter(|h| h.cause == cause).collect();
            let sum = |key: &str| -> i64 {
                all.iter()
                    .filter(|n| n["cause"] == cause.as_str())
                    .map(|n| n[key].as_i64().unwrap())
                    .sum()
            };
            assert_eq!(sum("holes"), of.len() as i64);
            assert_eq!(sum("dropped_frames"), of.len() as i64);
            assert_eq!(
                sum("duration_hns"),
                of.iter().map(|h| h.duration).sum::<Hns>()
            );
        }
        // Summaries of one cause are at least a minute of session time
        // apart and cover the whole session.
        let stalled: Vec<_> = all
            .iter()
            .filter(|n| n["cause"] == "capture_stalled")
            .collect();
        assert_eq!(stalled[0]["first_start_hns"], at(1));
        assert_eq!(stalled.last().unwrap()["last_end_hns"], at(slots - 2));
        // When each was written during the session (the one at its end
        // aside): the session time of the hole declared just before it,
        // which is the frame that wrote it.
        let mut when = 0;
        let mut written = Vec::new();
        for m in &sink.msgs[..msgs_before_end] {
            match m {
                SinkMsg::Event(e) => when = e.t_hns,
                SinkMsg::Notice { detail, .. } if detail["cause"] == "capture_stalled" => {
                    written.push(when)
                }
                _ => {}
            }
        }
        assert!(written.len() >= 2, "{} summaries", written.len());
        for pair in written.windows(2) {
            assert!(
                pair[1] - pair[0] >= GAP_SUMMARY_EVERY,
                "summaries {} hns apart",
                pair[1] - pair[0]
            );
        }
    }

    #[test]
    fn summaries_wait_a_minute_and_the_rest_comes_at_the_end() {
        let mut d = HoleDeclarations::new(FPS, 0);
        let mut throttle = VideoThrottle::default();
        let mut sink = Sink::default();
        // One hole early on, then none for 59 s: no summary yet.
        for n in [0u64, 2] {
            d.submitted(n);
            d.deliver(&mut throttle, &mut sink, frame(n), at(n))
                .unwrap();
        }
        for n in 3..(59 * FPS as u64) {
            d.submitted(n);
            d.deliver(&mut throttle, &mut sink, frame(n), at(n))
                .unwrap();
        }
        assert!(notices(&sink.msgs).is_empty());
        // A minute after the hole, the next frame writes it.
        for n in (59 * FPS as u64)..(61 * FPS as u64) {
            d.submitted(n);
            d.deliver(&mut throttle, &mut sink, frame(n), at(n))
                .unwrap();
        }
        let n = notices(&sink.msgs);
        assert_eq!(n.len(), 1);
        assert_eq!(n[0]["cause"], "capture_stalled");
        assert_eq!(n[0]["holes"], 1);
        // A hole of five slots after that waits for the end of the session.
        let next = 61 * FPS as u64 + 5;
        d.submitted(next);
        d.deliver(&mut throttle, &mut sink, frame(next), at(next))
            .unwrap();
        assert_eq!(notices(&sink.msgs).len(), 1);
        assert_eq!(
            d.finish(|m| {
                sink.msgs.push(m);
                true
            }),
            0
        );
        let n = notices(&sink.msgs);
        assert_eq!(n.len(), 2);
        assert_eq!(n[1]["dropped_frames"], 5);
        // Nothing more to say at a second end.
        assert_eq!(d.finish(|_| unreachable!()), 0);
    }

    #[test]
    fn the_end_of_the_session_stops_at_the_first_send_that_fails() {
        let mut d = HoleDeclarations::new(FPS, 0);
        let mut throttle = VideoThrottle::default();
        let mut sink = Sink::default();
        d.deliver(&mut throttle, &mut sink, frame(0), at(0))
            .unwrap();
        // The channel fills up; frames are dropped, then a keyframe gets
        // through and its declaration has to wait.
        sink.full = true;
        for n in 1..10 {
            d.deliver(&mut throttle, &mut sink, frame(n), at(n))
                .unwrap();
        }
        sink.full = false;
        let (delivery, hole) = d
            .deliver(&mut throttle, &mut sink, frame(60), at(60))
            .unwrap();
        assert!(matches!(delivery, Delivery::Resumed(_)));
        assert_eq!(hole.unwrap().cause, GapCause::WriterBackpressure);
        // Sent at once: nothing waits.
        assert_eq!(d.waiting(), 0);
        // Now three holes find no room for their declarations.
        sink.no_messages = true;
        for n in [62u64, 64, 66] {
            let (delivery, hole) = d
                .deliver(&mut throttle, &mut sink, frame(n), at(n))
                .unwrap();
            assert_eq!(delivery, Delivery::Sent);
            assert!(hole.is_some());
        }
        assert_eq!(d.waiting(), 3);
        let mut tries = 0;
        let given_up = d.finish(|_| {
            tries += 1;
            false
        });
        // One wait, not one per message.
        assert_eq!(tries, 1);
        // The three events and the two summaries (writer_backpressure,
        // capture_stalled).
        assert_eq!(given_up, 5);
        assert_eq!(d.waiting(), 0);
    }
}
