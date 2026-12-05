//! The capture + convert + encode thread.
//!
//! Owns the D3D11 device, the frame source, the converter and the encoder.
//! Driven by the session clock at a constant frame rate (see `pacing`); an
//! IDR is forced whenever the slot crosses into a new second of session time
//! (`pacing::keyframe_due`), so a static screen still yields one keyframe
//! per second, as the segmenter requires.
//!
//! GPU conversion falls back to the CPU path at runtime: if the D3D11 video
//! processor fails for a reason other than device loss, the converter is
//! replaced by the CPU one (and a hardware encoder, which needs D3D11
//! frames, by a software one), the event is logged to the journal, and the
//! session continues. If that changes the SPS/PPS after they were already
//! sent, the session stops cleanly (see below).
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
use crate::gate::{self, SinkMsg};
use crate::geometry::{default_bitrate, default_output_size};
use crate::pacing::{decide, keyframe_due, FramePacer, SlotAction, Tick};
use crate::source::{self, CapturedFrame, FrameSource};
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
use std::time::{Duration, Instant};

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
    d3d: D3D,
    source: Box<dyn FrameSource>,
    converter: Converter,
    encoder: VideoEncoder,
    enc_settings: EncoderSettings,
    /// The most recently converted capture frame, kept alive for one more
    /// slot. The conversion only queues GPU work; holding the frame until
    /// the next slot keeps WGC from reusing its buffer before that work has
    /// executed.
    held: Option<CapturedFrame>,
}

/// Microsoft Basic Render Driver / WARP: the "GPU" is the CPU.
const VENDOR_MICROSOFT_BASIC_RENDER: u32 = 0x1414;

