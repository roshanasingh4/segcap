//! The capture + convert + encode thread.
//!
//! Owns the D3D11 device, the frame source, the converter and the encoder.
//! Driven by the session clock at a constant frame rate (see `pacing`); every
//! `fps`-th submitted frame is a forced IDR, so a static screen still yields
//! one keyframe per second, as the segmenter requires.
//!
//! Device loss (`DXGI_ERROR_DEVICE_REMOVED/RESET`: driver update, TDR, GPU
//! unplugged) rebuilds device, source, converter and encoder with identical
//! settings and forces a keyframe. If the new encoder's SPS/PPS differ from
//! the session's, the session is stopped cleanly with an error instead of
//! writing a stream that no longer matches its init segment.

use crate::clock::SessionClock;
use crate::config::{CaptureMethod, EncoderPreference, MonitorSelector};
use crate::convert::{Converter, VideoFrame};
use crate::d3d::{self, MonitorInfo, D3D};
use crate::encoder::{EncodedFrame, EncoderSettings, VideoEncoder};
use crate::gate::SinkMsg;
use crate::geometry::{default_bitrate, default_output_size};
use crate::pacing::{decide, FramePacer, SlotAction};
use crate::source::{self, FrameSource};
use crate::stats::Counters;
use crate::winerr::is_device_lost;
use crate::EncoderInfo;
use anyhow::{bail, Context, Result};
use crossbeam_channel::{Receiver, Sender};
use segcap_core::media::{
    annexb_to_avcc, split_annexb, EncodedSample, TrackKind, VideoTrackConfig,
};
use std::sync::atomic::{
    AtomicBool,
    Ordering::{Acquire, Relaxed},
};
use std::sync::Arc;
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct VideoSettings {
    pub monitor: MonitorSelector,
    pub method: CaptureMethod,
    pub fps: u32,
    pub bitrate: Option<u32>,
    pub output_size: Option<(u32, u32)>,
    pub pref: EncoderPreference,
}

/// Reported to `Recorder::start` once the stack is up.
#[derive(Debug, Clone)]
pub struct VideoReady {
    pub encoder: EncoderInfo,
    pub width: u32,
    pub height: u32,
    pub capture_method: &'static str,
    pub monitor: MonitorInfo,
}

struct Stack {
    _d3d: D3D,
    source: Box<dyn FrameSource>,
    converter: Converter,
    encoder: VideoEncoder,
}

fn build(s: &VideoSettings, fixed: Option<(u32, u32)>) -> Result<(Stack, VideoReady)> {
    let monitor = d3d::select_monitor(s.monitor)?;
    let dev = d3d::create_device(&monitor.adapter, &monitor.adapter_info)?;
    let (w, h) = fixed
        .or(s.output_size)
        .unwrap_or_else(|| default_output_size(monitor.info.width, monitor.info.height));
    let source = source::open(s.method, &monitor, &dev)?;
    let converter = Converter::new(&dev, w, h, s.fps, true)?;
    let enc_settings = EncoderSettings {
        width: w,
        height: h,
        fps: s.fps,
        bitrate: s.bitrate.unwrap_or_else(|| default_bitrate(w, h, s.fps)),
        pref: s.pref,
    };
    let encoder = VideoEncoder::create(&dev, &enc_settings, converter.is_gpu())?;
    let ready = VideoReady {
        encoder: encoder.info().clone(),
        width: w,
        height: h,
        capture_method: source.name(),
        monitor: monitor.info.clone(),
    };
    tracing::info!(
        monitor = %monitor.info.device_name,
        monitor_size = format_args!("{}x{}", monitor.info.width, monitor.info.height),
        adapter = %monitor.adapter_info.name,
        capture_method = source.name(),
        converter = if converter.is_gpu() { "d3d11_video_processor" } else { "cpu" },
        encoder = %encoder.info().name,
        hardware = encoder.info().hardware,
        output = format_args!("{w}x{h}@{}", s.fps),
        bitrate = enc_settings.bitrate,
        "video pipeline ready"
    );
    Ok((
        Stack {
            _d3d: dev,
            source,
            converter,
            encoder,
        },
        ready,
    ))
}

pub struct VideoThread {
    pub settings: VideoSettings,
    pub tx: Sender<SinkMsg>,
    pub stop: Arc<AtomicBool>,
    pub counters: Arc<Counters>,
}

