//! Turns a stream of encoded samples into crash-safe segment files.
//!
//! CONTRACT (used by segcap-capture and the simulator; keep signatures stable):
//! - `Segmenter::new` takes the session dir, an open `Journal`, track configs.
//! - `push` accepts samples in roughly increasing dts order per track
//!   (video and audio may interleave arbitrarily; the segmenter buffers audio
//!   so each fragment carries the audio that overlaps its video span).
//! - Within each track, dts must be strictly increasing and non-negative:
//!   `push` returns an error for a video sample whose dts is not greater than
//!   the previous video dts, and likewise for audio. A rejected sample changes
//!   nothing, so the caller may log it and keep pushing.
//! - Until the first video keyframe arrives, video and audio samples are
//!   dropped (a decoder cannot start without an IDR). Audio older than that
//!   first keyframe is dropped as well, so every segment starts with video.
//! - A new segment starts at the first video keyframe at or after
//!   `segment_target` since the current segment began. A new fragment
//!   (moof+mdat) starts at every video keyframe, so a crash loses at most one
//!   GOP. Encoders are configured with GOP = 1 second.
//! - Every completed fragment is written and flushed before `push` returns,
//!   so a killed process leaves a file truncatable to its last full fragment.
//! - `push_event` appends an input event to the current segment's sidecar.
//! - `finish` seals the last segment and marks the session `Stopped`.
//!
//! Implementation notes
//! - Order of durable operations per segment: journal `begin_segment`, then
//!   create the files, then (at seal) fsync the files and the directory,
//!   then journal `seal_segment`. Recovery relies on this order.
//! - Sample durations: within a fragment each sample lasts until the next
//!   sample of its track. The last video sample of a GOP is given the exact
//!   gap to the keyframe that closes the GOP, so fragments and segments tile
//!   the timeline with no holes. Where no next sample is known (end of
//!   recording) the nominal frame duration or 1024 AAC samples is used.
//! - If a write fails (disk full, device gone), the segmenter refuses
//!   further input. The journal still says `recording`, so the next start's
//!   crash recovery salvages everything up to the last whole fragment.
//! - The SHA-256 is computed while writing, so sealing never re-reads the file.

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

/// Events pushed before the first keyframe are held in memory up to this
/// many, then the oldest are dropped.
const MAX_PENDING_EVENTS: usize = 100_000;

struct OpenSegment {
    index: SegmentIndex,
    path: PathBuf,
    events_path: PathBuf,
    writer: Fmp4Writer,
    events: BufWriter<File>,
    /// dts of the keyframe that opened the segment.
    start_hns: Hns,
    /// End of the last video sample written.
    end_hns: Hns,
}

pub struct Segmenter {
    cfg: SegmenterConfig,
    journal: Journal,
    current: Option<OpenSegment>,
    next_index: SegmentIndex,
    /// Video samples of the GOP being collected; starts with a keyframe
    /// (unless the safety valve cut the previous fragment).
    gop: Vec<EncodedSample>,
    /// Audio waiting for the video fragment that covers it.
    audio: VecDeque<EncodedSample>,
    last_video_dts: Option<Hns>,
    last_audio_dts: Option<Hns>,
    /// dts of the first keyframe: the start of recorded media.
    media_start: Option<Hns>,
    pending_events: VecDeque<InputEvent>,
    nominal_video_hns: Hns,
    failed: bool,
}

impl Segmenter {
    pub fn new(cfg: SegmenterConfig, journal: Journal) -> anyhow::Result<Self> {
        ensure!(cfg.segment_target > 0, "segment_target must be positive");
        ensure!(cfg.video.fps > 0, "video fps must be positive");
        ensure!(
            journal.session(cfg.session_id)?.is_some(),
            "session {} is not in the journal",
            cfg.session_id
        );
        std::fs::create_dir_all(&cfg.dir)
            .with_context(|| format!("create session dir {}", cfg.dir.display()))?;
        // Resume numbering after any segments already journaled for this
        // session, so a restarted segmenter never collides with them.
        let next_index = journal
            .segments(cfg.session_id)?
            .last()
            .map_or(0, |s| s.index + 1);
        Ok(Self {
            nominal_video_hns: HNS_PER_SEC / Hns::from(cfg.video.fps),
            cfg,
            journal,
            current: None,
            next_index,
            gop: Vec::new(),
            audio: VecDeque::new(),
            last_video_dts: None,
            last_audio_dts: None,
            media_start: None,
            pending_events: VecDeque::new(),
            failed: false,
        })
    }

