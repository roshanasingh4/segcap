//! Turns a stream of encoded samples into crash-safe segment files.
//!
//! # Contract
//!
//! Used by segcap-capture and the simulator; signatures are stable.
//!
//! - `Segmenter::new` takes the session dir, an open `Journal` and the
//!   track configs.
//! - `push` accepts samples in roughly increasing dts order per track.
//!   Video and audio may interleave arbitrarily; audio is buffered so each
//!   fragment carries the audio that overlaps its video span.
//! - Within each track, dts must be strictly increasing and non-negative:
//!   `push` returns an error for a video sample whose dts is not greater
//!   than the previous video dts, and likewise for audio. Every rejected
//!   sample (this rule and the stall rule below) changes nothing, so the
//!   caller may log it and keep pushing.
//! - Video must be constant frame rate (CFR) and must not stop: the capture
//!   side repeats the last frame when the screen is static. A frame that
//!   comes more than one frame interval after the one before is held over
//!   the slots in between (the sample lasts until the next one); the
//!   capture side declares every such hole with a `video_gap` event. Audio
//!   is only written together with video, so while video stalls audio
//!   piles up.
//! - A video sample more than [`MAX_VIDEO_HOLD`] after the previous one is
//!   a gap (the capture side dropped video under back-pressure, or its loop
//!   was blocked). No sample is stretched over a gap: the open segment is
//!   sealed with its last frame at a normal frame duration, and a new
//!   segment starts at the next keyframe, at its own session time. The hole
//!   therefore lies between two segments, never inside a fragment. Video
//!   after the gap is dropped until that keyframe; audio that falls into
//!   the hole is dropped, audio after it keeps its session timestamps, so
//!   audio and video stay in sync. The capture side declares the gap with
//!   a `video_gap` event.
//!   Once a video sample has been seen, an audio sample more than
//!   [`MAX_AUDIO_LEAD`] past the last video sample is rejected with an
//!   error naming the stall. Before any video (a slow encoder start), up
//!   to [`MAX_AUDIO_BEFORE_VIDEO`] of audio is buffered, then audio is
//!   rejected the same way. Either way the queue never exceeds
//!   [`MAX_AUDIO_QUEUE`] samples.
//! - Empty samples are rejected.
//! - Video must not use B-frames: pts equal to dts is assumed by the
//!   sample durations (composition offsets are written but never needed).
//! - Until the first video keyframe arrives, video is dropped (a decoder
//!   cannot start without an IDR) and audio is held: everything before the
//!   first video sample (within the bound above), then the last
//!   [`PRE_KEYFRAME_AUDIO`] once non-keyframes are arriving. At the
//!   keyframe, held audio older than the keyframe is dropped (also when it
//!   arrives late), so the recording starts with video.
//! - A new segment starts at the first video keyframe at or after
//!   `segment_target` since the current segment began. A new fragment
//!   (moof+mdat) starts at every video keyframe, and also when the GOP
//!   being buffered exceeds [`MAX_FRAGMENT_SPAN`], [`MAX_GOP_SAMPLES`] or
//!   [`MAX_GOP_BYTES`], so memory stays bounded whatever the encoder does.
//!   Encoders are configured with GOP = 1 second.
//! - `push_event` queues an input event. Events are written to the sidecar
//!   of the segment whose fragment is flushed next with a boundary after
//!   the event's `t_hns` (events are expected in `t_hns` order), so an
//!   event lands in the segment that covers its time.
//! - A redaction that is open when a segment starts (`redaction_started`
//!   was written, `redaction_ended` not yet) is announced again as the
//!   first event of that segment, with `continued` set. A reader of one
//!   segment, or of the segments after a lost one, knows that it begins
//!   inside a redaction. When the event queue overflows, the start and
//!   the end of a redaction are the last events to be dropped.
//! - `new` first puts the session (back) into `Recording`, in the same
//!   journal transaction that picks the next segment index, so a session
//!   being resumed cannot be pruned underneath the recorder.
//! - `finish` seals the last segment and marks the session `Stopped`.
//! - Events that are still queued at `finish` when no segment is open (the
//!   session ended between a gap and the keyframe after it, or before any
//!   keyframe) have no sidecar to go to. A sealed sidecar is never
//!   reopened: the journal records its size, digest and event count at the
//!   seal (`Journal::seal_segment`), the uploader sends the file only if
//!   it still matches, and it may be reading it from that moment on. Such
//!   events are written to the journal
//!   instead, as session events of kind [`TRAILING_EVENTS_KIND`], and
//!   reach the server like every other session event.
//!
//! # Blocking
//!
//! `push` does disk I/O on the caller's thread: every fragment is written
//! and `sync_data`ed, and a rotation also fsyncs the sealed files and
//! commits journal transactions. A push can therefore block for tens of
//! milliseconds (much longer on a slow or failing disk). Capture callbacks
//! must not call it directly: hand samples to a dedicated thread through a
//! bounded queue and push from there.
//!
//! # Durability
//!
//! Every completed fragment and the events it closes are written and
//! `sync_data`ed before `push` returns, and new directory entries are
//! fsynced when created. On process kill or power loss (with a disk that
//! honours flushes) at most one GOP of media and events is lost: crash
//! recovery truncates the file to its last whole fragment.
//!
//! # Implementation notes
//!
//! - Order of durable operations per segment: journal `begin_segment`,
//!   then create the files and fsync the directory, then (at seal) fsync
//!   the files, then journal `seal_segment`. Recovery relies on this order.
//! - Sample durations: within a fragment each sample lasts until the next
//!   sample of its track. The last video sample of a GOP is given the
//!   exact gap to the keyframe that closes the GOP, so fragments and
//!   segments tile the timeline with no holes (except across a video gap,
//!   see the contract above). Where no next sample is
//!   known (end of recording) the nominal frame duration or 1024 AAC
//!   samples is used. Segment start and duration are taken from the
//!   writer's 90 kHz ticks, so they equal what `probe` reports.
//! - If a write fails (disk full, device gone), the segmenter refuses
//!   further input. The journal still says `recording`, so the next
//!   start's crash recovery salvages everything up to the last whole
//!   fragment.
//! - The SHA-256 is computed while writing, so sealing never re-reads the
//!   file.

use crate::fmp4::Fmp4Writer;
use crate::fsutil;
use crate::journal::Journal;
use crate::media::{AudioTrackConfig, EncodedSample, TrackKind, VideoTrackConfig};
use crate::model::{
    events_file_name, segment_file_name, Hns, InputEvent, InputEventKind, SegmentIndex,
    SegmentInfo, SessionId, SessionState, HNS_PER_SEC,
};
use crate::redaction::{RedactionReason, RedactionScope};
use anyhow::{bail, ensure, Context};
use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct SegmenterConfig {
    pub session_id: SessionId,
    pub dir: PathBuf,
    pub segment_target: Hns,
    pub video: VideoTrackConfig,
    pub audio: Option<AudioTrackConfig>,
}

/// Emitted whenever a segment is sealed, so the uploader can start at once.
#[derive(Debug, Clone)]
pub struct SealedSegment {
    pub index: SegmentIndex,
    pub path: PathBuf,
    pub events_path: PathBuf,
}

/// Safety valve: if the encoder stops producing keyframes, cut a fragment
/// anyway once the buffered GOP spans this long, so memory and crash loss
/// stay bounded. Such a fragment starts with a non-sync sample, which is
/// valid fMP4; segment boundaries still only happen at keyframes.
pub const MAX_FRAGMENT_SPAN: Hns = 10 * HNS_PER_SEC;

/// Cut a fragment once the buffered GOP holds this many video samples,
/// whatever their timestamps say.
pub const MAX_GOP_SAMPLES: usize = 2048;

/// Cut a fragment once the buffered GOP holds this many bytes of video.
pub const MAX_GOP_BYTES: usize = 64 * 1024 * 1024;

/// Audio more than this far past the last video sample means video has
/// stalled; such audio is rejected.
pub const MAX_AUDIO_LEAD: Hns = 2 * HNS_PER_SEC;

/// Longest time one video sample may be held for the next. A sample that
/// arrives later than this after its predecessor is on the far side of a
/// gap: the open segment is sealed and a new one starts at the next
/// keyframe. A few skipped frame slots (a busy machine) stay well below
/// this and only make one frame last longer; the capture side declares
/// them all the same, each with a `video_gap` event.
pub const MAX_VIDEO_HOLD: Hns = 2 * HNS_PER_SEC;

/// Longest fragment this segmenter writes: the safety valve cuts once the
/// buffered samples span [`MAX_FRAGMENT_SPAN`], and the sample that trips
/// it starts at most [`MAX_VIDEO_HOLD`] after the one before. Servers must
/// accept fragments up to this long (segcap-server's limit is exactly
/// this; one of its tests ties the two together).
pub const MAX_FRAGMENT_HNS: Hns = MAX_FRAGMENT_SPAN + MAX_VIDEO_HOLD;

/// Audio buffered before the first video sample arrives (encoder start-up),
/// measured from the oldest buffered sample.
pub const MAX_AUDIO_BEFORE_VIDEO: Hns = 10 * HNS_PER_SEC;

