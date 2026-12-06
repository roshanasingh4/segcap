//! Irregular frame arrival, a late and blocked capture loop, an encoder
//! that drops queued frames and a disk that stalls, all through the real
//! pacer, hole finder, back-pressure policy and segmenter: every slot that
//! has no frame of its own in the segment files must be declared with a
//! `video_gap` event, and nothing else may be.
//!
//! The capture loop itself needs Windows; this drives the same decisions
//! the video thread makes for every slot (`pacing`, `holes`, `gate`) with
//! a simulated capture source, encoder and segmenter thread.

use segcap_capture::gate::{Delivery, Offer, SampleSink, VideoThrottle};
use segcap_capture::holes::{GapCause, Hole, Outbox, VideoHoles};
use segcap_capture::pacing::{decide, keyframe_due, FramePacer, SlotAction};
use segcap_core::fmp4::{probe_detailed, VIDEO_TIMESCALE};
use segcap_core::journal::{Journal, JOURNAL_FILE_NAME};
use segcap_core::media::{EncodedSample, TrackKind, VideoTrackConfig};
use segcap_core::model::{
    Hns, InputEvent, InputEventKind, SessionId, SessionMeta, VideoCodec, HNS_PER_SEC,
};
use segcap_core::segmenter::{Segmenter, SegmenterConfig, MAX_VIDEO_HOLD, TRAILING_EVENTS_KIND};
use std::collections::{BTreeSet, VecDeque};

const FPS: u32 = 60;
const SEC: Hns = HNS_PER_SEC;

/// Deterministic pseudo-random numbers (xorshift64*).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

enum Msg {
    Sample(EncodedSample),
    Event(InputEvent),
}

/// The bounded channel to the segmenter thread.
struct Channel {
    queue: VecDeque<Msg>,
    capacity: usize,
}

impl Channel {
    fn try_send(&mut self, msg: Msg) -> Option<Msg> {
        if self.queue.len() >= self.capacity {
            return Some(msg);
        }
        self.queue.push_back(msg);
        None
    }

    /// The segmenter thread takes up to `n` messages.
    fn drain(&mut self, n: usize, seg: &mut Segmenter) {
        for _ in 0..n {
            match self.queue.pop_front() {
                Some(Msg::Sample(s)) => {
                    seg.push(s).unwrap();
                }
                Some(Msg::Event(e)) => seg.push_event(e).unwrap(),
                None => return,
            }
        }
    }
}

impl SampleSink for Channel {
    fn offer(&mut self, sample: EncodedSample) -> Offer {
        match self.try_send(Msg::Sample(sample)) {
            None => Offer::Accepted,
            Some(Msg::Sample(s)) => Offer::Full(s),
            Some(Msg::Event(_)) => unreachable!(),
        }
    }

    fn has_room(&self) -> bool {
        self.queue.len() <= self.capacity / 2
    }
}

struct Queued {
    pts: Hns,
    force: bool,
}

/// An asynchronous hardware encoder as `encoder.rs` drives it: at most
/// three frames wait for the encoder to ask for input, and when a fourth
/// comes the oldest is dropped (a keyframe request moves on to the next
/// frame). The encoder asks for input irregularly, takes a frame or two
/// of latency, and very rarely skips a frame on its own.
struct Encoder {
    pending: VecDeque<Queued>,
    inside: VecDeque<(u64, Hns, bool)>,
}

const MAX_PENDING: usize = 3;

impl Encoder {
    fn encode(&mut self, pts: Hns, force: bool, it: u64, rng: &mut Rng) -> Vec<(Hns, bool)> {
        if self.pending.len() >= MAX_PENDING {
            if let Some(old) = self.pending.pop_front() {
                if old.force {
                    if let Some(next) = self.pending.front_mut() {
                        next.force = true;
                    }
                }
            }
        }
        self.pending.push_back(Queued { pts, force });
        // Input requests: usually one per slot, sometimes none for a
        // while, sometimes two.
        let credits = match rng.below(20) {
            0..=2 => 0,
            3..=17 => 1,
            _ => 2,
        };
        for _ in 0..credits {
            let Some(q) = self.pending.pop_front() else {
                break;
            };
            // Rate control skips a frame now and then, never a keyframe.
            if !q.force && rng.below(400) == 0 {
                continue;
            }
            let latency = rng.below(3);
            self.inside.push_back((it + latency, q.pts, q.force));
        }
        self.collect(it)
    }