/// Session-level state that survives a device rebuild.
struct Session {
    width: u32,
    height: u32,
    fps: u32,
    params: Option<(Vec<u8>, Vec<u8>)>,
    /// Frames submitted since the last (re)build; IDR when `% fps == 0`.
    submitted: u64,
    last_pts: Option<i64>,
}

const MAX_DEVICE_RECOVERIES: u32 = 3;

impl VideoThread {
    pub fn run(self, ready: Sender<Result<VideoReady>>, go: Receiver<SessionClock>) {
        let _com = match crate::winerr::ComGuard::mta() {
            Ok(c) => c,
            Err(e) => {
                let _ = ready.send(Err(e));
                return;
            }
        };
        let (stack, info) = match build(&self.settings, None) {
            Ok(v) => v,
            Err(e) => {
                let _ = ready.send(Err(e));
                return;
            }
        };
        let (w, h) = (info.width, info.height);
        let _ = ready.send(Ok(info));
        let Ok(clock) = go.recv() else { return };
        let mut session = Session {
            width: w,
            height: h,
            fps: self.settings.fps,
            params: None,
            submitted: 0,
            last_pts: None,
        };
        if let Err(e) = self.capture_loop(stack, clock, &mut session) {
            let msg = format!("{e:#}");
            tracing::error!(error = %msg, "video pipeline failed; stopping the session");
            self.counters.set_error(msg.clone());
            let _ = self.tx.send(SinkMsg::Fatal {
                source: "video",
                error: msg,
            });
        }
    }

    fn capture_loop(
        &self,
        mut stack: Stack,
        clock: SessionClock,
        session: &mut Session,
    ) -> Result<()> {
        let fps = self.settings.fps;
        let mut pacer = FramePacer::new(fps, clock.now());
        let mut last: Option<VideoFrame> = None;
        let mut recoveries = 0u32;
        let mut behind_logged = false;
        while !self.stop.load(Acquire) {
            let wait = pacer.next_deadline() - clock.now();
            if wait > 0 {
                std::thread::sleep(Duration::from_nanos(wait as u64 * 100));
                continue;
            }
            let tick = pacer.on_tick(clock.now());
            if tick.skipped > 0 {
                self.counters.slots_skipped.fetch_add(tick.skipped, Relaxed);
                if !behind_logged {
                    tracing::warn!(skipped = tick.skipped, encoder = %stack.encoder.info().name, "pipeline fell behind the target frame rate; skipping slots (consider a lower --fps)");
                    behind_logged = true;
                }
            }
            let step = self.step(
                &mut stack,
                &clock,
                &mut last,
                tick.pts,
                tick.duration,
                session,
            );
            match step {
                Ok(()) => {}
                Err(e) if is_device_lost(&e) && recoveries < MAX_DEVICE_RECOVERIES => {
                    recoveries += 1;
                    self.counters.device_recoveries.fetch_add(1, Relaxed);
                    tracing::warn!(error = %format!("{e:#}"), attempt = recoveries, "D3D device lost; rebuilding capture, converter and encoder with identical settings");
                    drop(stack);
                    last = None;
                    std::thread::sleep(Duration::from_millis(500));
                    let (s, info) = build(&self.settings, Some((session.width, session.height)))
                        .context("rebuilding the video pipeline after device loss")?;
                    tracing::info!(encoder = %info.encoder.name, "video pipeline rebuilt after device loss");
                    *self
                        .counters
                        .encoder
                        .lock()
                        .unwrap_or_else(|p| p.into_inner()) = Some(info.encoder);
                    stack = s;
                    session.submitted = 0; // next frame is a forced IDR
                }
                Err(e) => return Err(e),
            }
        }
        let outs = stack
            .encoder
            .drain()
            .context("draining the video encoder")?;
        for o in outs {
            self.deliver(o, &stack.encoder, session)?;
        }
        Ok(())
    }

