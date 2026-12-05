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
//!   side repeats the last frame when the screen is static. Audio is only
//!   written together with video, so while video stalls audio piles up.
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
//!   keyframe, held audio older than the keyframe is dropped, so every
//!   segment starts with video.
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
//! - `new` first puts the session (back) into `Recording`, in the same
//!   journal transaction that picks the next segment index, so a session
//!   being resumed cannot be pruned underneath the recorder.
//! - `finish` seals the last segment and marks the session `Stopped`.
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
//!   segments tile the timeline with no holes. Where no next sample is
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
    events_file_name, segment_file_name, Hns, InputEvent, SegmentIndex, SegmentInfo, SessionId,
    SessionState, HNS_PER_SEC,
};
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
    pending_events: VecDeque<InputEvent>,
    events_dropped: u64,
    nominal_video_hns: Hns,
    failed: bool,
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
            pending_events: VecDeque::new(),
            events_dropped: 0,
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
                self.push_audio(sample);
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
        let Some(seg_start) = self.current.as_ref().map(|s| s.start_hns) else {
            if !sample.keyframe {
                return Ok(None); // cannot start decoding here
            }
            self.media_start = Some(sample.dts);
            self.audio.retain(|a| a.dts >= sample.dts);
            self.open_segment(sample.dts)?;
            self.gop_bytes = sample.data.len();
            self.gop.push(sample);
            return Ok(None);
        };
        let valve = self.gop.first().is_some_and(|f| {
            sample.dts - f.dts >= MAX_FRAGMENT_SPAN
                || self.gop.len() >= MAX_GOP_SAMPLES
                || self.gop_bytes >= MAX_GOP_BYTES
        });
        let mut sealed = None;
        if sample.keyframe || valve {
            self.flush_gop(Some(sample.dts))?;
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
        if self.pending_events.len() >= MAX_PENDING_EVENTS {
            self.pending_events.pop_front();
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
        self.flush_gop(None)?;
        if self.current.is_none() && !self.pending_events.is_empty() {
            tracing::warn!(
                count = self.pending_events.len(),
                "no segment was recorded; dropping queued input events"
            );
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
                        tracing::warn!(error = %rm, "could not remove {}", path.display());
                    }
                    self.abandon_colliding(index, &events_path);
                }
                return Err(e);
            }
        };
        fsutil::sync_dir(&self.cfg.dir)?;
        self.current = Some(OpenSegment {
            index,
            path,
            events_path,
            writer,
            events: BufWriter::new(file),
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
        tracing::error!(index, "{reason}");
        if let Err(e) = self
            .journal
            .mark_lost_with_event(self.cfg.session_id, index, &reason)
        {
            tracing::warn!(error = %e, index, "could not tombstone the colliding segment");
        }
    }

    /// Write the buffered GOP plus the audio before `next_video_dts` as one
    /// fragment, then the events before it. `None` (end of recording)
    /// takes all buffered audio and events.
    fn flush_gop(&mut self, next_video_dts: Option<Hns>) -> anyhow::Result<()> {
        if self.gop.is_empty() {
            return Ok(());
        }
        let Some(seg) = self.current.as_mut() else {
            bail!("internal error: buffered video but no open segment");
        };
        let mut samples = std::mem::take(&mut self.gop);
        self.gop_bytes = 0;
        if let Some(last) = samples.last_mut() {
            if let Some(next) = next_video_dts {
                // Exact gap to the next keyframe, so segments tile with no holes.
                last.duration = next - last.dts;
            } else if last.duration <= 0 {
                last.duration = self.nominal_video_hns;
            }
        }
        let n_audio = match next_video_dts {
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

        let n_events = match next_video_dts {
            Some(b) => self
                .pending_events
                .iter()
                // The boundary as the file records it (90 kHz ticks), so an
                // event always falls inside its segment's journaled span.
                .take_while(|e| e.t_hns < quantize_hns(b))
                .count(),
            None => self.pending_events.len(),
        };
        if n_events > 0 {
            for e in self.pending_events.drain(..n_events) {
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
        // Video resumes: the same audio sample is accepted.
        seg.push(video(70)).unwrap();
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