    fn collect(&mut self, it: u64) -> Vec<(Hns, bool)> {
        let mut out = Vec::new();
        while self
            .inside
            .front()
            .is_some_and(|&(ready, _, _)| ready <= it)
        {
            let (_, pts, key) = self.inside.pop_front().unwrap();
            out.push((pts, key));
        }
        out
    }

    fn drain(&mut self) -> Vec<(Hns, bool)> {
        while let Some(q) = self.pending.pop_front() {
            self.inside.push_back((0, q.pts, q.force));
        }
        self.collect(u64::MAX)
    }
}

/// What the video thread keeps per session, minus the hardware.
struct Loop {
    holes: VideoHoles,
    throttle: VideoThrottle,
    unsent: Outbox<Msg>,
    last_pts: Option<Hns>,
    started: bool,
    declared: Vec<Hole>,
}

impl Loop {
    fn send_declarations(&mut self, chan: &mut Channel) {
        self.unsent.flush(|m| chan.try_send(m));
    }

    fn declare(&mut self, hole: Hole, chan: &mut Channel) {
        self.declared.push(hole);
        self.unsent.push(Msg::Event(InputEvent {
            t_hns: hole.start + hole.duration,
            kind: InputEventKind::VideoGap {
                start_hns: hole.start,
                duration_hns: hole.duration,
                dropped_frames: hole.dropped_frames,
            },
        }));
        self.send_declarations(chan);
    }

    /// `VideoThread::deliver`.
    fn deliver(&mut self, (pts, key): (Hns, bool), now: Hns, chan: &mut Channel) {
        if !self.unsent.is_empty() {
            self.send_declarations(chan);
        }
        if self.last_pts.is_some_and(|p| pts <= p) {
            return;
        }
        if !self.started && !key {
            return; // before the first keyframe
        }
        self.started = true;
        self.last_pts = Some(pts);
        let sample = EncodedSample {
            track: TrackKind::Video,
            pts,
            dts: pts,
            duration: SEC / Hns::from(FPS),
            keyframe: key,
            data: if key {
                vec![0, 0, 0, 2, 0x65, 0x88]
            } else {
                vec![0, 0, 0, 2, 0x41, 0x9a]
            },
        };
        match self.throttle.deliver(chan, sample, now).unwrap() {
            Delivery::Sent => {
                if let Some(h) = self.holes.delivered(pts, false) {
                    self.declare(h, chan);
                }
            }
            Delivery::Dropped => {}
            Delivery::Resumed(_) => {
                if let Some(h) = self.holes.delivered(pts, true) {
                    self.declare(h, chan);
                }
            }
        }
    }
}

fn setup(dir: &std::path::Path) -> (Journal, SessionId, Segmenter) {
    let journal = Journal::open(&dir.join(JOURNAL_FILE_NAME)).unwrap();
    let id = SessionId::new();
    let session_dir = dir.join("sessions").join(id.to_string());
    journal
        .create_session(
            &SessionMeta {
                session_id: id,
                started_at: "2026-01-01T00:00:00Z".into(),
                device_name: "t".into(),
                os_version: "t".into(),
                width: 64,
                height: 64,
                fps: FPS,
                video_codec: VideoCodec::H264,
                encoder_name: "t".into(),
                hardware_encoder: true,
                audio: false,
                input_events: true,
                segment_target_hns: 4 * SEC,
            },
            &session_dir,
        )
        .unwrap();
    let seg = Segmenter::new(
        SegmenterConfig {
            session_id: id,
            dir: session_dir,
            segment_target: 4 * SEC,
            video: VideoTrackConfig {
                width: 64,
                height: 64,
                fps: FPS,
                sps: vec![0x67, 0x42, 0xc0, 0x1e, 0xda],
                pps: vec![0x68, 0xce, 0x3c, 0x80],
            },
            audio: None,
        },
        journal.clone(),
    )
    .unwrap();
    (journal, id, seg)
}

fn slot_of_hns(t: Hns) -> u64 {
    ((t as i128 * FPS as i128 + SEC as i128 / 2) / SEC as i128) as u64
}

/// The slot of every video sample in the session's segment files, in
/// order, read back from the files.
fn slots_in_files(journal: &Journal, id: SessionId) -> (Vec<u64>, usize) {
    let rows = journal.segments(id).unwrap();
    let mut slots = Vec::new();
    for row in &rows {
        let probe = probe_detailed(&row.path).unwrap();
        assert_eq!(probe.video_timescale, VIDEO_TIMESCALE);
        for f in &probe.fragments {
            let mut ticks = f.video_base_ticks;
            for d in &f.video_durations {
                let t = ticks as i128;
                let slot =
                    (t * FPS as i128 + VIDEO_TIMESCALE as i128 / 2) / VIDEO_TIMESCALE as i128;
                slots.push(slot as u64);
                ticks += u64::from(*d);
            }
        }
    }
    (slots, rows.len())
}