/// Most audio samples buffered while waiting for video. Enough for
/// [`MAX_FRAGMENT_SPAN`] plus [`MAX_AUDIO_LEAD`] at 96 kHz.
pub const MAX_AUDIO_QUEUE: usize = 4096;

/// Audio held before the first keyframe: the most recent this much.
pub const PRE_KEYFRAME_AUDIO: Hns = 2 * HNS_PER_SEC;

/// Input events waiting for their fragment are held up to this many, then
/// the oldest are dropped.
const MAX_PENDING_EVENTS: usize = 100_000;

/// Kind of the session event that carries input events left over at the
/// end of a session with no open segment. Its detail:
///
/// - `after_segment`: index of the last segment of the session, `null`
///   when it has none. The events are the ones that did not go into that
///   segment's events file: none of them lies before its end (an event
///   goes into a segment only when its `t_hns` is before the segment's
///   end, so the first one here is at or after it).
/// - `part`, `parts`: this event's place among those written for the
///   session, counted from 1.
/// - `events`: the input events, in the form of a sidecar line each.
/// - `omitted`: on the last part only, how many of the events are in no
///   part: those beyond the limit below, and those of a part the journal
///   refused. Absent when none. If the journal refuses the last part
///   itself, one more event with the same `part` and `parts` and an empty
///   `events` is written to carry the count.
pub const TRAILING_EVENTS_KIND: &str = "trailing_input_events";

/// Largest `events` array of one such session event, serialized. Servers
/// accept a session event detail of 16 KiB; this leaves room for the other
/// fields.
pub const MAX_TRAILING_EVENTS_BYTES: usize = 12 * 1024;

/// Most session events written for one session's trailing input events.
/// The usual case is a handful of events in one part; this bounds the
/// journal when an encoder never produced a keyframe and the whole queue
/// is left.
pub const MAX_TRAILING_EVENTS_PARTS: usize = 64;

/// Writes the parts of a session's trailing input events with `write`
/// (part number from 1, detail) and returns how many events were written.
///
/// `omitted` is the number of events that are in no part because of the
/// limits. Events of a part that `write` refuses are added to it, and the
/// sum is stated on the last part. If that last write is the one refused,
/// the count would be lost with it: it is then written once more on its
/// own, without events, which a journal that had no room for the part may
/// still take.
fn write_trailing_parts(
    parts: Vec<Vec<serde_json::Value>>,
    after_segment: Option<SegmentIndex>,
    omitted: usize,
    mut write: impl FnMut(usize, &serde_json::Value) -> anyhow::Result<()>,
) -> usize {
    let count = parts.len();
    let mut missing = omitted;
    let mut written = 0usize;
    for (i, events) in parts.into_iter().enumerate() {
        let (part, n) = (i + 1, events.len());
        let last = part == count;
        let mut detail = serde_json::json!({
            "after_segment": after_segment,
            "part": part,
            "parts": count,
            "events": events,
        });
        if last && missing > 0 {
            detail["omitted"] = missing.into();
        }
        if write(part, &detail).is_ok() {
            written += n;
            continue;
        }
        missing += n;
        if last {
            detail["events"] = serde_json::json!([]);
            detail["omitted"] = missing.into();
            // Refused as well: the caller's log line is all there is.
            let _ = write(part, &detail);
        }
    }
    written
}

struct OpenSegment {
    index: SegmentIndex,
    path: PathBuf,
    events_path: PathBuf,
    writer: Fmp4Writer,
    events: BufWriter<File>,
    /// dts of the keyframe that opened the segment.
    start_hns: Hns,
}

pub struct Segmenter {
    cfg: SegmenterConfig,
    journal: Journal,
    current: Option<OpenSegment>,
    next_index: SegmentIndex,
    /// Video samples of the GOP being collected; starts with a keyframe
    /// (unless a safety valve cut the previous fragment).
    gop: Vec<EncodedSample>,
    gop_bytes: usize,
    /// Audio waiting for the video fragment that covers it.
    audio: VecDeque<EncodedSample>,
    last_video_dts: Option<Hns>,
    last_audio_dts: Option<Hns>,
    /// dts of the first keyframe: the start of recorded media.
    media_start: Option<Hns>,
    /// Start of the segment that began the recording or followed a gap.
    /// Audio older than this arrives late from before that start (or from
    /// inside the hole) and is dropped, so such a segment starts with video.
    audio_floor: Hns,
    pending_events: VecDeque<InputEvent>,
    events_dropped: u64,
    /// The redaction that is open after the last event that left the
    /// queue: announced again at the start of every segment (see
    /// `InputEventKind::RedactionStarted`).
    redaction: Option<(RedactionReason, RedactionScope)>,
    nominal_video_hns: Hns,
    failed: bool,
}

/// Whether the event opens or closes a redaction.
fn redaction_edge(e: &InputEvent) -> bool {
    matches!(
        e.kind,
        InputEventKind::RedactionStarted { .. } | InputEventKind::RedactionEnded { .. }
    )
}

/// The redaction that is open after `e`, given the one open before it.
fn redaction_after(
    open: Option<(RedactionReason, RedactionScope)>,
    e: &InputEvent,
) -> Option<(RedactionReason, RedactionScope)> {
    match e.kind {
        InputEventKind::RedactionStarted { reason, scope, .. } => Some((reason, scope)),
        InputEventKind::RedactionEnded { .. } => None,
        _ => open,
    }
}

/// Make room in a full event queue: remove the oldest event that is not
/// the start or the end of a redaction. Those two are never dropped,
/// because everything after them is read in their light: without the
/// start, a stretch of black video and missing input would look like a
/// fault. Returns the event that was removed (the oldest one of all when
/// the queue holds nothing else).
pub fn drop_oldest_event(queue: &mut VecDeque<InputEvent>) -> Option<InputEvent> {
    match queue.iter().position(|e| !redaction_edge(e)) {
        Some(at) => queue.remove(at),
        None => queue.pop_front(),
    }
}

/// Where the fragment being flushed ends.
#[derive(Clone, Copy)]
enum Cut {
    /// At the dts of the next video sample: fragments tile with no hole.
    Next(Hns),
    /// A gap follows: the last frame keeps a normal duration, and audio and
    /// events up to the end of that frame go with it.
    Gap,
    /// End of the recording: everything buffered goes out.
    End,
}

impl Segmenter {
    pub fn new(cfg: SegmenterConfig, journal: Journal) -> anyhow::Result<Self> {
        ensure!(cfg.segment_target > 0, "segment_target must be positive");
        ensure!(cfg.video.fps > 0, "video fps must be positive");
        // First journal action: mark the session recording and pick the next
        // index (after any segments already journaled, so a restarted
        // segmenter never collides with them) in one transaction.
        let next_index = journal
            .resume_session(cfg.session_id)
            .with_context(|| format!("resume session {}", cfg.session_id))?;
        fsutil::create_dir_all_durable(&cfg.dir)
            .with_context(|| format!("create session dir {}", cfg.dir.display()))?;
        Ok(Self {
            nominal_video_hns: HNS_PER_SEC / Hns::from(cfg.video.fps),
            cfg,
            journal,
            current: None,
            next_index,
            gop: Vec::new(),
            gop_bytes: 0,
            audio: VecDeque::new(),
            last_video_dts: None,
            last_audio_dts: None,
            media_start: None,
            audio_floor: 0,
            pending_events: VecDeque::new(),
            events_dropped: 0,
            redaction: None,
            failed: false,
        })
    }

    /// Returns `Some` when this push sealed a segment.
    pub fn push(&mut self, sample: EncodedSample) -> anyhow::Result<Option<SealedSegment>> {
        self.ensure_usable()?;
        // Validation first: a rejected sample must not change any state.
        let last = match sample.track {
            TrackKind::Video => self.last_video_dts,
            TrackKind::Audio => {
                ensure!(
                    self.cfg.audio.is_some(),
                    "audio sample pushed but no audio track is configured"
                );
                self.last_audio_dts
            }
        };
        ensure!(
            sample.dts >= 0,
            "{:?} dts {} is negative",
            sample.track,
            sample.dts
        );
        if let Some(prev) = last {
            ensure!(
                sample.dts > prev,
                "{:?} dts {} is not after the previous dts {prev}",
                sample.track,
                sample.dts
            );
        }
        ensure!(
            !sample.data.is_empty(),
            "{:?} sample at dts {} is empty",
            sample.track,
            sample.dts
        );
        if sample.track == TrackKind::Audio {
            self.check_audio_stall(sample.dts)?;
        }
        let r = match sample.track {
            TrackKind::Video => {
                self.last_video_dts = Some(sample.dts);
                self.push_video(sample)
            }
            TrackKind::Audio => {
                self.last_audio_dts = Some(sample.dts);
                if sample.dts >= self.audio_floor {
                    self.push_audio(sample);
                }
                Ok(None)
            }
        };
        if r.is_err() {
            self.failed = true;
        }
        r
    }

    fn ensure_usable(&self) -> anyhow::Result<()> {
        ensure!(
            !self.failed,
            "segmenter stopped after an earlier write error"
        );
        Ok(())
    }

