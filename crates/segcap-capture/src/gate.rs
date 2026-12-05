//! The front door of the segmenter thread.
//!
//! `segcap_core::segmenter::Segmenter::new` needs both track configs, but
//! they become known at different times: the video config (SPS/PPS) only
//! after the encoder produced its first keyframe, the audio config once the
//! AAC encoder is set up (or never, if there is no audio device). Until then
//! samples and events are buffered here, bounded. The gate also enforces the
//! segmenter's strict per-track dts ordering, dropping (and counting) any
//! sample that would violate it instead of failing the whole session.

use anyhow::{bail, Result};
use crossbeam_channel::{SendTimeoutError, Sender};
use segcap_core::media::{AudioTrackConfig, EncodedSample, TrackKind, VideoTrackConfig};
use segcap_core::model::{Hns, InputEvent};
use segcap_core::segmenter::{SealedSegment, Segmenter};
use std::collections::VecDeque;
use std::time::Duration;

/// Messages the capture threads send to the segmenter thread.
#[derive(Debug)]
pub enum SinkMsg {
    VideoConfig(VideoTrackConfig),
    /// `None`: audio was requested but is unavailable (logged by the sender).
    AudioConfig(Option<AudioTrackConfig>),
    Sample(EncodedSample),
    Event(InputEvent),
    /// A producer hit an unrecoverable error; the session is finished cleanly.
    Fatal {
        source: &'static str,
        error: String,
    },
    /// Something noteworthy that is not an error (for example a fallback to
    /// a slower path). Logged to the journal as a session event.
    Notice {
        kind: &'static str,
        detail: serde_json::Value,
    },
}

/// How long a producer waits for the segmenter to accept a message before
/// declaring it stalled. The channel is bounded, so a hung disk would
/// otherwise block producers (and therefore `stop()`) forever.
pub const SEND_TIMEOUT: Duration = Duration::from_secs(5);

/// Send `msg` to the segmenter, failing with "segmenter stalled" if it does
/// not accept the message within `timeout`.
pub fn send_within(tx: &Sender<SinkMsg>, msg: SinkMsg, timeout: Duration) -> Result<()> {
    match tx.send_timeout(msg, timeout) {
        Ok(()) => Ok(()),
        Err(SendTimeoutError::Timeout(_)) => bail!(
            "segmenter stalled: it accepted nothing for {:.1} s (disk hung or far too slow?)",
            timeout.as_secs_f64()
        ),
        Err(SendTimeoutError::Disconnected(_)) => bail!("segmenter thread is gone"),
    }
}

/// `send_within` with the default `SEND_TIMEOUT`.
pub fn send(tx: &Sender<SinkMsg>, msg: SinkMsg) -> Result<()> {
    send_within(tx, msg, SEND_TIMEOUT)
}

/// Report a fatal error without waiting long: if the segmenter is the thing
/// that is stuck, nobody will read it anyway.
pub fn send_fatal(tx: &Sender<SinkMsg>, source: &'static str, error: String) {
    let _ = tx.send_timeout(SinkMsg::Fatal { source, error }, Duration::from_millis(500));
}

/// What the gate needs from a segmenter (a trait so tests can use a fake).
pub trait SegmentSink {
    fn push(&mut self, sample: EncodedSample) -> Result<Option<SealedSegment>>;
    fn push_event(&mut self, event: InputEvent) -> Result<()>;
    fn finish(self) -> Result<Option<SealedSegment>>;
}

impl SegmentSink for Segmenter {
    fn push(&mut self, sample: EncodedSample) -> Result<Option<SealedSegment>> {
        Segmenter::push(self, sample)
    }
    fn push_event(&mut self, event: InputEvent) -> Result<()> {
        Segmenter::push_event(self, event)
    }
    fn finish(self) -> Result<Option<SealedSegment>> {
        Segmenter::finish(self)
    }
}

/// Bounds on what is buffered before the segmenter exists.
pub const MAX_PENDING_SAMPLES: usize = 4096;
pub const MAX_PENDING_EVENTS: usize = 16_384;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct GateCounters {
    /// Samples dropped because their dts did not increase.
    pub out_of_order: u64,
    /// Samples or events dropped because the pre-start buffer was full.
    pub overflow: u64,
}

enum AudioState {
    NotExpected,
    Pending,
    Known(Option<AudioTrackConfig>),
}