fn build(s: &VideoSettings, fixed: Option<(u32, u32)>) -> Result<(Stack, VideoReady)> {
    let monitor = d3d::select_monitor(s.monitor)?;
    let dev = d3d::create_device(&monitor.adapter, &monitor.adapter_info)?;
    let (w, h) = fixed
        .or(s.output_size)
        .unwrap_or_else(|| default_output_size(monitor.info.width, monitor.info.height));
    let source = source::open(s.method, &monitor, &dev)?;
    // On the Basic Render Driver the video processor is emulated on the CPU
    // and only ends up feeding a software encoder through a readback; the
    // CPU converter is cheaper there.
    let allow_gpu = !(monitor.adapter_info.vendor_id == VENDOR_MICROSOFT_BASIC_RENDER
        && s.pref != EncoderPreference::Hardware);
    if !allow_gpu {
        tracing::info!("Microsoft Basic Render Driver adapter; using the CPU converter");
    }
    let converter = Converter::new(&dev, w, h, s.fps, allow_gpu)?;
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
            d3d: dev,
            source,
            converter,
            encoder,
            enc_settings,
            held: None,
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
    /// Slot of the last frame submitted to the current encoder; `None`
    /// after a (re)build, which forces the next frame to be an IDR.
    last_slot: Option<u64>,
    last_pts: Option<i64>,
    /// Submission instants of frames still inside the encoder.
    submitted: crate::latency::SubmitTracker,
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
            last_slot: None,
            last_pts: None,
            submitted: Default::default(),
        };
        if let Err(e) = self.capture_loop(stack, clock, &mut session) {
            let msg = format!("{e:#}");
            tracing::error!(error = %msg, "video pipeline failed; stopping the session");
            self.counters.set_error(msg.clone());
            gate::send_fatal(&self.tx, "video", msg);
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
            let step = self.step(&mut stack, &clock, &mut last, tick, session);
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
                    session.last_slot = None; // next frame is a forced IDR
                }
                Err(e) => return Err(e),
            }
        }
        // A failed drain loses at most the last few frames; everything
        // before them is already with the segmenter, so finish normally.
        match stack.encoder.drain() {
            Ok(outs) => {
                for o in outs {
                    self.deliver(o, &stack.encoder, session)?;
                }
            }
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), encoder = %stack.encoder.info().name, "draining the video encoder failed; the last frames may be missing");
            }
        }
        Ok(())
    }

    /// Replace the GPU converter with the CPU one after a non-device-loss
    /// failure, rebuilding a hardware encoder as a software one (hardware
    /// MFTs take D3D11 frames only).
    fn fall_back_to_cpu(
        &self,
        stack: &mut Stack,
        session: &mut Session,
        cause: anyhow::Error,
    ) -> Result<()> {
        let cause = format!("{cause:#}");
        tracing::warn!(error = %cause, "D3D11 video processor failed; switching to CPU conversion");
        stack.converter = Converter::new(
            &stack.d3d,
            session.width,
            session.height,
            session.fps,
            false,
        )?;
        let mut new_encoder = None;
        if stack.encoder.info().hardware {
            let outs = match stack.encoder.drain() {
                Ok(o) => o,
                Err(e) => {
                    tracing::warn!(error = %format!("{e:#}"), "draining the hardware encoder before the switch failed");
                    Vec::new()
                }
            };
            for o in outs {
                self.deliver(o, &stack.encoder, session)?;
            }
            let mut settings = stack.enc_settings.clone();
            if settings.pref == EncoderPreference::Hardware {
                bail!("D3D11 video processor failed ({cause}) and --encoder hardware rules out the CPU path");
            }
            settings.pref = EncoderPreference::Software;
            let enc = VideoEncoder::create(&stack.d3d, &settings, false)
                .context("creating a software encoder after the GPU converter failed")?;
            tracing::info!(encoder = %enc.info().name, "encoder rebuilt for system-memory frames");
            *self
                .counters
                .encoder
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = Some(enc.info().clone());
            new_encoder = Some(enc.info().name.clone());
            stack.encoder = enc;
            stack.enc_settings = settings;
            session.last_slot = None;
        }
        gate::send(
            &self.tx,
            SinkMsg::Notice {
                kind: "gpu_converter_fallback",
                detail: serde_json::json!({
                    "error": cause,
                    "encoder": stack.encoder.info().name,
                    "encoder_rebuilt": new_encoder.is_some(),
                }),
            },
        )
    }

    fn step(
        &self,
        stack: &mut Stack,
        clock: &SessionClock,
        last: &mut Option<VideoFrame>,
        tick: Tick,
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
                let vf = match stack.converter.convert(&frame) {
                    Ok(v) => v,
                    Err(e) if stack.converter.is_gpu() && !is_device_lost(&e) => {
                        self.fall_back_to_cpu(stack, session, e)?;
                        stack.converter.convert(&frame)?
                    }
                    Err(e) => return Err(e),
                };
                // Releases the previous capture frame, whose conversion was
                // queued a slot ago.
                stack.held = Some(frame);
                *last = Some(vf.clone());
                vf
            }
            SlotAction::Duplicate => {
                self.counters.frames_duplicated.fetch_add(1, Relaxed);
                last.clone().context("duplicate without a previous frame")?
            }
        };
        let force = keyframe_due(session.last_slot, tick.slot, session.fps);
        session.submitted.submit(tick.pts, Instant::now());
        let outs = stack.encoder.encode(&vf, tick.pts, tick.duration, force)?;
        session.last_slot = Some(tick.slot);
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
        if let Some(latency) = session.submitted.complete(out.pts, Instant::now()) {
            self.counters
                .encode_latency
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .record(latency);
        }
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
                gate::send(
                    &self.tx,
                    SinkMsg::VideoConfig(VideoTrackConfig {
                        width: session.width,
                        height: session.height,
                        fps: session.fps,
                        sps,
                        pps,
                    }),
                )?;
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
        if au.data.is_empty() {
            // Only parameter sets (SPS/PPS), no picture: there is nothing to
            // write, and the segmenter rejects empty samples.
            tracing::warn!(
                pts = out.pts,
                keyframe = out.keyframe,
                "encoder output holds only parameter sets; skipping it"
            );
            return Ok(());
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
        gate::send(&self.tx, SinkMsg::Sample(sample))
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