    fn check_audio_stall(&self, dts: Hns) -> anyhow::Result<()> {
        let Some(video) = self.last_video_dts else {
            // No video yet: allow a slow encoder start, within bounds.
            let oldest = self.audio.front().map_or(dts, |a| a.dts);
            ensure!(
                dts - oldest <= MAX_AUDIO_BEFORE_VIDEO && self.audio.len() < MAX_AUDIO_QUEUE,
                "no video yet: {} ms of audio ({} samples) is buffered; the video \
                 encoder must start delivering frames",
                (dts - oldest) / 10_000,
                self.audio.len()
            );
            return Ok(());
        };
        ensure!(
            dts - video <= MAX_AUDIO_LEAD,
            "video stalled: audio dts {dts} is {} ms past the last video frame \
             (dts {video}); video must be pushed at a constant frame rate, \
             repeating frames when the screen is static",
            (dts - video) / 10_000
        );
        ensure!(
            self.audio.len() < MAX_AUDIO_QUEUE,
            "video stalled: {} audio samples are waiting for video (last video \
             dts {video}); video must be pushed at a constant frame rate",
            self.audio.len()
        );
        Ok(())
    }

    fn push_video(&mut self, sample: EncodedSample) -> anyhow::Result<Option<SealedSegment>> {
        // A hole in the video: close the segment at the last frame before
        // it. What follows starts a new segment, like the first one did.
        let mut sealed = None;
        let after_gap = self
            .gop
            .last()
            .is_some_and(|prev| sample.dts - prev.dts > MAX_VIDEO_HOLD);
        if after_gap && self.current.is_some() {
            self.flush_gop(Cut::Gap)?;
            sealed = Some(self.seal_current()?);
        }
        let Some(seg_start) = self.current.as_ref().map(|s| s.start_hns) else {
            if !sample.keyframe {
                return Ok(sealed); // cannot start decoding here
            }
            self.media_start.get_or_insert(sample.dts);
            self.audio_floor = sample.dts;
            self.audio.retain(|a| a.dts >= sample.dts);
            self.open_segment(sample.dts)?;
            self.gop_bytes = sample.data.len();
            self.gop.push(sample);
            return Ok(sealed);
        };
        let valve = self.gop.first().is_some_and(|f| {
            sample.dts - f.dts >= MAX_FRAGMENT_SPAN
                || self.gop.len() >= MAX_GOP_SAMPLES
                || self.gop_bytes >= MAX_GOP_BYTES
        });
        if sample.keyframe || valve {
            self.flush_gop(Cut::Next(sample.dts))?;
            // Half a frame of tolerance: timestamps quantized to HNS put
            // "exactly target" a few units early (30 frames of 333_333).
            let elapsed = sample.dts - seg_start + self.nominal_video_hns / 2;
            if sample.keyframe && elapsed >= self.cfg.segment_target {
                sealed = Some(self.seal_current()?);
                self.open_segment(sample.dts)?;
            }
        }
        self.gop_bytes += sample.data.len();
        self.gop.push(sample);
        Ok(sealed)
    }

    fn push_audio(&mut self, sample: EncodedSample) {
        let newest = sample.dts;
        self.audio.push_back(sample);
        if self.media_start.is_none() && self.last_video_dts.is_some() {
            // Video is arriving but no keyframe yet: keep only the most
            // recent audio.
            while self
                .audio
                .front()
                .is_some_and(|a| newest - a.dts > PRE_KEYFRAME_AUDIO)
            {
                self.audio.pop_front();
            }
        }
    }

    /// Queue an input event for the segment that covers its time.
    pub fn push_event(&mut self, event: InputEvent) -> anyhow::Result<()> {
        self.ensure_usable()?;
        // Only ever the result of reading a newer file; never written.
        if event.kind == InputEventKind::Unknown {
            return Ok(());
        }
        if self.pending_events.len() >= MAX_PENDING_EVENTS {
            if let Some(dropped) = drop_oldest_event(&mut self.pending_events) {
                // Only when the queue holds nothing but such events.
                self.redaction = redaction_after(self.redaction, &dropped);
            }
            if self.events_dropped == 0 {
                tracing::warn!("input event queue full; dropping the oldest events");
            }
            self.events_dropped += 1;
        }
        self.pending_events.push_back(event);
        Ok(())
    }

    /// Seal the open segment and mark the session stopped.
    pub fn finish(mut self) -> anyhow::Result<Option<SealedSegment>> {
        // After a write failure the open segment cannot be sealed safely;
        // leave the session `recording` so crash recovery salvages it.
        self.ensure_usable()?;
        self.flush_gop(Cut::End)?;
        if self.current.is_none() && !self.pending_events.is_empty() {
            self.keep_trailing_events();
        }
        let sealed = match self.current {
            Some(_) => Some(self.seal_current()?),
            None => None,
        };
        self.journal
            .set_session_state(self.cfg.session_id, SessionState::Stopped)?;
        if self.events_dropped > 0 {
            tracing::warn!(dropped = self.events_dropped, "input events were dropped");
        }
        Ok(sealed)
    }

    /// Input events left in the queue with no open segment to take them:
    /// written to the journal as session events (see
    /// [`TRAILING_EVENTS_KIND`]), in order, in parts a server accepts.
    /// The sidecar of the last sealed segment is not touched.
    ///
    /// Best effort like every session event: a journal that refuses the
    /// write is logged and does not keep the session from ending. The
    /// events of a refused part are counted in `omitted`, so that what is
    /// in the journal says how much is missing from it.
    fn keep_trailing_events(&mut self) {
        let after_segment = self.next_index.checked_sub(1);
        let total = self.pending_events.len();
        let mut parts: Vec<Vec<serde_json::Value>> = Vec::new();
        let mut bytes = 0usize;
        let mut kept = 0usize;
        for event in self.pending_events.drain(..) {
            let Ok(value) = serde_json::to_value(&event) else {
                continue;
            };
            // The value's own length plus a separating comma.
            let len = value.to_string().len() + 1;
            if parts.is_empty() || bytes + len > MAX_TRAILING_EVENTS_BYTES {
                if parts.len() == MAX_TRAILING_EVENTS_PARTS {
                    break;
                }
                parts.push(Vec::new());
                bytes = 0;
            }
            bytes += len;
            kept += 1;
            if let Some(part) = parts.last_mut() {
                part.push(value);
            }
        }
        self.pending_events.clear();
        let omitted = total - kept;
        let (journal, session_id) = (&self.journal, self.cfg.session_id);
        let written = write_trailing_parts(parts, after_segment, omitted, |part, detail| {
            journal
                .log_event(session_id, TRAILING_EVENTS_KIND, detail)
                .map(|_| ())
                .inspect_err(|e| {
                    let events = detail["events"].as_array().map_or(0, Vec::len);
                    tracing::warn!(error = %format!("{e:#}"), part, events, "could not keep trailing input events in the journal");
                })
        });
        if omitted > 0 || written < kept {
            tracing::warn!(
                total,
                written,
                omitted,
                "the session ended with no open segment; not all queued input events could be kept"
            );
        } else {
            tracing::info!(
                events = written,
                ?after_segment,
                "the session ended with no open segment; queued input events were kept as session events"
            );
        }
    }