    fn step(
        &self,
        stack: &mut Stack,
        clock: &SessionClock,
        last: &mut Option<VideoFrame>,
        pts: i64,
        duration: i64,
        session: &mut Session,
    ) -> Result<()> {
        let (frame, arrived) = stack.source.poll(clock)?;
        self.counters
            .frames_captured
            .fetch_add(arrived as u64, Relaxed);
        let vf = match decide(arrived, last.is_some()) {
            SlotAction::Wait => return Ok(()),
            SlotAction::EncodeNew { dropped } => {
                self.counters
                    .frames_dropped
                    .fetch_add(dropped as u64, Relaxed);
                let frame = frame.context("source reported frames but returned none")?;
                tracing::trace!(
                    capture_age_hns = clock.now() - frame.timestamp,
                    "frame selected for slot"
                );
                let vf = stack.converter.convert(&frame)?;
                drop(frame); // return the capture buffer promptly
                *last = Some(vf.clone());
                vf
            }
            SlotAction::Duplicate => {
                self.counters.frames_duplicated.fetch_add(1, Relaxed);
                last.clone().context("duplicate without a previous frame")?
            }
        };
        let force = session.submitted.is_multiple_of(session.fps as u64);
        let outs = stack.encoder.encode(&vf, pts, duration, force)?;
        session.submitted += 1;
        for o in outs {
            self.deliver(o, &stack.encoder, session)?;
        }
        Ok(())
    }

    fn deliver(
        &self,
        out: EncodedFrame,
        encoder: &VideoEncoder,
        session: &mut Session,
    ) -> Result<()> {
        let au = match annexb_to_avcc(&out.annexb) {
            Ok(au) => au,
            Err(e) => {
                let head: String = out
                    .annexb
                    .iter()
                    .take(16)
                    .map(|b| format!("{b:02x} "))
                    .collect();
                tracing::error!(first_bytes = %head.trim_end(), encoder = %encoder.info().name, "encoder output is not Annex B");
                bail!(
                    "encoder {} produced output that is not Annex B ({e}); first bytes: {}. segcap expects start-code delimited H.264",
                    encoder.info().name,
                    head.trim_end()
                );
            }
        };
        if session.last_pts.is_some_and(|p| out.pts <= p) {
            tracing::warn!(
                pts = out.pts,
                last = session.last_pts,
                "encoder returned a non-increasing timestamp; dropping access unit"
            );
            return Ok(());
        }
        match &session.params {
            None => {
                if !out.keyframe {
                    tracing::warn!(
                        pts = out.pts,
                        "dropping non-keyframe output before the first IDR"
                    );
                    return Ok(());
                }
                let (sps, pps) = match (au.sps.clone(), au.pps.clone()) {
                    (Some(s), Some(p)) => (s, p),
                    _ => params_from_header(encoder.sequence_header())
                        .context("the first keyframe carries no SPS/PPS and the encoder publishes no MF_MT_MPEG_SEQUENCE_HEADER")?,
                };
                tracing::info!(
                    sps = %hex(&sps),
                    pps = %hex(&pps),
                    profile_idc = sps.get(1).copied().unwrap_or(0),
                    level_idc = sps.get(3).copied().unwrap_or(0),
                    "H.264 parameter sets"
                );
                session.params = Some((sps.clone(), pps.clone()));
                self.tx
                    .send(SinkMsg::VideoConfig(VideoTrackConfig {
                        width: session.width,
                        height: session.height,
                        fps: session.fps,
                        sps,
                        pps,
                    }))
                    .map_err(|_| anyhow::anyhow!("segmenter thread is gone"))?;
            }
            Some((sps, pps)) => {
                let changed = au.sps.as_ref().is_some_and(|s| s != sps)
                    || au.pps.as_ref().is_some_and(|p| p != pps);
                if changed {
                    bail!(
                        "encoder {} emitted different SPS/PPS mid-session (after a device rebuild?); \
                         stopping cleanly rather than writing a stream that does not match the init segment",
                        encoder.info().name
                    );
                }
            }
        }
        session.last_pts = Some(out.pts);
        self.counters.frames_encoded.fetch_add(1, Relaxed);
        self.counters
            .video_bytes
            .fetch_add(au.data.len() as u64, Relaxed);
        if out.keyframe {
            self.counters.keyframes.fetch_add(1, Relaxed);
        }
        let sample = EncodedSample {
            track: TrackKind::Video,
            pts: out.pts,
            dts: out.pts,
            duration: out.duration,
            keyframe: out.keyframe,
            data: au.data,
        };
        self.tx
            .send(SinkMsg::Sample(sample))
            .map_err(|_| anyhow::anyhow!("segmenter thread is gone"))
    }
}

fn params_from_header(header: Option<Vec<u8>>) -> Option<(Vec<u8>, Vec<u8>)> {
    let header = header?;
    let nals = split_annexb(&header).ok()?;
    let sps = nals.iter().rev().find(|n| n[0] & 0x1f == 7)?.to_vec();
    let pps = nals.iter().rev().find(|n| n[0] & 0x1f == 8)?.to_vec();
    Some((sps, pps))
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}