/// Every `video_gap` the session holds: in the events files and in the
/// journal's trailing events.
fn declared_in_files(journal: &Journal, id: SessionId) -> Vec<(u64, u64, u32)> {
    let mut events: Vec<InputEvent> = Vec::new();
    for row in journal.segments(id).unwrap() {
        for line in std::fs::read_to_string(&row.events_path).unwrap().lines() {
            events.push(serde_json::from_str(line).unwrap());
        }
    }
    for (_, kind, detail) in journal.events(id).unwrap() {
        if kind == TRAILING_EVENTS_KIND {
            for e in detail["events"].as_array().unwrap() {
                events.push(serde_json::from_value(e.clone()).unwrap());
            }
        }
    }
    let mut gaps: Vec<(u64, u64, u32)> = events
        .iter()
        .filter_map(|e| match e.kind {
            InputEventKind::VideoGap {
                start_hns,
                duration_hns,
                dropped_frames,
            } => Some((
                slot_of_hns(start_hns),
                slot_of_hns(start_hns + duration_hns),
                dropped_frames,
            )),
            _ => None,
        })
        .collect();
    gaps.sort();
    gaps
}

struct Run {
    declared: Vec<Hole>,
    duplicated: u64,
    segments: usize,
    holes_in_files: Vec<(u64, u64)>,
    declared_in_files: Vec<(u64, u64, u32)>,
}

/// Records `secs` seconds with the irregularities seeded by `seed`.
fn record(seed: u64, secs: i64) -> Run {
    let dir = tempfile::tempdir().unwrap();
    let (journal, id, mut seg) = setup(dir.path());
    let mut rng = Rng(seed);
    let mut chan = Channel {
        queue: VecDeque::new(),
        capacity: 16,
    };
    let mut enc = Encoder {
        pending: VecDeque::new(),
        inside: VecDeque::new(),
    };
    // The clock has already moved on a little when the loop starts.
    let mut pacer = FramePacer::new(FPS, 3_000);
    let first_paced = pacer.next_slot();
    let interval = pacer.interval();
    let mut lp = Loop {
        holes: VideoHoles::new(FPS, pacer.next_slot()),
        throttle: VideoThrottle::default(),
        unsent: Outbox::default(),
        last_pts: None,
        started: false,
        declared: Vec::new(),
    };
    let mut have_previous = false;
    let mut last_slot: Option<u64> = None;
    let mut last_submitted: Option<Hns> = None;
    let mut duplicated = 0u64;
    let mut it = 0u64;
    let mut blocked_once = false;
    while pacer.next_deadline() < secs * SEC {
        it += 1;
        let deadline = pacer.next_deadline();
        // When the loop wakes for the slot: mostly on time, sometimes a
        // few frames late (a busy CPU), once blocked for 2.5 s.
        let late = if !blocked_once && deadline >= 12 * SEC {
            blocked_once = true;
            5 * SEC / 2
        } else {
            match rng.below(1000) {
                0..=939 => rng.below(interval as u64 / 2) as Hns,
                940..=989 => interval * (1 + rng.below(5) as Hns),
                _ => interval * (5 + rng.below(20) as Hns),
            }
        };
        let now = deadline + late;
        let tick = pacer.on_tick(now);
        let t = tick.pts;
        // What the capture source delivered since the last slot: nothing
        // at the very start, nothing while the screen is idle (6 to 9 s),
        // otherwise anything from none to a burst at 144 Hz.
        let arrived = if it <= 2 || (6 * SEC..9 * SEC).contains(&t) {
            0
        } else {
            rng.below(4) as u32
        };
        match decide(arrived, have_previous) {
            SlotAction::Wait => continue,
            SlotAction::Duplicate => duplicated += 1,
            SlotAction::EncodeNew { .. } => have_previous = true,
        }
        let hole = last_submitted.is_some_and(|p| tick.pts - p > MAX_VIDEO_HOLD);
        let force = keyframe_due(last_slot, tick.slot, FPS)
            || hole
            || lp.throttle.take_keyframe_request(&chan, now);
        let outs = enc.encode(tick.pts, force, it, &mut rng);
        lp.holes.submitted(tick.slot);
        last_slot = Some(tick.slot);
        last_submitted = Some(tick.pts);
        for o in outs {
            lp.deliver(o, now, &mut chan);
        }
        // The segmenter thread: keeps up, except while the disk stalls
        // (20 to 23 s) and now and then for a moment.
        let n = if (20 * SEC..23 * SEC).contains(&now) || rng.below(50) == 0 {
            0
        } else {
            2 + rng.below(4) as usize
        };
        chan.drain(n, &mut seg);
    }
    let end = pacer.next_deadline();
    for o in enc.drain() {
        lp.deliver(o, end, &mut chan);
    }
    // The end of the session: the declarations still waiting are sent
    // with a short wait each, so the segmenter takes them.
    while !lp.unsent.is_empty() {
        chan.drain(usize::MAX, &mut seg);
        lp.send_declarations(&mut chan);
    }
    chan.drain(usize::MAX, &mut seg);
    seg.finish().unwrap();

    let (slots, segments) = slots_in_files(&journal, id);
    assert!(!slots.is_empty());
    // Where the files have a slot without a frame of its own: between two
    // frames more than one slot apart, and before the first frame if it
    // is not for the first slot paced.
    let mut holes_in_files = Vec::new();
    if slots[0] > first_paced {
        holes_in_files.push((first_paced, slots[0]));
    }
    for w in slots.windows(2) {
        assert!(w[1] > w[0], "slots do not increase: {w:?}");
        if w[1] > w[0] + 1 {
            holes_in_files.push((w[0] + 1, w[1]));
        }
    }
    Run {
        declared: lp.declared,
        duplicated,
        segments,
        holes_in_files,
        declared_in_files: declared_in_files(&journal, id),
    }
}