    /// Start segment `next_index` at `start_hns`: journal row first, then
    /// files, then the directory entries are made durable.
    fn open_segment(&mut self, start_hns: Hns) -> anyhow::Result<()> {
        let index = self.next_index;
        let path = self.cfg.dir.join(segment_file_name(index));
        let events_path = self.cfg.dir.join(events_file_name(index));
        self.journal
            .begin_segment(self.cfg.session_id, index, &path, &events_path)?;
        self.next_index += 1;
        let writer = match Fmp4Writer::create(&path, &self.cfg.video, self.cfg.audio.as_ref()) {
            Ok(w) => w,
            Err(e) => {
                if already_exists(&e) {
                    self.abandon_colliding(index, &path);
                }
                return Err(e);
            }
        };
        let file = match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&events_path)
        {
            Ok(f) => f,
            Err(io) => {
                let e = anyhow::Error::new(io).context(format!("create {}", events_path.display()));
                if already_exists(&e) {
                    // The video file is ours and empty of media: remove it
                    // so the tombstoned row names no file of ours.
                    drop(writer);
                    if let Err(rm) = fsutil::remove_file_if_exists(&path) {
                        tracing::warn!(error = %rm, path = %path.display(), "could not remove the new video file");
                    }
                    self.abandon_colliding(index, &events_path);
                }
                return Err(e);
            }
        };
        fsutil::sync_dir(&self.cfg.dir)?;
        let mut events = BufWriter::new(file);
        // A redaction that is open here is announced again, so that this
        // segment says by itself that it begins inside one. Not when an
        // event that is about to be written (it waited out a gap in the
        // video) starts or ends a redaction before this segment's start:
        // that event is among the first of the segment and says it.
        let settled = !self
            .pending_events
            .iter()
            .take_while(|e| e.t_hns < start_hns)
            .any(redaction_edge);
        if let (Some((reason, scope)), true) = (self.redaction, settled) {
            let again = InputEvent {
                t_hns: start_hns,
                kind: InputEventKind::RedactionStarted {
                    reason,
                    scope,
                    continued: true,
                },
            };
            write_event(&mut events, &again)
                .and_then(|()| Ok(events.flush()?))
                .and_then(|()| Ok(events.get_ref().sync_data()?))
                .with_context(|| format!("write {}", events_path.display()))?;
        }
        self.current = Some(OpenSegment {
            index,
            path,
            events_path,
            writer,
            events,
            start_hns,
        });
        Ok(())
    }

    /// A file we did not create sits where segment `index` should go. Mark
    /// the row lost right away (best effort): a `lost` row's files are never
    /// deleted, so crash recovery cannot mistake the stranger for an
    /// unsalvageable segment of ours and delete it.
    fn abandon_colliding(&self, index: SegmentIndex, existing: &std::path::Path) {
        let reason = format!("{} already exists; not overwritten", existing.display());
        tracing::error!(
            index,
            path = %existing.display(),
            "a file already exists where the segment goes; not overwritten"
        );
        if let Err(e) = self
            .journal
            .mark_lost_with_event(self.cfg.session_id, index, &reason)
        {
            tracing::warn!(error = %e, index, "could not tombstone the colliding segment");
        }
    }

    /// Write the buffered GOP plus the audio that belongs to it as one
    /// fragment, then the events up to where it ends (see [`Cut`]).
    fn flush_gop(&mut self, cut: Cut) -> anyhow::Result<()> {
        if self.gop.is_empty() {
            return Ok(());
        }
        let Some(seg) = self.current.as_mut() else {
            bail!("internal error: buffered video but no open segment");
        };
        let mut samples = std::mem::take(&mut self.gop);
        self.gop_bytes = 0;
        // Where this fragment ends on the session clock; `None` takes all.
        let mut boundary = None;
        if let Some(last) = samples.last_mut() {
            match cut {
                Cut::Next(next) => {
                    // Exact gap to the next keyframe, so segments tile with no holes.
                    last.duration = next - last.dts;
                    boundary = Some(next);
                }
                Cut::Gap => {
                    // Never stretched over the hole, whatever the sample says.
                    if last.duration <= 0 || last.duration > MAX_VIDEO_HOLD {
                        last.duration = self.nominal_video_hns;
                    }
                    boundary = Some(last.dts + last.duration);
                }
                Cut::End => {
                    if last.duration <= 0 {
                        last.duration = self.nominal_video_hns;
                    }
                }
            }
        }
        let n_audio = match boundary {
            Some(b) => self.audio.iter().take_while(|a| a.dts < b).count(),
            None => self.audio.len(),
        };
        let mut audio: Vec<EncodedSample> = self.audio.drain(..n_audio).collect();
        if let (Some(last), Some(next)) = (audio.last_mut(), self.audio.front()) {
            if last.duration <= 0 {
                last.duration = next.dts - last.dts;
            }
        }
        samples.append(&mut audio);
        seg.writer.write_fragment(&samples)?;

        let n_events = match boundary {
            Some(b) => self
                .pending_events
                .iter()
                // The boundary as the file records it (90 kHz ticks), so an
                // event always falls inside its segment's journaled span.
                // Events from inside a gap wait for the segment after it.
                .take_while(|e| e.t_hns < quantize_hns(b))
                .count(),
            None => self.pending_events.len(),
        };
        if n_events > 0 {
            for e in self.pending_events.drain(..n_events) {
                self.redaction = redaction_after(self.redaction, &e);
                write_event(&mut seg.events, &e)
                    .with_context(|| format!("write {}", seg.events_path.display()))?;
            }
            seg.events
                .flush()
                .and_then(|()| seg.events.get_ref().sync_data())
                .with_context(|| format!("flush {}", seg.events_path.display()))?;
        }
        Ok(())
    }

    /// Close, fsync, hash and journal the open segment.
    fn seal_current(&mut self) -> anyhow::Result<SealedSegment> {
        let Some(seg) = self.current.take() else {
            bail!("internal error: no open segment to seal");
        };
        // Exact span from the writer's ticks: equals what probe reports,
        // and consecutive segments tile (end of one = start of the next).
        let Some((start_hns, end_hns)) = seg.writer.video_span_hns() else {
            bail!(
                "internal error: sealing segment {} without video",
                seg.index
            );
        };
        let events = seg
            .events
            .into_inner()
            .map_err(|e| e.into_error())
            .with_context(|| format!("flush {}", seg.events_path.display()))?;
        events
            .sync_all()
            .with_context(|| format!("fsync {}", seg.events_path.display()))?;
        let (size_bytes, sha256) = seg.writer.finish_with_sha256()?;
        // Directory entries were made durable when the files were created.
        self.journal.seal_segment(&SegmentInfo {
            session_id: self.cfg.session_id,
            index: seg.index,
            start_hns,
            duration_hns: end_hns - start_hns,
            size_bytes,
            sha256,
            recovered: false,
        })?;
        tracing::debug!(index = seg.index, size_bytes, "segment sealed");
        Ok(SealedSegment {
            index: seg.index,
            path: seg.path,
            events_path: seg.events_path,
        })
    }
}

/// `hns` rounded to the video timescale and back: how a timestamp reads
/// once written to a segment.
fn quantize_hns(hns: Hns) -> Hns {
    let ts = crate::fmp4::VIDEO_TIMESCALE;
    crate::fmp4::ticks_to_hns(crate::fmp4::hns_to_ticks(hns, ts), ts)
}

fn already_exists(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        c.downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::AlreadyExists)
    })
}