pub struct Gate<S, F>
where
    F: FnOnce(VideoTrackConfig, Option<AudioTrackConfig>) -> Result<S>,
{
    factory: Option<F>,
    sink: Option<S>,
    video: Option<VideoTrackConfig>,
    audio: AudioState,
    pending_samples: VecDeque<EncodedSample>,
    pending_events: VecDeque<InputEvent>,
    last_dts: [Option<Hns>; 2],
    counters: GateCounters,
}

fn track_slot(t: TrackKind) -> usize {
    match t {
        TrackKind::Video => 0,
        TrackKind::Audio => 1,
    }
}

impl<S: SegmentSink, F> Gate<S, F>
where
    F: FnOnce(VideoTrackConfig, Option<AudioTrackConfig>) -> Result<S>,
{
    pub fn new(expect_audio: bool, factory: F) -> Self {
        Self {
            factory: Some(factory),
            sink: None,
            video: None,
            audio: if expect_audio {
                AudioState::Pending
            } else {
                AudioState::NotExpected
            },
            pending_samples: VecDeque::new(),
            pending_events: VecDeque::new(),
            last_dts: [None, None],
            counters: GateCounters::default(),
        }
    }

    pub fn counters(&self) -> GateCounters {
        self.counters
    }

    pub fn started(&self) -> bool {
        self.sink.is_some()
    }

    /// Whether the audio track is part of the session (known once started).
    pub fn audio_track(&self) -> Option<bool> {
        match &self.audio {
            AudioState::NotExpected => Some(false),
            AudioState::Pending => None,
            AudioState::Known(c) => Some(c.is_some()),
        }
    }

    /// Handle one message. `Fatal` and `Notice` must be handled by the caller.
    pub fn handle(&mut self, msg: SinkMsg) -> Result<Vec<SealedSegment>> {
        let mut sealed = Vec::new();
        match msg {
            SinkMsg::VideoConfig(v) => {
                if self.video.is_some() || self.sink.is_some() {
                    bail!("video track configuration received twice; SPS/PPS must not change mid-session");
                }
                self.video = Some(v);
                self.try_start(&mut sealed)?;
            }
            SinkMsg::AudioConfig(a) => {
                if matches!(self.audio, AudioState::Pending) {
                    self.audio = AudioState::Known(a);
                    self.try_start(&mut sealed)?;
                }
            }
            SinkMsg::Sample(s) => {
                if s.track == TrackKind::Audio && self.audio_track() == Some(false) {
                    return Ok(sealed);
                }
                let slot = track_slot(s.track);
                if self.last_dts[slot].is_some_and(|last| s.dts <= last) {
                    self.counters.out_of_order += 1;
                    tracing::warn!(
                        track = ?s.track,
                        dts = s.dts,
                        last = self.last_dts[slot],
                        "dropping sample whose dts does not increase"
                    );
                    return Ok(sealed);
                }
                self.last_dts[slot] = Some(s.dts);
                match self.sink.as_mut() {
                    Some(sink) => sealed.extend(sink.push(s)?),
                    None => {
                        if self.pending_samples.len() >= MAX_PENDING_SAMPLES {
                            if s.track == TrackKind::Video {
                                bail!(
                                    "{MAX_PENDING_SAMPLES} samples buffered but the segmenter could \
                                     not start: audio configuration never arrived"
                                );
                            }
                            self.counters.overflow += 1;
                            self.pending_samples.pop_front();
                        }
                        self.pending_samples.push_back(s);
                    }
                }
            }
            SinkMsg::Event(e) => match self.sink.as_mut() {
                Some(sink) => sink.push_event(e)?,
                None => {
                    if self.pending_events.len() >= MAX_PENDING_EVENTS {
                        self.counters.overflow += 1;
                        self.pending_events.pop_front();
                    }
                    self.pending_events.push_back(e);
                }
            },
            SinkMsg::Fatal { .. } | SinkMsg::Notice { .. } => {
                bail!("Gate::handle does not handle Fatal or Notice messages")
            }
        }
        Ok(sealed)
    }

    fn try_start(&mut self, sealed: &mut Vec<SealedSegment>) -> Result<()> {
        let audio = match &self.audio {
            AudioState::Pending => return Ok(()),
            AudioState::NotExpected => None,
            AudioState::Known(a) => a.clone(),
        };
        let Some(video) = self.video.clone() else {
            return Ok(());
        };
        let Some(factory) = self.factory.take() else {
            return Ok(());
        };
        let has_audio = audio.is_some();
        let mut sink = factory(video, audio)?;
        // Flush in dts order so the segmenter sees a natural interleave.
        let mut samples: Vec<EncodedSample> = self.pending_samples.drain(..).collect();
        samples.sort_by_key(|s| s.dts);
        for s in samples {
            if s.track == TrackKind::Audio && !has_audio {
                continue;
            }
            sealed.extend(sink.push(s)?);
        }
        for e in self.pending_events.drain(..) {
            sink.push_event(e)?;
        }
        self.sink = Some(sink);
        Ok(())
    }

    /// Seal the last segment. If the segmenter never started (no video
    /// config arrived) nothing was written and buffered data is discarded.
    pub fn finish(mut self) -> Result<Vec<SealedSegment>> {
        match self.sink.take() {
            Some(sink) => Ok(sink.finish()?.into_iter().collect()),
            None => {
                if !self.pending_samples.is_empty() || !self.pending_events.is_empty() {
                    tracing::warn!(
                        samples = self.pending_samples.len(),
                        events = self.pending_events.len(),
                        "session ended before the first video keyframe; discarding buffered data"
                    );
                }
                Ok(Vec::new())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn send_times_out_when_the_segmenter_stalls() {
        let (tx, rx) = crossbeam_channel::bounded(1);
        send_within(&tx, SinkMsg::AudioConfig(None), Duration::from_millis(10)).unwrap();
        let err = send_within(&tx, SinkMsg::AudioConfig(None), Duration::from_millis(20))
            .unwrap_err()
            .to_string();
        assert!(err.contains("segmenter stalled"), "{err}");
        // send_fatal must not block either.
        let t = std::time::Instant::now();
        send_fatal(&tx, "video", "x".into());
        assert!(t.elapsed() < Duration::from_secs(2));
        drop(rx);
        let err = send(&tx, SinkMsg::AudioConfig(None))
            .unwrap_err()
            .to_string();
        assert!(err.contains("gone"), "{err}");
    }
    use segcap_core::model::InputEventKind;
    use std::cell::RefCell;
    use std::path::PathBuf;
    use std::rc::Rc;

    #[derive(Default)]
    struct Log {
        created_with_audio: Option<bool>,
        pushed: Vec<(TrackKind, Hns)>,
        events: Vec<Hns>,
        finished: bool,
    }

    struct Fake(Rc<RefCell<Log>>);

    impl SegmentSink for Fake {
        fn push(&mut self, s: EncodedSample) -> Result<Option<SealedSegment>> {
            self.0.borrow_mut().pushed.push((s.track, s.dts));
            Ok(None)
        }
        fn push_event(&mut self, e: InputEvent) -> Result<()> {
            self.0.borrow_mut().events.push(e.t_hns);
            Ok(())
        }
        fn finish(self) -> Result<Option<SealedSegment>> {
            self.0.borrow_mut().finished = true;
            Ok(Some(SealedSegment {
                index: 0,
                path: PathBuf::from("seg_000000.mp4"),
                events_path: PathBuf::from("seg_000000.events.jsonl"),
            }))
        }
    }

    fn vcfg() -> VideoTrackConfig {
        VideoTrackConfig {
            width: 64,
            height: 64,
            fps: 30,
            sps: vec![0x67],
            pps: vec![0x68],
        }
    }

    fn acfg() -> AudioTrackConfig {
        AudioTrackConfig {
            sample_rate: 48_000,
            channels: 2,
            audio_specific_config: vec![0x11, 0x90],
        }
    }

    fn sample(track: TrackKind, t: Hns) -> SinkMsg {
        SinkMsg::Sample(EncodedSample {
            track,
            pts: t,
            dts: t,
            duration: 0,
            keyframe: true,
            data: vec![1],
        })
    }

    fn event(t: Hns) -> SinkMsg {
        SinkMsg::Event(InputEvent {
            t_hns: t,
            kind: InputEventKind::InputLogging { enabled: true },
        })
    }

    #[allow(clippy::type_complexity)]
    fn gate(
        expect_audio: bool,
        log: &Rc<RefCell<Log>>,
    ) -> Gate<Fake, impl FnOnce(VideoTrackConfig, Option<AudioTrackConfig>) -> Result<Fake>> {
        let l = log.clone();
        Gate::new(expect_audio, move |_v, a| {
            l.borrow_mut().created_with_audio = Some(a.is_some());
            Ok(Fake(l))
        })
    }

    #[test]
    fn audio_buffered_until_video_config() {
        let log = Rc::new(RefCell::new(Log::default()));
        let mut g = gate(true, &log);
        g.handle(SinkMsg::AudioConfig(Some(acfg()))).unwrap();
        g.handle(sample(TrackKind::Audio, 0)).unwrap();
        g.handle(event(5)).unwrap();
        g.handle(sample(TrackKind::Audio, 213_333)).unwrap();
        assert!(!g.started());
        assert!(log.borrow().pushed.is_empty());
        g.handle(SinkMsg::VideoConfig(vcfg())).unwrap();
        assert!(g.started());
        g.handle(sample(TrackKind::Video, 100_000)).unwrap();
        let l = log.borrow();
        assert_eq!(l.created_with_audio, Some(true));
        assert_eq!(
            l.pushed,
            vec![
                (TrackKind::Audio, 0),
                (TrackKind::Audio, 213_333),
                (TrackKind::Video, 100_000)
            ]
        );
        assert_eq!(l.events, vec![5]);
    }

    #[test]
    fn waits_for_audio_decision_and_drops_audio_if_unavailable() {
        let log = Rc::new(RefCell::new(Log::default()));
        let mut g = gate(true, &log);
        g.handle(SinkMsg::VideoConfig(vcfg())).unwrap();
        g.handle(sample(TrackKind::Video, 0)).unwrap();
        assert!(!g.started());
        g.handle(SinkMsg::AudioConfig(None)).unwrap();
        assert!(g.started());
        g.handle(sample(TrackKind::Audio, 10)).unwrap();
        assert_eq!(log.borrow().created_with_audio, Some(false));
        assert_eq!(log.borrow().pushed, vec![(TrackKind::Video, 0)]);
        let sealed = g.finish().unwrap();
        assert_eq!(sealed.len(), 1);
        assert!(log.borrow().finished);
    }

    #[test]
    fn non_increasing_dts_is_dropped() {
        let log = Rc::new(RefCell::new(Log::default()));
        let mut g = gate(false, &log);
        g.handle(SinkMsg::VideoConfig(vcfg())).unwrap();
        g.handle(sample(TrackKind::Video, 10)).unwrap();
        g.handle(sample(TrackKind::Video, 10)).unwrap();
        g.handle(sample(TrackKind::Video, 5)).unwrap();
        g.handle(sample(TrackKind::Video, 11)).unwrap();
        assert_eq!(g.counters().out_of_order, 2);
        assert_eq!(
            log.borrow().pushed,
            vec![(TrackKind::Video, 10), (TrackKind::Video, 11)]
        );
    }

    #[test]
    fn second_video_config_is_an_error() {
        let log = Rc::new(RefCell::new(Log::default()));
        let mut g = gate(false, &log);
        g.handle(SinkMsg::VideoConfig(vcfg())).unwrap();
        assert!(g.handle(SinkMsg::VideoConfig(vcfg())).is_err());
    }

    #[test]
    fn finish_without_start_discards() {
        let log = Rc::new(RefCell::new(Log::default()));
        let mut g = gate(false, &log);
        g.handle(event(1)).unwrap();
        assert!(g.finish().unwrap().is_empty());
        assert!(!log.borrow().finished);
    }

    #[test]
    fn pre_start_audio_buffer_is_bounded() {
        let log = Rc::new(RefCell::new(Log::default()));
        let mut g = gate(true, &log);
        g.handle(SinkMsg::AudioConfig(Some(acfg()))).unwrap();
        for k in 0..(MAX_PENDING_SAMPLES as i64 + 10) {
            g.handle(sample(TrackKind::Audio, k)).unwrap();
        }
        assert_eq!(g.counters().overflow, 10);
        g.handle(SinkMsg::VideoConfig(vcfg())).unwrap();
        let l = log.borrow();
        assert_eq!(l.pushed.len(), MAX_PENDING_SAMPLES);
        assert_eq!(l.pushed[0], (TrackKind::Audio, 10));
    }
}