    /// Returns `Some` when this push sealed a segment.
    pub fn push(&mut self, sample: EncodedSample) -> anyhow::Result<Option<SealedSegment>> {
        ensure!(
            !self.failed,
            "segmenter stopped after an earlier write error"
        );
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

    fn push_video(&mut self, sample: EncodedSample) -> anyhow::Result<Option<SealedSegment>> {
        let Some(seg_start) = self.current.as_ref().map(|s| s.start_hns) else {
            if !sample.keyframe {
                return Ok(None); // cannot start decoding here
            }
            self.media_start = Some(sample.dts);
            self.audio.retain(|a| a.dts >= sample.dts);
            self.open_segment(sample.dts)?;
            self.gop.push(sample);
            return Ok(None);
        };
        let span_exceeded = self
            .gop
            .first()
            .is_some_and(|f| sample.dts - f.dts >= MAX_FRAGMENT_SPAN);
        let mut sealed = None;
        if sample.keyframe || span_exceeded {
            self.flush_gop(Some(sample.dts))?;
            // Half a frame of tolerance: timestamps quantized to HNS put
            // "exactly target" a few units early (30 frames of 333_333).
            let elapsed = sample.dts - seg_start + self.nominal_video_hns / 2;
            if sample.keyframe && elapsed >= self.cfg.segment_target {
                sealed = Some(self.seal_current()?);
                self.open_segment(sample.dts)?;
            }
        }
        self.gop.push(sample);
        Ok(sealed)
    }

    fn push_audio(&mut self, sample: EncodedSample) {
        match self.media_start {
            Some(start) if sample.dts >= start => self.audio.push_back(sample),
            _ => {} // before the first keyframe: nothing to attach it to
        }
    }

    pub fn push_event(&mut self, event: InputEvent) -> anyhow::Result<()> {
        match self.current.as_mut() {
            Some(seg) => write_event(&mut seg.events, &event),
            None => {
                if self.pending_events.len() >= MAX_PENDING_EVENTS {
                    self.pending_events.pop_front();
                }
                self.pending_events.push_back(event);
                Ok(())
            }
        }
    }

    /// Seal the open segment and mark the session stopped.
    pub fn finish(mut self) -> anyhow::Result<Option<SealedSegment>> {
        // After a write failure the open segment cannot be sealed safely;
        // leave the session `recording` so crash recovery salvages it.
        ensure!(
            !self.failed,
            "segmenter stopped after an earlier write error"
        );
        self.flush_gop(None)?;
        let sealed = match self.current {
            Some(_) => Some(self.seal_current()?),
            None => None,
        };
        self.journal
            .set_session_state(self.cfg.session_id, SessionState::Stopped)?;
        Ok(sealed)
    }

    /// Start segment `next_index` at `start_hns`: journal row first, then files.
    fn open_segment(&mut self, start_hns: Hns) -> anyhow::Result<()> {
        let index = self.next_index;
        let path = self.cfg.dir.join(segment_file_name(index));
        let events_path = self.cfg.dir.join(events_file_name(index));
        self.journal
            .begin_segment(self.cfg.session_id, index, &path, &events_path)?;
        self.next_index += 1;
        let writer = Fmp4Writer::create(&path, &self.cfg.video, self.cfg.audio.as_ref())?;
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&events_path)
            .with_context(|| format!("create {}", events_path.display()))?;
        let mut events = BufWriter::new(file);
        for e in self.pending_events.drain(..) {
            write_event(&mut events, &e)?;
        }
        self.current = Some(OpenSegment {
            index,
            path,
            events_path,
            writer,
            events,
            start_hns,
            end_hns: start_hns,
        });
        Ok(())
    }

    /// Write the buffered GOP plus the audio before `next_video_dts` as one
    /// fragment. `None` (end of recording) takes all buffered audio.
    fn flush_gop(&mut self, next_video_dts: Option<Hns>) -> anyhow::Result<()> {
        if self.gop.is_empty() {
            return Ok(());
        }
        let Some(seg) = self.current.as_mut() else {
            bail!("internal error: buffered video but no open segment");
        };
        let mut samples = std::mem::take(&mut self.gop);
        let video_end = {
            let Some(last) = samples.last_mut() else {
                unreachable!("gop checked non-empty")
            };
            if let Some(next) = next_video_dts {
                // Exact gap to the next keyframe, so segments tile with no holes.
                last.duration = next - last.dts;
            } else if last.duration <= 0 {
                last.duration = self.nominal_video_hns;
            }
            last.dts + last.duration
        };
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
        // Events up to this point become visible together with the video.
        seg.events
            .flush()
            .with_context(|| format!("flush {}", seg.events_path.display()))?;
        seg.end_hns = video_end;
        Ok(())
    }

    /// Close, fsync, hash and journal the open segment.
    fn seal_current(&mut self) -> anyhow::Result<SealedSegment> {
        let Some(seg) = self.current.take() else {
            bail!("internal error: no open segment to seal");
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
        // Make the new directory entries durable before the journal says sealed.
        fsutil::sync_dir(&self.cfg.dir)?;
        self.journal.seal_segment(&SegmentInfo {
            session_id: self.cfg.session_id,
            index: seg.index,
            start_hns: seg.start_hns,
            duration_hns: seg.end_hns - seg.start_hns,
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
        let journal = Journal::open(&dir.path().join("journal.db")).unwrap();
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
            assert!((p.start_hns - info.start_hns).abs() <= 112);
            assert!((p.duration_hns - info.duration_hns).abs() <= 112);
            assert!(p.audio_samples > 0);
            frames += p.video_samples;
        }
        assert_eq!(frames, 30 * 7 + 5);
        // 2 s target with 1 s GOPs: 60 frames per full segment.
        assert_eq!(rows[0].info.as_ref().unwrap().duration_hns, 60 * FRAME);
        assert_eq!(probe(&rows[0].path).unwrap().fragments, 2);
    }

    #[test]
    fn drops_until_first_keyframe() {
        let (_d, j, mut seg) = setup(60, true);
        let id = seg.cfg.session_id;
        // Audio and P-frames before the first IDR are dropped.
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
        assert_eq!(r.info.as_ref().unwrap().start_hns, 30 * FRAME);
        let p = probe(&r.path).unwrap();
        assert_eq!(p.video_samples, 40);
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
}