fn write_event(w: &mut BufWriter<File>, e: &InputEvent) -> anyhow::Result<()> {
    serde_json::to_writer(&mut *w, e)?;
    w.write_all(b"\n")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fmp4::probe;
    use crate::model::{InputEventKind, SegmentState, SessionMeta, VideoCodec};

    const FRAME: Hns = HNS_PER_SEC / 30;

    fn setup(target_secs: i64, audio: bool) -> (tempfile::TempDir, Journal, Segmenter) {
        let dir = tempfile::tempdir().unwrap();
        let journal = Journal::open(&dir.path().join(crate::journal::JOURNAL_FILE_NAME)).unwrap();
        let id = SessionId::new();
        let session_dir = dir.path().join("sessions").join(id.to_string());
        journal
            .create_session(
                &SessionMeta {
                    session_id: id,
                    started_at: "2026-01-01T00:00:00Z".into(),
                    device_name: "t".into(),
                    os_version: "t".into(),
                    width: 64,
                    height: 64,
                    fps: 30,
                    video_codec: VideoCodec::H264,
                    encoder_name: "t".into(),
                    hardware_encoder: false,
                    audio,
                    input_events: true,
                    segment_target_hns: target_secs * HNS_PER_SEC,
                },
                &session_dir,
            )
            .unwrap();
        let cfg = SegmenterConfig {
            session_id: id,
            dir: session_dir,
            segment_target: target_secs * HNS_PER_SEC,
            video: VideoTrackConfig {
                width: 64,
                height: 64,
                fps: 30,
                // Baseline profile: avcC needs no SPS parsing.
                sps: vec![0x67, 0x42, 0xc0, 0x1e, 0xda],
                pps: vec![0x68, 0xce, 0x3c, 0x80],
            },
            audio: audio.then(|| AudioTrackConfig {
                sample_rate: 48_000,
                channels: 1,
                audio_specific_config: vec![0x11, 0x88],
            }),
        };
        let seg = Segmenter::new(cfg, journal.clone()).unwrap();
        (dir, journal, seg)
    }

    fn video(n: i64) -> EncodedSample {
        EncodedSample {
            track: TrackKind::Video,
            pts: n * FRAME,
            dts: n * FRAME,
            duration: 0,
            keyframe: n % 30 == 0,
            data: crate::fmp4::test_avcc(50, 1),
        }
    }

    fn audio(k: i64) -> EncodedSample {
        let dts = k * 1024 * HNS_PER_SEC / 48_000;
        EncodedSample {
            track: TrackKind::Audio,
            pts: dts,
            dts,
            duration: 0,
            keyframe: true,
            data: vec![2; 8],
        }
    }

    /// Push `frames` video frames starting at `first` with audio interleaved
    /// slightly late (as real capture delivers it). Returns sealed segments.
    fn feed(seg: &mut Segmenter, first: i64, frames: i64) -> Vec<SealedSegment> {
        let mut out = Vec::new();
        // First audio frame at or after the first video frame.
        let mut k = (first * FRAME * 48_000 / 1024 + HNS_PER_SEC - 1) / HNS_PER_SEC;
        for n in first..first + frames {
            if let Some(s) = seg.push(video(n)).unwrap() {
                out.push(s);
            }
            // Audio up to 50 ms behind the video.
            while audio(k).dts + 500_000 <= n * FRAME {
                seg.push(audio(k)).unwrap();
                k += 1;
            }
        }
        out
    }

    #[test]
    fn segments_rotate_at_keyframes_and_tile() {
        let (_d, j, mut seg) = setup(2, true);
        let id = seg.cfg.session_id;
        let sealed = feed(&mut seg, 0, 30 * 7 + 5);
        assert_eq!(
            sealed.iter().map(|s| s.index).collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
        let last = seg.finish().unwrap().unwrap();
        assert_eq!(last.index, 3);
        assert_eq!(j.session(id).unwrap().unwrap().state, SessionState::Stopped);

        let rows = j.segments(id).unwrap();
        assert_eq!(rows.len(), 4);
        let mut expected_start = 0;
        let mut frames = 0;
        for r in &rows {
            assert_eq!(r.state, SegmentState::Sealed);
            let info = r.info.as_ref().unwrap();
            assert_eq!(info.start_hns, expected_start);
            expected_start = info.start_hns + info.duration_hns;
            let p = probe(&r.path).unwrap();
            assert_eq!(p.complete_len, info.size_bytes);
            assert_eq!(std::fs::metadata(&r.path).unwrap().len(), info.size_bytes);
            assert_eq!(crate::fsutil::sha256_file(&r.path).unwrap(), info.sha256);
            // The journal row is computed from the same ticks as probe.
            assert_eq!(p.start_hns, info.start_hns);
            assert_eq!(p.duration_hns, info.duration_hns);
            assert!(p.audio_samples > 0);
            frames += p.video_samples;
        }
        assert_eq!(frames, 30 * 7 + 5);
        // 2 s target with 1 s GOPs: 60 frames per full segment.
        assert!((rows[0].info.as_ref().unwrap().duration_hns - 60 * FRAME).abs() <= 112);
        assert_eq!(probe(&rows[0].path).unwrap().fragments, 2);
    }

    #[test]
    fn drops_until_first_keyframe() {
        let (_d, j, mut seg) = setup(60, true);
        let id = seg.cfg.session_id;
        // P-frames before the first IDR are dropped, and so is audio older
        // than it.
        seg.push(audio(0)).unwrap();
        for n in 25..30 {
            let mut v = video(n);
            v.keyframe = false;
            seg.push(v).unwrap();
        }
        assert!(j.segments(id).unwrap().is_empty());
        feed(&mut seg, 30, 40);
        seg.finish().unwrap().unwrap();
        let r = &j.segments(id).unwrap()[0];
        let p = probe(&r.path).unwrap();
        assert_eq!(p.video_samples, 40);
        assert_eq!(r.info.as_ref().unwrap().start_hns, p.start_hns);
        // Probe values come from 90 kHz ticks: equal within one tick.
        assert!((p.start_hns - 30 * FRAME).abs() <= 112);
    }

    #[test]
    fn rejects_non_increasing_dts_without_side_effects() {
        let (_d, _j, mut seg) = setup(60, true);
        seg.push(video(0)).unwrap();
        seg.push(video(1)).unwrap();
        assert!(seg.push(video(1)).is_err());
        assert!(seg.push(video(0)).is_err());
        seg.push(audio(3)).unwrap();
        assert!(seg.push(audio(3)).is_err());
        assert!(seg.push(audio(2)).is_err());
        let mut neg = video(5);
        neg.dts = -1;
        assert!(seg.push(neg).is_err());
        // Still usable.
        seg.push(video(2)).unwrap();
        seg.push(audio(4)).unwrap();
        assert!(seg.finish().unwrap().is_some());
    }

    #[test]
    fn audio_without_audio_track_is_rejected() {
        let (_d, _j, mut seg) = setup(60, false);
        seg.push(video(0)).unwrap();
        assert!(seg.push(audio(0)).is_err());
        assert!(seg.finish().unwrap().is_some());
    }

    #[test]
    fn events_go_to_the_open_segment() {
        let (_d, j, mut seg) = setup(1, false);
        let id = seg.cfg.session_id;
        let ev = |t: Hns| InputEvent {
            t_hns: t,
            kind: InputEventKind::MouseMove { x: 1, y: 2 },
        };
        seg.push_event(ev(0)).unwrap(); // before any segment: held
        for n in 0..45 {
            seg.push(video(n)).unwrap();
            seg.push_event(ev(n * FRAME)).unwrap();
        }
        seg.finish().unwrap();
        let rows = j.segments(id).unwrap();
        assert_eq!(rows.len(), 2);
        let lines = |i: usize| {
            std::fs::read_to_string(&rows[i].events_path)
                .unwrap()
                .lines()
                .map(|l| serde_json::from_str::<InputEvent>(l).unwrap())
                .collect::<Vec<_>>()
                .len()
        };
        // Segment 0 holds the early event plus frames 0..=29; the keyframe at
        // frame 30 opened segment 1 before its event was pushed.
        assert_eq!(lines(0), 31);
        assert_eq!(lines(1), 15);
    }

    fn event_lines(path: &std::path::Path) -> Vec<InputEvent> {
        std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str::<InputEvent>(l).unwrap())
            .collect()
    }

    fn redaction_start(t: Hns, continued: bool) -> InputEvent {
        InputEvent {
            t_hns: t,
            kind: InputEventKind::RedactionStarted {
                reason: RedactionReason::BlockedApp,
                scope: RedactionScope::All,
                continued,
            },
        }
    }

    fn redaction_end(t: Hns) -> InputEvent {
        InputEvent {
            t_hns: t,
            kind: InputEventKind::RedactionEnded {
                reason: RedactionReason::BlockedApp,
                scope: RedactionScope::All,
            },
        }
    }

    #[test]
    fn an_open_redaction_is_announced_again_at_every_segment_start() {
        let (_d, j, mut seg) = setup(1, false);
        let id = seg.cfg.session_id;
        let mv = |t: Hns| InputEvent {
            t_hns: t,
            kind: InputEventKind::MouseMove { x: 1, y: 2 },
        };
        // One-second segments. The redaction starts in segment 0 and
        // ends in segment 3.
        for n in 0..150 {
            seg.push(video(n)).unwrap();
            if n == 15 {
                seg.push_event(redaction_start(n * FRAME, false)).unwrap();
            }
            if n == 100 {
                seg.push_event(redaction_end(n * FRAME)).unwrap();
            }
            if n % 30 == 20 {
                seg.push_event(mv(n * FRAME)).unwrap();
            }
        }
        seg.finish().unwrap();
        let rows = j.segments(id).unwrap();
        assert_eq!(rows.len(), 5);
        let events: Vec<Vec<InputEvent>> =
            rows.iter().map(|r| event_lines(&r.events_path)).collect();
        assert_eq!(
            events[0],
            vec![redaction_start(15 * FRAME, false), mv(20 * FRAME)]
        );
        // Each of the following segments says by itself that it begins
        // inside the redaction, at its own start time, before anything
        // else.
        for (i, start) in [(1, 30), (2, 60), (3, 90)] {
            assert_eq!(events[i][0], redaction_start(start * FRAME, true), "{i}");
        }
        assert_eq!(events[1].len(), 2);
        assert_eq!(events[2].len(), 2);
        assert_eq!(
            events[3][1..],
            [redaction_end(100 * FRAME), mv(110 * FRAME)]
        );
        // Over: nothing is announced.
        assert_eq!(events[4], vec![mv(140 * FRAME)]);
        // A segment that is lost takes nothing from what the others say.
        assert!(events[2]
            .iter()
            .any(|e| e.kind == redaction_start(0, true).kind));
    }

    #[test]
    fn a_redaction_edge_from_inside_a_video_gap_speaks_for_itself() {
        // 20 s segments, so only the gaps cut.
        let (_d, j, mut seg) = setup(20, false);
        let id = seg.cfg.session_id;
        for n in 0..45 {
            seg.push(video(n)).unwrap();
        }
        seg.push_event(redaction_start(FRAME, false)).unwrap();
        // The redaction ends while there is no video.
        seg.push_event(redaction_end(10 * HNS_PER_SEC)).unwrap();
        for n in 600..645 {
            seg.push(video(n)).unwrap();
        }
        // The next one starts while there is no video, and is open when
        // video is back and for a third segment after another gap.
        seg.push_event(redaction_start(30 * HNS_PER_SEC, false))
            .unwrap();
        for n in 1200..1245 {
            seg.push(video(n)).unwrap();
        }
        for n in 1800..1845 {
            seg.push(video(n)).unwrap();
        }
        seg.finish().unwrap();
        let rows = j.segments(id).unwrap();
        assert_eq!(rows.len(), 4);
        let events: Vec<Vec<InputEvent>> =
            rows.iter().map(|r| event_lines(&r.events_path)).collect();
        assert_eq!(events[0], vec![redaction_start(FRAME, false)]);
        // The end, not an announcement that would contradict it.
        assert_eq!(events[1], vec![redaction_end(10 * HNS_PER_SEC)]);
        // The start itself, once.
        assert_eq!(events[2], vec![redaction_start(30 * HNS_PER_SEC, false)]);
        assert_eq!(events[3], vec![redaction_start(1800 * FRAME, true)]);
    }

    #[test]
    fn a_full_event_queue_keeps_the_edges_of_redactions() {
        let mv = |t: Hns| InputEvent {
            t_hns: t,
            kind: InputEventKind::MouseMove { x: 0, y: 0 },
        };
        let mut q: VecDeque<InputEvent> =
            [redaction_start(1, false), mv(2), redaction_end(3), mv(4)]
                .into_iter()
                .collect();
        assert_eq!(drop_oldest_event(&mut q), Some(mv(2)));
        assert_eq!(drop_oldest_event(&mut q), Some(mv(4)));
        assert_eq!(q, [redaction_start(1, false), redaction_end(3)]);
        // Nothing else left to give up.
        assert_eq!(drop_oldest_event(&mut q), Some(redaction_start(1, false)));
        assert!(redaction_after(None, &redaction_start(1, false)).is_some());
        assert_eq!(
            redaction_after(redaction_after(None, &redaction_start(1, false)), &mv(2)),
            Some((RedactionReason::BlockedApp, RedactionScope::All))
        );
        assert_eq!(
            redaction_after(
                Some((RedactionReason::BlockedApp, RedactionScope::All)),
                &redaction_end(3)
            ),
            None
        );
    }

    #[test]
    fn keyframe_starved_stream_still_fragments() {
        let (_d, j, mut seg) = setup(60, false);
        let id = seg.cfg.session_id;
        seg.push(video(0)).unwrap();
        let total = 30 * 25;
        for n in 1..total {
            let mut v = video(n);
            v.keyframe = false;
            seg.push(v).unwrap();
        }
        seg.finish().unwrap();
        let p = probe(&j.segments(id).unwrap()[0].path).unwrap();
        assert_eq!(p.video_samples as i64, total);
        assert!(p.fragments >= 3, "{} fragments", p.fragments);
        assert_eq!(j.segments(id).unwrap().len(), 1);
    }

    #[test]
    fn finish_without_media_only_stops_session() {
        let (_d, j, seg) = setup(60, false);
        let id = seg.cfg.session_id;
        assert!(seg.finish().unwrap().is_none());
        assert_eq!(j.session(id).unwrap().unwrap().state, SessionState::Stopped);
        assert!(j.segments(id).unwrap().is_empty());
    }

    /// Audio track start of a file, in hns (from its first tfdt).
    fn first_audio_hns(path: &std::path::Path) -> Hns {
        let data = std::fs::read(path).unwrap();
        let mut at = 0;
        // Second traf of the first moof is audio; its tfdt follows.
        for _ in 0..2 {
            at = (at + 1..data.len())
                .find(|&i| data[i..].starts_with(b"tfdt"))
                .unwrap();
        }
        let ticks = u64::from_be_bytes(data[at + 8..at + 16].try_into().unwrap());
        (ticks as i64) * HNS_PER_SEC / 48_000
    }

    #[test]
    fn audio_before_the_first_keyframe_is_kept_from_the_keyframe_on() {
        let (_d, j, mut seg) = setup(60, true);
        let id = seg.cfg.session_id;
        // Capture often delivers the first audio frame just before the
        // first video frame, at the same timestamp.
        seg.push(audio(0)).unwrap();
        let mut k = 1;
        for n in 0..40 {
            seg.push(video(n)).unwrap();
            while audio(k).dts <= n * FRAME {
                seg.push(audio(k)).unwrap();
                k += 1;
            }
        }
        seg.finish().unwrap().unwrap();
        let r = &j.segments(id).unwrap()[0];
        assert_eq!(first_audio_hns(&r.path), 0);

        // Slow encoder start: up to 10 s of audio before any video is held,
        // beyond that audio is refused.
        let (_d, j, mut seg) = setup(60, true);
        let id = seg.cfg.session_id;
        let mut k = 0;
        while audio(k).dts <= MAX_AUDIO_BEFORE_VIDEO {
            seg.push(audio(k)).unwrap();
            k += 1;
        }
        let err = seg.push(audio(k)).unwrap_err().to_string();
        assert!(err.contains("no video yet"), "{err}");
        // Non-keyframe video arrives: from then on only the last two
        // seconds of audio are held, and only audio from the keyframe on
        // is written.
        let mut v = video(10 * 30 + 1);
        v.keyframe = false;
        seg.push(v).unwrap();
        seg.push(audio(k)).unwrap();
        k += 1;
        assert!(seg.audio.len() <= 95, "{} held", seg.audio.len());
        while audio(k).dts < 11 * HNS_PER_SEC {
            seg.push(audio(k)).unwrap();
            k += 1;
        }
        let first = 11 * 30;
        seg.push(video(first)).unwrap();
        for n in first + 1..first + 40 {
            seg.push(video(n)).unwrap();
            while audio(k).dts <= n * FRAME {
                seg.push(audio(k)).unwrap();
                k += 1;
            }
        }
        seg.finish().unwrap().unwrap();
        let r = &j.segments(id).unwrap()[0];
        let a0 = first_audio_hns(&r.path);
        assert!(a0 >= first * FRAME && a0 - first * FRAME < 1024 * HNS_PER_SEC / 48_000);
    }

    /// (track id, base decode time in HNS) of every track fragment in a
    /// file, in file order.
    fn track_starts(path: &std::path::Path) -> Vec<(u32, Hns)> {
        let data = std::fs::read(path).unwrap();
        let find = |from: usize, tag: &[u8]| {
            (from..data.len().saturating_sub(4)).find(|&i| data[i..].starts_with(tag))
        };
        let mut out = Vec::new();
        let mut at = 0;
        while let Some(tfhd) = find(at, b"tfhd") {
            let track = u32::from_be_bytes(data[tfhd + 8..tfhd + 12].try_into().unwrap());
            let tfdt = find(tfhd, b"tfdt").unwrap();
            let ticks = u64::from_be_bytes(data[tfdt + 8..tfdt + 16].try_into().unwrap()) as i64;
            let scale = if track == crate::fmp4::VIDEO_TRACK_ID {
                i64::from(crate::fmp4::VIDEO_TIMESCALE)
            } else {
                48_000
            };
            out.push((track, ticks * HNS_PER_SEC / scale));
            at = tfdt + 4;
        }
        out
    }

    /// What a server checks for every uploaded segment, on the real file:
    /// the journal row equals the probe, fragments tile inside the segment
    /// and none is longer than the accepted limit.
    fn assert_acceptable(row: &crate::journal::SegmentRow) -> crate::fmp4::ProbeReport {
        let info = row.info.as_ref().unwrap();
        let p = probe(&row.path).unwrap();
        assert_eq!(p.complete_len, info.size_bytes);
        assert_eq!(p.start_hns, info.start_hns);
        assert_eq!(p.duration_hns, info.duration_hns);
        assert_eq!(p.fragment_ranges.len(), p.fragments as usize);
        assert!(p.fragments > 0);
        let mut next = info.start_hns;
        for f in &p.fragment_ranges {
            assert!(
                f.duration_hns > 0 && f.duration_hns <= MAX_FRAGMENT_HNS,
                "segment {}: fragment of {} HNS",
                row.index,
                f.duration_hns
            );
            // One 90 kHz tick of rounding at most.
            assert!((f.start_hns - next).abs() <= 112, "segment {}", row.index);
            next = f.start_hns + f.duration_hns;
        }
        p
    }

    /// Feed video frames `frames` (30 fps slot numbers) with audio that
    /// never stops: audio frame `k` is pushed once video has passed it,
    /// and audio the segmenter rejects (too far ahead of stalled video) is
    /// dropped, as the capture gate does.
    fn feed_with_running_audio(
        seg: &mut Segmenter,
        frames: impl Iterator<Item = i64>,
        k: &mut i64,
        key: impl Fn(i64) -> bool,
    ) -> Vec<SealedSegment> {
        let mut out = Vec::new();
        for n in frames {
            // Audio is produced in real time, whether or not video was.
            while audio(*k).dts + 500_000 <= n * FRAME {
                let _ = seg.push(audio(*k));
                *k += 1;
            }
            let mut v = video(n);
            v.keyframe = key(n);
            v.duration = FRAME;
            out.extend(seg.push(v).unwrap());
        }
        out
    }

    #[test]
    fn fragment_limit_covers_the_valve_and_one_held_frame() {
        assert_eq!(MAX_FRAGMENT_HNS, 12 * HNS_PER_SEC);
        // A frame held for the longest time that is not a gap, right where
        // the valve cuts: the fragment is still within the limit.
        let (_d, j, mut seg) = setup(600, false);
        let id = seg.cfg.session_id;
        let mut v = video(0);
        seg.push(v.clone()).unwrap();
        let mut t = 0;
        // Never a keyframe again, every frame held just under the limit.
        while t < 40 * HNS_PER_SEC {
            t += MAX_VIDEO_HOLD;
            v.dts = t;
            v.pts = t;
            v.keyframe = false;
            seg.push(v.clone()).unwrap();
        }
        seg.finish().unwrap().unwrap();
        let rows = j.segments(id).unwrap();
        assert_eq!(rows.len(), 1);
        assert_acceptable(&rows[0]);
    }

    #[test]
    fn a_video_gap_falls_between_segments_and_av_stay_in_sync() {
        // 20 s segments, so only the gap can explain a cut.
        let (_d, j, mut seg) = setup(20, true);
        let id = seg.cfg.session_id;
        let mut k = 0;
        let key = |n: i64| n % 30 == 0;
        // 2.5 s of video, then nothing for 40 s (far longer than any
        // fragment a server accepts), then video again from a keyframe.
        let before = 75;
        let resume = 30 * 42 + 15;
        let mut sealed = feed_with_running_audio(&mut seg, 0..before, &mut k, key);
        assert!(sealed.is_empty());
        seg.push_event(InputEvent {
            t_hns: 2 * HNS_PER_SEC,
            kind: InputEventKind::MouseMove { x: 1, y: 1 },
        })
        .unwrap();
        // An event from inside the hole, and the declaration of the gap,
        // stamped at the resume time.
        seg.push_event(InputEvent {
            t_hns: 10 * HNS_PER_SEC,
            kind: InputEventKind::MouseMove { x: 2, y: 2 },
        })
        .unwrap();
        seg.push_event(InputEvent {
            t_hns: resume * FRAME,
            kind: InputEventKind::VideoGap {
                start_hns: before * FRAME,
                duration_hns: (resume - before) * FRAME,
                dropped_frames: (resume - before) as u32,
            },
        })
        .unwrap();
        // The first frames after the gap are not keyframes: nothing can be
        // decoded from them, so they are dropped. The keyframe that follows
        // opens the next segment.
        let key_after = |n: i64| n >= resume + 5 && (n == resume + 5 || n % 30 == 0);
        sealed.extend(feed_with_running_audio(
            &mut seg,
            resume..resume + 100,
            &mut k,
            key_after,
        ));
        assert_eq!(sealed.iter().map(|s| s.index).collect::<Vec<_>>(), vec![0]);
        assert_eq!(seg.finish().unwrap().unwrap().index, 1);

        let rows = j.segments(id).unwrap();
        assert_eq!(rows.len(), 2);
        let (a, b) = (&rows[0], &rows[1]);
        let (pa, pb) = (assert_acceptable(a), assert_acceptable(b));
        let (ia, ib) = (a.info.as_ref().unwrap(), b.info.as_ref().unwrap());
        // The segment before the gap ends one normal frame after its last
        // sample; nothing was stretched over the hole.
        assert_eq!(ia.start_hns, 0);
        assert!((ia.start_hns + ia.duration_hns - before * FRAME).abs() <= 112);
        assert_eq!(pa.video_samples, before as u32);
        // The segment after it starts at the resume keyframe, at its own
        // session time: the hole lies between the two.
        let start_b = (resume + 5) * FRAME;
        assert!((ib.start_hns - start_b).abs() <= 112);
        assert_eq!(pb.video_samples, 95);

        // Audio: present on both sides, nothing from inside the hole, and
        // after the gap it starts with the video (within one AAC frame),
        // on the same session clock.
        let aac = 1024 * HNS_PER_SEC / 48_000;
        let audio_starts = |row: &crate::journal::SegmentRow| -> Vec<Hns> {
            track_starts(&row.path)
                .into_iter()
                .filter(|(track, _)| *track == crate::fmp4::AUDIO_TRACK_ID)
                .map(|(_, t)| t)
                .collect()
        };
        let (aa, ab) = (audio_starts(a), audio_starts(b));
        assert!(pa.audio_samples > 100 && pb.audio_samples > 100);
        assert!(aa.iter().all(|t| *t < before * FRAME));
        assert!(ab[0] >= start_b - 250 && ab[0] - start_b < aac, "{}", ab[0]);
        // The audio the first segment holds reaches the end of its video:
        // about 2.5 s of AAC frames.
        let expected = (before * FRAME / aac) as u32;
        assert!(pa.audio_samples + 3 >= expected && pa.audio_samples <= expected + 1);

        // Events: the one before the gap is in the first sidecar; the one
        // from inside the hole and the declaration open the second.
        let times = |row: &crate::journal::SegmentRow| -> Vec<Hns> {
            std::fs::read_to_string(&row.events_path)
                .unwrap()
                .lines()
                .map(|l| serde_json::from_str::<InputEvent>(l).unwrap().t_hns)
                .collect()
        };
        assert_eq!(times(a), vec![2 * HNS_PER_SEC]);
        assert_eq!(times(b), vec![10 * HNS_PER_SEC, resume * FRAME]);
    }

    fn trailing(j: &Journal, id: SessionId) -> Vec<serde_json::Value> {
        j.events(id)
            .unwrap()
            .into_iter()
            .filter(|(_, kind, _)| kind == TRAILING_EVENTS_KIND)
            .map(|(_, _, detail)| detail)
            .collect()
    }

    #[test]
    fn events_after_the_last_segment_are_kept_as_session_events() {
        let (_d, j, mut seg) = setup(20, false);
        let id = seg.cfg.session_id;
        let before = 75;
        let resume = 30 * 42 + 15;
        for n in 0..before {
            seg.push(video(n)).unwrap();
        }
        seg.push_event(InputEvent {
            t_hns: 2 * HNS_PER_SEC,
            kind: InputEventKind::MouseMove { x: 1, y: 1 },
        })
        .unwrap();
        // The capture loop was held up for 40 s. It declares the gap and
        // delivers a frame that is not a keyframe; then the session ends,
        // before any keyframe.
        let gap = InputEvent {
            t_hns: resume * FRAME,
            kind: InputEventKind::VideoGap {
                start_hns: before * FRAME,
                duration_hns: (resume - before) * FRAME,
                dropped_frames: (resume - before) as u32,
            },
        };
        let click = InputEvent {
            t_hns: resume * FRAME + 5,
            kind: InputEventKind::MouseMove { x: 7, y: 9 },
        };
        seg.push_event(gap.clone()).unwrap();
        let mut v = video(resume);
        v.keyframe = false;
        let sealed = seg.push(v).unwrap().expect("the gap seals the segment");
        assert_eq!(sealed.index, 0);
        let sidecar = std::fs::read(&sealed.events_path).unwrap();
        seg.push_event(click.clone()).unwrap();
        // Nothing is open, so nothing is sealed by the end.
        assert!(seg.finish().unwrap().is_none());

        // The sealed sidecar is exactly what it was: one event, and still
        // the file whose digest the journal took at the seal.
        assert_eq!(std::fs::read(&sealed.events_path).unwrap(), sidecar);
        let recorded = j.events_digest(id, 0).unwrap().expect("digest at seal");
        assert_eq!(recorded.count, 1);
        assert_eq!(recorded.size_bytes, sidecar.len() as u64);
        assert_eq!(
            recorded.sha256,
            crate::fsutil::sha256_file(&sealed.events_path).unwrap()
        );
        assert_eq!(String::from_utf8(sidecar).unwrap().lines().count(), 1);
        // Both later events are in the journal, in order, as they would
        // read in a sidecar.
        let kept = trailing(&j, id);
        assert_eq!(kept.len(), 1, "{kept:?}");
        let d = &kept[0];
        assert_eq!(d["after_segment"], 0);
        assert_eq!(
            (d["part"].as_u64(), d["parts"].as_u64()),
            (Some(1), Some(1))
        );
        assert!(d.get("omitted").is_none());
        let events: Vec<InputEvent> = serde_json::from_value(d["events"].clone()).unwrap();
        assert_eq!(events, vec![gap, click]);
        assert_eq!(j.session(id).unwrap().unwrap().state, SessionState::Stopped);
        // They wait to be sent like any session event.
        assert!(j
            .unsent_events()
            .unwrap()
            .iter()
            .any(|(_, s, kind, _)| *s == id && kind == TRAILING_EVENTS_KIND));
    }

    #[test]
    fn events_of_a_refused_part_are_counted_as_omitted() {
        let parts = |n: usize| -> Vec<Vec<serde_json::Value>> {
            (0..n)
                .map(|p| {
                    (0..3)
                        .map(|e| serde_json::json!({ "t_hns": p * 3 + e }))
                        .collect()
                })
                .collect()
        };
        let run = |n: usize, omitted: usize, refuse: &dyn Fn(usize, &serde_json::Value) -> bool| {
            let mut seen = Vec::new();
            let written = write_trailing_parts(parts(n), Some(4), omitted, |part, d| {
                if refuse(part, d) {
                    anyhow::bail!("the journal is full");
                }
                seen.push(d.clone());
                Ok(())
            });
            (written, seen)
        };
        let empty = |d: &serde_json::Value| d["events"].as_array().is_some_and(Vec::is_empty);

        // Nothing refused, nothing over the limit: no `omitted` anywhere.
        let (written, seen) = run(3, 0, &|_, _| false);
        assert_eq!(written, 9);
        assert_eq!(seen.len(), 3);
        assert!(seen.iter().all(|d| d.get("omitted").is_none()));

        // A part in the middle is refused: the last part says so, on top
        // of what did not fit.
        let (written, seen) = run(3, 5, &|part, _| part == 2);
        assert_eq!(written, 6);
        assert_eq!(seen.len(), 2);
        assert!(seen[0].get("omitted").is_none());
        assert_eq!(seen[1]["part"], 3);
        assert_eq!(seen[1]["omitted"], 5 + 3);
        assert_eq!(seen[1]["events"].as_array().unwrap().len(), 3);

        // The last part is refused with its events: the count is written
        // on its own, in that part's place.
        let (written, seen) = run(3, 5, &|part, d| part == 3 && !empty(d));
        assert_eq!(written, 6);
        assert_eq!(seen.len(), 3);
        let d = &seen[2];
        assert_eq!(
            (d["part"].as_u64(), d["parts"].as_u64()),
            (Some(3), Some(3))
        );
        assert_eq!(d["after_segment"], 4);
        assert!(empty(d));
        assert_eq!(d["omitted"], 5 + 3);

        // The same when nothing was over the limit and it is the only part.
        let (written, seen) = run(1, 0, &|_, d| !empty(d));
        assert_eq!(written, 0);
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0]["omitted"], 3);

        // A journal that takes nothing at all is tried once more and left.
        let (written, seen) = run(2, 1, &|_, _| true);
        assert_eq!(written, 0);
        assert!(seen.is_empty());
    }

    #[test]
    fn a_session_without_any_segment_keeps_its_events_in_bounded_parts() {
        let (_d, j, mut seg) = setup(20, false);
        let id = seg.cfg.session_id;
        // The encoder never produced a keyframe; input kept arriving.
        let n = 40_000;
        for i in 0..n {
            seg.push_event(InputEvent {
                t_hns: i,
                kind: InputEventKind::MouseMove {
                    x: i as i32,
                    y: -(i as i32),
                },
            })
            .unwrap();
        }
        assert!(seg.finish().unwrap().is_none());
        assert!(j.segments(id).unwrap().is_empty());
        let parts = trailing(&j, id);
        assert_eq!(parts.len(), MAX_TRAILING_EVENTS_PARTS);
        let mut next = 0i64;
        for (i, d) in parts.iter().enumerate() {
            assert!(d["after_segment"].is_null());
            assert_eq!(d["part"].as_u64(), Some(i as u64 + 1));
            assert_eq!(d["parts"].as_u64(), Some(parts.len() as u64));
            // Every part is one a server takes (16 KiB of detail).
            assert!(d.to_string().len() <= 16 * 1024, "{}", d.to_string().len());
            assert!(d["events"].to_string().len() <= MAX_TRAILING_EVENTS_BYTES + 2);
            for e in d["events"].as_array().unwrap() {
                assert_eq!(e["t_hns"].as_i64(), Some(next));
                next += 1;
            }
            // What did not fit is counted, on the last part only.
            let last = i + 1 == parts.len();
            assert_eq!(d.get("omitted").is_some(), last);
        }
        assert!(next > 1000 && next < n);
        assert_eq!(parts.last().unwrap()["omitted"].as_i64(), Some(n - next));
    }

    #[test]
    fn a_session_that_ends_with_an_open_segment_writes_no_trailing_events() {
        let (_d, j, mut seg) = setup(20, false);
        let id = seg.cfg.session_id;
        for n in 0..10 {
            seg.push(video(n)).unwrap();
        }
        seg.push_event(InputEvent {
            t_hns: 5 * HNS_PER_SEC,
            kind: InputEventKind::MouseMove { x: 1, y: 1 },
        })
        .unwrap();
        let sealed = seg.finish().unwrap().unwrap();
        assert_eq!(
            std::fs::read_to_string(&sealed.events_path)
                .unwrap()
                .lines()
                .count(),
            1
        );
        assert!(trailing(&j, id).is_empty());
    }

    #[test]
    fn a_short_stall_only_holds_a_frame() {
        // Skipped slots (a busy machine) below the limit do not cut.
        let (_d, j, mut seg) = setup(20, false);
        let id = seg.cfg.session_id;
        for n in (0..45).chain(100..160) {
            seg.push(video(n)).unwrap();
        }
        seg.finish().unwrap().unwrap();
        let rows = j.segments(id).unwrap();
        assert_eq!(rows.len(), 1);
        let p = assert_acceptable(&rows[0]);
        assert_eq!(p.duration_hns / FRAME, 160);
    }

    #[test]
    fn video_stall_rejects_audio_without_side_effects() {
        let (_d, _j, mut seg) = setup(60, true);
        seg.push(video(0)).unwrap();
        // 2 s of audio past the only video frame is fine...
        let mut k = 0;
        while audio(k).dts <= MAX_AUDIO_LEAD {
            seg.push(audio(k)).unwrap();
            k += 1;
        }
        // ...beyond that is a stall, and the sample is not taken.
        let err = seg.push(audio(k)).unwrap_err().to_string();
        assert!(err.contains("video stalled"), "{err}");
        let queued = seg.audio.len();
        assert!(seg.push(audio(k)).is_err());
        assert_eq!(seg.audio.len(), queued);
        // Video resumes (within the time one frame may be held): the same
        // audio sample is accepted.
        seg.push(video(55)).unwrap();
        seg.push(audio(k)).unwrap();
        assert!(seg.finish().unwrap().is_some());
    }

    #[test]
    fn gop_sample_cap_bounds_memory() {
        let (_d, j, mut seg) = setup(60, false);
        let id = seg.cfg.session_id;
        // 3000 frames 1 ms apart, one keyframe: under the time valve, over
        // the sample cap.
        let ms = HNS_PER_SEC / 1000;
        for n in 0..3000i64 {
            let mut v = video(n);
            v.dts = n * ms;
            v.pts = v.dts;
            v.keyframe = n == 0;
            seg.push(v).unwrap();
            assert!(seg.gop.len() <= MAX_GOP_SAMPLES);
        }
        seg.finish().unwrap();
        let p = probe(&j.segments(id).unwrap()[0].path).unwrap();
        assert_eq!(p.video_samples, 3000);
        assert_eq!(p.fragments, 2);
    }

    #[test]
    fn events_follow_their_timestamps_not_arrival() {
        let (_d, j, mut seg) = setup(1, false);
        let id = seg.cfg.session_id;
        let ev = |t: Hns| InputEvent {
            t_hns: t,
            kind: InputEventKind::MouseMove { x: 1, y: 2 },
        };
        // Events arrive well ahead of the video that covers them.
        for n in 0..45 {
            seg.push_event(ev(n * FRAME)).unwrap();
        }
        for n in 0..45 {
            seg.push(video(n)).unwrap();
        }
        seg.finish().unwrap();
        let rows = j.segments(id).unwrap();
        let ts = |i: usize| {
            std::fs::read_to_string(&rows[i].events_path)
                .unwrap()
                .lines()
                .map(|l| serde_json::from_str::<InputEvent>(l).unwrap().t_hns)
                .collect::<Vec<_>>()
        };
        // Each event lies inside its segment's journaled span. Frame 30's
        // dts (9_999_990) is stored as 90_000 ticks, so segment 0 ends at
        // exactly 1 s and the event at 9_999_990 belongs to it.
        let all: Vec<_> = (0..45).map(|n| n * FRAME).collect();
        for (i, r) in rows.iter().enumerate() {
            let info = r.info.as_ref().unwrap();
            for t in ts(i) {
                assert!(t >= info.start_hns || i == 0);
                assert!(t < info.start_hns + info.duration_hns || i == rows.len() - 1);
            }
        }
        assert_eq!(ts(0), all[..31]);
        assert_eq!(ts(1), all[31..]);
    }

    #[test]
    fn existing_files_are_never_overwritten() {
        let (_d, j, mut seg) = setup(60, false);
        let id = seg.cfg.session_id;
        let stray = seg.cfg.dir.join(events_file_name(0));
        std::fs::write(&stray, b"keep me\n").unwrap();
        assert!(seg.push(video(0)).is_err());
        assert_eq!(std::fs::read(&stray).unwrap(), b"keep me\n");
        // The row is tombstoned at once, so recovery leaves the file alone.
        assert_eq!(j.segments(id).unwrap()[0].state, SegmentState::Lost);
        assert!(!seg.cfg.dir.join(segment_file_name(0)).exists());
        crate::recovery::recover(&j).unwrap();
        assert_eq!(std::fs::read(&stray).unwrap(), b"keep me\n");
        assert!(seg
            .push_event(InputEvent {
                t_hns: 0,
                kind: InputEventKind::MouseMove { x: 0, y: 0 },
            })
            .is_err());
    }

    #[test]
    fn empty_samples_are_rejected_without_side_effects() {
        let (_d, _j, mut seg) = setup(60, true);
        let mut v = video(0);
        v.data.clear();
        assert!(seg.push(v).is_err());
        let mut a = audio(0);
        a.data.clear();
        assert!(seg.push(a).is_err());
        seg.push(video(0)).unwrap();
        seg.push(audio(0)).unwrap();
        assert!(seg.finish().unwrap().is_some());
    }

    #[test]
    fn new_resumes_a_stopped_session() {
        let (_d, j, mut seg) = setup(60, false);
        let cfg = seg.cfg.clone();
        seg.push(video(0)).unwrap();
        seg.finish().unwrap();
        assert_eq!(
            j.session(cfg.session_id).unwrap().unwrap().state,
            SessionState::Stopped
        );
        let mut seg = Segmenter::new(cfg.clone(), j.clone()).unwrap();
        assert_eq!(
            j.session(cfg.session_id).unwrap().unwrap().state,
            SessionState::Recording
        );
        assert!(j.prune_verified(0, false).unwrap().is_empty());
        seg.push(video(30)).unwrap();
        assert_eq!(seg.finish().unwrap().unwrap().index, 1);
    }
}