#[test]
fn irregular_capture_leaves_no_undeclared_hole() {
    for seed in [0x5eed_0001_u64, 0x5eed_0002, 0x5eed_0003] {
        let run = record(seed, 40);
        // The run did what it is for: holes of every kind, a long one,
        // idle stretches filled with repeated frames, several segments.
        let causes: BTreeSet<&str> = run.declared.iter().map(|h| h.cause.as_str()).collect();
        for cause in [
            GapCause::CaptureStalled,
            GapCause::EncoderDropped,
            GapCause::WriterBackpressure,
        ] {
            assert!(
                causes.contains(cause.as_str()),
                "seed {seed:#x}: no {} hole in {causes:?}",
                cause.as_str()
            );
        }
        assert!(
            run.declared.iter().any(|h| h.duration > MAX_VIDEO_HOLD),
            "seed {seed:#x}: no hole longer than the segmenter holds a frame"
        );
        assert!(run.duplicated > 100, "seed {seed:#x}: {}", run.duplicated);
        assert!(
            run.segments >= 8,
            "seed {seed:#x}: {} segments",
            run.segments
        );
        assert!(
            run.holes_in_files.len() > 50,
            "seed {seed:#x}: only {} holes",
            run.holes_in_files.len()
        );

        // Every hole in the files is declared, exactly, and nothing else.
        let in_files: Vec<(u64, u64, u32)> = run
            .holes_in_files
            .iter()
            .map(|&(from, to)| (from, to, (to - from) as u32))
            .collect();
        let missing: Vec<_> = in_files
            .iter()
            .filter(|h| !run.declared_in_files.contains(h))
            .collect();
        assert!(
            missing.is_empty(),
            "seed {seed:#x}: undeclared holes {missing:?}"
        );
        let extra: Vec<_> = run
            .declared_in_files
            .iter()
            .filter(|h| !in_files.contains(h))
            .collect();
        assert!(
            extra.is_empty(),
            "seed {seed:#x}: declared but no hole {extra:?}"
        );
        assert_eq!(run.declared_in_files.len(), run.declared.len());
    }
}

#[test]
fn a_steady_capture_declares_nothing() {
    // On time every slot, a frame or none (the screen idle): constant
    // frame rate, no hole, no declaration.
    let mut pacer = FramePacer::new(FPS, 0);
    let mut holes = VideoHoles::new(FPS, pacer.next_slot());
    let mut rng = Rng(7);
    let mut have_previous = false;
    for _ in 0..(60 * FPS) {
        let tick = pacer.on_tick(pacer.next_deadline() + 10);
        assert_eq!(tick.skipped, 0);
        let arrived = if have_previous {
            rng.below(3) as u32
        } else {
            1
        };
        if decide(arrived, have_previous) == SlotAction::Wait {
            // The first slot always has the frame the source was opened
            // with.
            unreachable!("the source is primed with a first frame");
        }
        have_previous = true;
        holes.submitted(tick.slot);
        assert_eq!(holes.delivered(tick.pts, false), None);
    }
}
