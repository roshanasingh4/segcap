//! The capture + convert + encode thread.
//!
//! Owns the D3D11 device, the frame source, the converter and the encoder.
//! Driven by the session clock at a constant frame rate (see `pacing`); an
//! IDR is forced whenever the slot crosses into a new second of session time
//! (`pacing::keyframe_due`), so a static screen still yields one keyframe
//! per second, as the segmenter requires.
//!
//! How the thread ends a session (always through a typed
//! [`StopReason`], see `stop`):
//! - the machine slept (`Suspend`), or the loop's own sleep took seconds
//!   longer than asked while the machine was awake (`ClockJump`: the
//!   process was frozen). Nothing is encoded across such a step. Time
//!   spent inside our own calls never ends the session: see below;
//! - the recorded monitor goes away: `DisplayLost`. The session never moves
//!   to another monitor;
//! - the graphics device is lost more often than the recovery budget allows
//!   (three times in ten minutes): `DeviceLost`. Within the budget, device,
//!   source, converter and encoder are rebuilt for the same monitor with
//!   identical settings and a keyframe is forced;
//! - the encoder's SPS/PPS change after they were written (a rebuild picked
//!   a different encoder): `EncoderChanged`. A session's segments share one
//!   init segment, so the session ends and a new one starts clean;
//! - the disk writer accepts no video for a minute: `SegmenterStall`.
//!   Shorter stalls drop whole GOPs and are recorded as `video_gap` events.
//!
//! A blocked loop is not a clock jump. Capture, conversion, encoding and
//! the display checks call into drivers, and such a call can take many
//! seconds (a display hot-plug, a GPU timeout and reset, an encoder
//! rebuild). The loop reads the clocks before and after its work
//! (`stall::classify`): when the time went into our own calls and the
//! machine was awake, the pacer is resynchronised, the slots that passed
//! are counted as skipped, and the next frame is a forced keyframe.
//! Whenever more than two seconds lie between two submitted frames, for
//! this or any other reason, the segmenter starts a new segment after the
//! hole.
//!
//! Every slot without a frame of its own in the file is declared with a
//! `video_gap` event, however short the hole: a slot the loop woke too late
//! for, a frame the encoder took and never returned, GOPs dropped for a
//! slow disk. The holes are found on the frames that reach the segmenter
//! (`holes::VideoHoles`), so none is missed whatever caused it.
//!
//! GPU conversion falls back to the CPU path at runtime: if the D3D11 video
//! processor fails for a reason other than device loss, the converter is
//! replaced by the CPU one (and a hardware encoder, which needs D3D11
//! frames, by a software one), the event is logged to the journal, and the
//! session continues.

use crate::clock::SessionClock;
use crate::config::{CaptureMethod, EncoderPreference, MonitorSelector};
use crate::convert::{Converter, VideoFrame};
use crate::d3d::{self, Monitor, MonitorInfo, D3D};
use crate::encoder::{EncodedFrame, EncoderSettings, VideoEncoder};
use crate::gate::{self, Delivery, SinkMsg, VideoThrottle};
use crate::geometry::{
    clamp_output_size, content_rect, default_bitrate, default_output_size, software_limit,
    software_limit_notice, topology_change, Rotation, TopologyChange,
};
use crate::holes::{Hole, HoleDeclarations};
use crate::pacing::{decide, keyframe_due, FramePacer, SlotAction, Tick};
use crate::redact_win::RedactionShared;
use crate::redaction::{VideoGate, VIDEO_RESUME_GRACE};
use crate::source::{self, CapturedFrame, FrameSource};
use crate::stall::{
    after_capture, classify, hns_since, measured_sleep, AfterCapture, Interval, Phase, SlotStage,
    SlotTimes, Stamp, MAX_BLOCKED,
};
use crate::stats::Counters;
use crate::stop::{
    reason_of, retry_rebuild, stop_err, LogThrottle, RecoveryBudget, StopReason,
    REBUILD_RETRY_EVERY,
};
use crate::winerr::is_device_lost;
use crate::EncoderInfo;
use anyhow::{bail, Context, Result};
use crossbeam_channel::{Receiver, Sender};
use segcap_core::media::{
    annexb_to_avcc, split_annexb, EncodedSample, TrackKind, VideoTrackConfig,
};
use segcap_core::model::{
    DisplayGeometry, Hns, InputEvent, InputEventKind, MonitorDesc, PixelRect, HNS_PER_SEC,
};
use segcap_core::segmenter::MAX_VIDEO_HOLD;
use std::sync::atomic::{
    AtomicBool,
    Ordering::{Acquire, Relaxed},
};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct VideoSettings {
    pub monitor: MonitorSelector,
    /// Stable monitor id; wins over `monitor`.
    pub monitor_id: Option<String>,
    pub method: CaptureMethod,
    pub fps: u32,
    pub bitrate: Option<u32>,
    pub output_size: Option<(u32, u32)>,
    pub pref: EncoderPreference,
    /// Keep the requested size and rate even with a software encoder.
    pub allow_heavy_software: bool,
}

/// Reported to `Recorder::start` once the stack is up.
#[derive(Debug, Clone)]
pub struct VideoReady {
    pub encoder: EncoderInfo,
    pub width: u32,
    pub height: u32,
    /// The frame rate actually used (the requested one unless the software
    /// encoder limit applied).
    pub fps: u32,
    pub capture_method: &'static str,
    pub monitor: MonitorInfo,
    pub geometry: DisplayGeometry,
    /// Limits and fallbacks applied while building the stack.
    pub notices: Vec<String>,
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
    /// While the video is black or held: the newest capture frame, unconverted.
    /// It is what the screen shows, and the first frame encoded when the
    /// redaction ends if the screen does not change again.
    pending: Option<CapturedFrame>,
}

/// Microsoft Basic Render Driver / WARP: the "GPU" is the CPU.
const VENDOR_MICROSOFT_BASIC_RENDER: u32 = 0x1414;

/// What a rebuild must reproduce exactly.
#[derive(Debug, Clone)]
struct Fixed {
    monitor_id: String,
    width: u32,
    height: u32,
    fps: u32,
}

fn make_converter_and_encoder(
    dev: &D3D,
    monitor: &Monitor,
    (w, h, fps): (u32, u32, u32),
    bitrate: Option<u32>,
    pref: EncoderPreference,
) -> Result<(Converter, VideoEncoder, EncoderSettings)> {
    // On the Basic Render Driver the video processor is emulated on the CPU
    // and only ends up feeding a software encoder through a readback; the
    // CPU converter is cheaper there.
    let allow_gpu = !(monitor.adapter_info.vendor_id == VENDOR_MICROSOFT_BASIC_RENDER
        && pref != EncoderPreference::Hardware);
    if !allow_gpu {
        tracing::info!("Microsoft Basic Render Driver adapter; using the CPU converter");
    }
    let converter = Converter::new(dev, w, h, fps, allow_gpu)?;
    let enc_settings = EncoderSettings {
        width: w,
        height: h,
        fps,
        bitrate: bitrate.unwrap_or_else(|| default_bitrate(w, h, fps)),
        pref,
    };
    let encoder = VideoEncoder::create(dev, &enc_settings, converter.is_gpu())?;
    Ok((converter, encoder, enc_settings))
}

fn monitor_rect(info: &MonitorInfo) -> PixelRect {
    PixelRect {
        left: info.left,
        top: info.top,
        width: info.width,
        height: info.height,
    }
}

fn build(s: &VideoSettings, fixed: Option<&Fixed>) -> Result<(Stack, VideoReady)> {
    let (monitor, topology) = match fixed {
        Some(f) => d3d::reselect_monitor(&f.monitor_id)?,
        None => d3d::select_monitor(s.monitor, s.monitor_id.as_deref())?,
    };
    let dev = d3d::create_device(&monitor.adapter, &monitor.adapter_info)?;
    let mut notices = Vec::new();
    let (mut w, mut h, mut fps) = match fixed {
        Some(f) => (f.width, f.height, f.fps),
        None => {
            let (w, h) = s.output_size.unwrap_or_else(|| {
                let native = default_output_size(monitor.info.width, monitor.info.height);
                let clamped = clamp_output_size(monitor.info.width, monitor.info.height, s.fps);
                if clamped != native {
                    notices.push(format!(
                        "video is scaled from {}x{} to {}x{}: H.264 encoders handle at most 4096x2304 (set an output size to override)",
                        native.0, native.1, clamped.0, clamped.1
                    ));
                }
                clamped
            });
            (w, h, s.fps)
        }
    };
    let (mut converter, mut encoder, mut enc_settings) =
        make_converter_and_encoder(&dev, &monitor, (w, h, fps), s.bitrate, s.pref)?;
    if fixed.is_none() && !encoder.info().hardware {
        if s.pref == EncoderPreference::Auto {
            notices.push(format!(
                "no usable hardware H.264 encoder; using the software encoder {} (higher CPU use)",
                encoder.info().name
            ));
        }
        // An explicit output size is the caller's decision; the frame rate
        // and the default size are ours.
        let limit = software_limit(w, h, fps).map(|(lw, lh, lfps)| match s.output_size {
            Some(_) => (w, h, lfps),
            None => (lw, lh, lfps),
        });
        match limit {
            Some(l) if l != (w, h, fps) && !s.allow_heavy_software => {
                notices.push(software_limit_notice((w, h, fps), l));
                // Release the first encoder before creating its replacement.
                drop(encoder);
                drop(converter);
                (w, h, fps) = l;
                (converter, encoder, enc_settings) = make_converter_and_encoder(
                    &dev,
                    &monitor,
                    l,
                    s.bitrate,
                    EncoderPreference::Software,
                )?;
            }
            _ => {}
        }
    }
    let source = source::open(s.method, &monitor, &dev, fps)?;
    for n in &notices {
        tracing::warn!(notice = %n, "capture notice");
    }
    let rotation = Rotation::from_dxgi(monitor.info.rotation);
    let geometry = DisplayGeometry {
        monitor_id: monitor.info.stable_id.clone(),
        monitor_rect: monitor_rect(&monitor.info),
        output_width: w,
        output_height: h,
        content_rect: content_rect(monitor.info.width, monitor.info.height, w, h),
        native_width: monitor.info.width,
        native_height: monitor.info.height,
        monitor_name: monitor.info.device_name.clone(),
        dpi_scale: monitor.info.dpi.map(|d| d as f32 / 96.0),
        rotation_degrees: rotation.degrees(),
        refresh_hz: monitor.info.refresh_hz,
        hdr_active: monitor.info.hdr,
        capture_method: source.name().to_string(),
        cursor_in_video: source.cursor_in_video(),
        keyboard_layout: crate::sysinfo::foreground_input_locale(),
        utc_offset_minutes: crate::sysinfo::utc_offset_minutes(),
        topology,
    };
    let ready = VideoReady {
        encoder: encoder.info().clone(),
        width: w,
        height: h,
        fps,
        capture_method: source.name(),
        monitor: monitor.info.clone(),
        geometry,
        notices,
    };
    tracing::info!(
        monitor = %monitor.info.device_name,
        monitor_id = %monitor.info.stable_id,
        monitor_rect = format_args!(
            "{},{} {}x{}",
            monitor.info.left, monitor.info.top, monitor.info.width, monitor.info.height
        ),
        primary = monitor.info.primary,
        adapter = %monitor.adapter_info.name,
        capture_method = source.name(),
        converter = if converter.is_gpu() { "d3d11_video_processor" } else { "cpu" },
        encoder = %encoder.info().name,
        hardware = encoder.info().hardware,
        output = format_args!("{w}x{h}@{fps}"),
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
            pending: None,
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
    clock: SessionClock,
    params: Option<(Vec<u8>, Vec<u8>)>,
    /// Slot of the last frame submitted to the current encoder; `None`
    /// after a (re)build, which forces the next frame to be an IDR.
    last_slot: Option<u64>,
    /// Presentation time of the last frame handed to an encoder, across
    /// rebuilds: what a hole of more than `MAX_VIDEO_HOLD` is measured
    /// from.
    last_submitted: Option<Hns>,
    last_pts: Option<i64>,
    /// Submission instants of frames still inside the encoder.
    submitted: crate::latency::SubmitTracker,
    /// Back-pressure policy and the (non-blocking) way to the segmenter.
    throttle: VideoThrottle,
    sink: Sender<SinkMsg>,
    geometry: DisplayGeometry,
    /// GDI layout snapshot the geometry was last checked against.
    layout: Vec<(isize, [i32; 4])>,
    /// Consecutive layout checks that did not find the recorded monitor.
    monitor_missing: u32,
    /// Says for every frame slot whether the screen may be recorded.
    redaction: Arc<RedactionShared>,
    /// The previous slot was encoded black.
    blacked: bool,
    /// Content size and rotation of the newest capture frame.
    frame_shape: Option<(u32, u32, Rotation)>,
    /// Finds the slots that reach the file without a frame of their own
    /// and declares them. Declarations that find the channel full wait
    /// there, never dropped for a moment without room.
    declarations: HoleDeclarations,
    /// Short holes are logged at most once a minute; each one is still
    /// declared.
    hole_log: LogThrottle,
    /// When the session's video began, for `hole_log`.
    started: Instant,
    /// Slow frame slots are logged at most this often.
    slow_log: LogThrottle,
    /// How long the calls of the current slot's work took.
    times: SlotTimes,
}

/// How often a short hole in the video is logged.
const HOLE_LOG_INTERVAL: Duration = Duration::from_secs(60);

/// How often a slow frame slot is logged (with the call that held it up).
const SLOW_SLOT_LOG_INTERVAL: Duration = Duration::from_secs(10);

/// The recorded monitor must be missing in this many consecutive checks
/// before the session ends: a mode change can make it vanish for a moment.
const MONITOR_MISSING_CHECKS: u32 = 2;

/// How often the desktop layout is compared with the recorded geometry.
const TOPOLOGY_POLL: Duration = Duration::from_secs(2);

impl VideoThread {
    pub fn run(
        self,
        ready: Sender<Result<VideoReady>>,
        go: Receiver<(SessionClock, Arc<RedactionShared>)>,
    ) {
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
        let fixed = Fixed {
            monitor_id: info.geometry.monitor_id.clone(),
            width: info.width,
            height: info.height,
            fps: info.fps,
        };
        let geometry = info.geometry.clone();
        let _ = ready.send(Ok(info));
        let Ok((clock, redaction)) = go.recv() else {
            return;
        };
        let mut session = Session {
            width: fixed.width,
            height: fixed.height,
            fps: fixed.fps,
            clock,
            params: None,
            last_slot: None,
            last_submitted: None,
            last_pts: None,
            submitted: Default::default(),
            throttle: VideoThrottle::default(),
            sink: self.tx.clone(),
            geometry,
            layout: d3d::display_fingerprint(),
            monitor_missing: 0,
            redaction,
            blacked: false,
            frame_shape: None,
            declarations: HoleDeclarations::new(fixed.fps, 0),
            hole_log: LogThrottle::new(HOLE_LOG_INTERVAL),
            slow_log: LogThrottle::new(SLOW_SLOT_LOG_INTERVAL),
            times: SlotTimes::default(),
            started: Instant::now(),
        };
        if let Err(e) = self.capture_loop(stack, &fixed, &mut session) {
            // Holes declared before the end go ahead of the stop.
            self.finish_declarations(&mut session);
            let reason = reason_of(&e);
            let msg = format!("{e:#}");
            if reason.restartable() {
                tracing::warn!(reason = %reason, error = %msg, "recording interrupted; a new session can continue");
            } else {
                tracing::error!(reason = %reason, error = %msg, "video pipeline failed; stopping the session");
            }
            self.counters.set_stop(reason, msg.clone());
            gate::send_fatal(&self.tx, reason, "video", msg);
        }
    }

    /// Record the geometry in the event stream, the journal and the shared
    /// state the handle and the input thread read.
    fn publish_geometry(&self, g: &DisplayGeometry, t: Hns) {
        self.counters.set_geometry(g.clone());
        let event = InputEvent {
            t_hns: t,
            kind: InputEventKind::DisplayGeometry(Box::new(g.clone())),
        };
        // Worth a short wait (the first one is what readers map pointer
        // coordinates with), but never a stall of the capture loop.
        if gate::send_within(&self.tx, SinkMsg::Event(event), Duration::from_millis(250)).is_err() {
            self.counters.input_events_dropped.fetch_add(1, Relaxed);
        }
        if let Ok(detail) = serde_json::to_value(g) {
            gate::offer(
                &self.tx,
                SinkMsg::Notice {
                    kind: "display_geometry",
                    detail,
                },
            );
        }
        tracing::info!(
            monitor_id = %g.monitor_id,
            monitor = %g.monitor_name,
            rect = format_args!(
                "{},{} {}x{}",
                g.monitor_rect.left, g.monitor_rect.top, g.monitor_rect.width, g.monitor_rect.height
            ),
            native = format_args!("{}x{}", g.native_width, g.native_height),
            output = format_args!("{}x{}", g.output_width, g.output_height),
            monitors = g.topology.len(),
            cursor_in_video = g.cursor_in_video,
            "display geometry"
        );
    }

    /// Compare the desktop layout with the recorded geometry. Ends the
    /// session when the recorded monitor is gone.
    fn check_topology(&self, session: &mut Session) -> Result<()> {
        let layout = d3d::display_fingerprint();
        if layout == session.layout {
            session.monitor_missing = 0;
            return Ok(());
        }
        let all = match d3d::monitors() {
            Ok(a) => a,
            Err(e) => {
                // Mid-change enumeration can fail; look again next time.
                tracing::debug!(error = %format!("{e:#}"), "monitor enumeration failed during a layout change");
                return Ok(());
            }
        };
        let now: Vec<MonitorDesc> = d3d::topology(&all);
        let change = topology_change(
            &session.geometry.topology,
            &now,
            &session.geometry.monitor_id,
        );
        if change == TopologyChange::CapturedLost {
            // `session.layout` is left alone so the next check looks again.
            session.monitor_missing += 1;
            if session.monitor_missing < MONITOR_MISSING_CHECKS {
                tracing::warn!(monitor_id = %session.geometry.monitor_id, "the recorded monitor is not listed; checking once more before ending the session");
                return Ok(());
            }
            return Err(stop_err(
                StopReason::DisplayLost,
                format!(
                    "the recorded monitor {} ({}) is no longer attached ({} monitors attached)",
                    session.geometry.monitor_name,
                    session.geometry.monitor_id,
                    now.len()
                ),
            ));
        }
        session.monitor_missing = 0;
        session.layout = layout;
        match change {
            TopologyChange::Unchanged | TopologyChange::CapturedLost => Ok(()),
            TopologyChange::Changed { captured } => {
                let g = &mut session.geometry;
                if let Some(m) = all
                    .iter()
                    .find(|m| m.info.stable_id.eq_ignore_ascii_case(&captured.id))
                {
                    g.monitor_name = m.info.device_name.clone();
                    g.dpi_scale = m.info.dpi.map(|d| d as f32 / 96.0);
                    g.rotation_degrees = Rotation::from_dxgi(m.info.rotation).degrees();
                    g.refresh_hz = m.info.refresh_hz;
                    g.hdr_active = m.info.hdr;
                }
                g.monitor_rect = captured.rect;
                g.topology = now;
                let g = g.clone();
                self.publish_geometry(&g, session.clock.now());
                Ok(())
            }
        }
    }

    /// Fold what a new frame says (its size, whether the cursor is drawn)
    /// into the geometry.
    fn note_frame(&self, session: &mut Session, frame: &CapturedFrame, cursor_in_video: bool) {
        let (nw, nh) = frame
            .rotation
            .upright_size(frame.content_width, frame.content_height);
        let g = &mut session.geometry;
        if (g.native_width, g.native_height) == (nw, nh) && g.cursor_in_video == cursor_in_video {
            return;
        }
        g.native_width = nw;
        g.native_height = nh;
        g.content_rect = content_rect(nw, nh, g.output_width, g.output_height);
        g.cursor_in_video = cursor_in_video;
        let g = g.clone();
        self.publish_geometry(&g, session.clock.now());
    }

    /// Rebuild the stack after device loss. The recorded monitor (or a
    /// device for it) can be missing for a moment while the display stack
    /// settles, so this keeps trying for a few seconds before it reports
    /// the monitor lost.
    fn rebuild(&self, fixed: &Fixed) -> Result<(Stack, VideoReady)> {
        let started = Instant::now();
        let mut attempts = 0u32;
        loop {
            std::thread::sleep(if attempts == 0 {
                Duration::from_millis(500)
            } else {
                REBUILD_RETRY_EVERY
            });
            attempts += 1;
            match build(&self.settings, Some(fixed)) {
                Ok(v) => {
                    if attempts > 1 {
                        tracing::info!(attempts, "video pipeline rebuilt after retrying");
                    }
                    return Ok(v);
                }
                Err(e)
                    if retry_rebuild(reason_of(&e), started.elapsed())
                        && !self.stop.load(Acquire) =>
                {
                    tracing::debug!(attempts, error = %format!("{e:#}"), "rebuild attempt failed; trying again");
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Count and log a hole in the video. Its declaration (the event, and
    /// the journal summary) is queued by `HoleDeclarations`.
    fn note_gap(&self, session: &mut Session, hole: Hole) {
        let Hole {
            start,
            duration,
            dropped_frames,
            cause,
        } = hole;
        self.counters.video_gaps.fetch_add(1, Relaxed);
        let lasted_ms = duration / segcap_core::model::HNS_PER_MS;
        let t_ms = start / segcap_core::model::HNS_PER_MS;
        if duration > MAX_VIDEO_HOLD {
            tracing::warn!(
                cause = cause.as_str(),
                lasted_ms,
                dropped_frames,
                t_ms,
                "video gap; resuming with a keyframe in a new segment"
            );
        } else if let Some(suppressed) = session.hole_log.check(session.started.elapsed()) {
            // Each one is declared; the log says so once a minute.
            tracing::warn!(
                cause = cause.as_str(),
                lasted_ms,
                dropped_frames,
                t_ms,
                suppressed,
                "video gap (frame slots without a frame of their own; declared as video_gap)"
            );
        }
    }

    /// Queue the waiting declarations of holes as far as the channel has
    /// room, without waiting.
    fn send_declarations(&self, session: &mut Session) {
        session.declarations.send(&mut session.sink);
        self.count_lost_declarations(session);
    }

    fn count_lost_declarations(&self, session: &mut Session) {
        let lost = session.declarations.take_lost();
        if lost > 0 {
            self.counters.input_events_dropped.fetch_add(lost, Relaxed);
        }
    }

    /// At the end of the session (normal or not): the last journal
    /// summary of the holes joins the declarations still waiting, and they
    /// are worth a short wait, as the last frames were. If the segmenter
    /// takes nothing within that wait it is stuck or gone, and the rest is
    /// given up at once rather than waited for one by one.
    fn finish_declarations(&self, session: &mut Session) {
        self.count_lost_declarations(session);
        let given_up = session
            .declarations
            .finish(|m| gate::send_within(&self.tx, m, Duration::from_millis(250)).is_ok());
        if given_up > 0 {
            tracing::warn!(
                dropped = given_up,
                "the segment writer took no more declarations of video holes at the end of the session"
            );
            self.counters
                .input_events_dropped
                .fetch_add(given_up, Relaxed);
        }
    }

    fn capture_loop(&self, mut stack: Stack, fixed: &Fixed, session: &mut Session) -> Result<()> {
        let clock = session.clock;
        let mut pacer = FramePacer::new(session.fps, clock.now());
        // The first frame is expected for the first slot paced.
        session.declarations = HoleDeclarations::new(session.fps, pacer.next_slot());
        let mut last: Option<VideoFrame> = None;
        let mut budget = RecoveryBudget::device_recovery();
        let started = Instant::now();
        let mut behind_logged = false;
        let mut last_topology_poll = Instant::now();
        let first = session.geometry.clone();
        self.publish_geometry(&first, 0);
        // Taken where the work of one iteration ends and the wait for the
        // next slot begins.
        let mut mark = Stamp::now(&clock);
        while !self.stop.load(Acquire) {
            // 1. Wait for the slot. Only a step of the clock across this
            // short sleep (or real sleep of the machine) ends the session.
            let wait = pacer.next_deadline() - mark.wall;
            if wait > 0 {
                std::thread::sleep(Duration::from_nanos(wait as u64 * 100));
            }
            let woke = Stamp::now(&clock);
            let phase = Phase::Idle {
                expected: wait.max(0),
            };
            match classify(mark, woke, phase, self.counters.take_suspend_notice()) {
                Interval::Normal | Interval::Blocked { .. } => {}
                Interval::Slept { asleep } => {
                    // Kept for whoever restarts the recording: by the
                    // time it looks, the clocks show no sleep any more.
                    // Only sleep the clocks measured: a stall next to a
                    // suspend notice also ends here, and is none.
                    self.counters.note_sleep(measured_sleep(mark, woke));
                    return Err(slept(asleep));
                }
                Interval::Jump { gap } => {
                    return Err(stop_err(
                        StopReason::ClockJump,
                        format!(
                            "the capture loop did not run for {:.1} s although the machine was awake (the process was frozen, or the clock jumped); ending the recording at the last frame before that",
                            gap as f64 / HNS_PER_SEC as f64
                        ),
                    ))
                }
            }
            mark = woke;
            if woke.wall < pacer.next_deadline() {
                continue; // woke early
            }

            // 2. The work of this slot. However long it takes, it is ours.
            let tick = pacer.on_tick(woke.wall);
            if tick.skipped > 0 {
                self.counters.slots_skipped.fetch_add(tick.skipped, Relaxed);
                if !behind_logged {
                    tracing::warn!(skipped = tick.skipped, encoder = %stack.encoder.info().name, "pipeline fell behind the target frame rate; skipping slots (consider a lower --fps)");
                    behind_logged = true;
                }
            }
            session.times = SlotTimes::default();
            if last_topology_poll.elapsed() >= TOPOLOGY_POLL {
                last_topology_poll = Instant::now();
                let checked = self.check_topology(session);
                session
                    .times
                    .add(SlotStage::Topology, hns_since(last_topology_poll));
                checked?;
            }
            // Set when the slots that pass during this iteration's work are
            // not owed: after a rebuild, or when a call blocked.
            let mut resync = false;
            let step = self.step(&mut stack, &clock, &mut last, tick, &mut pacer, session);
            match step {
                Ok(()) => {}
                Err(e) if is_device_lost(&e) => {
                    if !budget.try_take(started.elapsed()) {
                        return Err(stop_err(
                            StopReason::DeviceLost,
                            format!(
                                "the graphics device was lost again after {} recoveries within ten minutes: {e:#}",
                                budget.used()
                            ),
                        ));
                    }
                    self.counters.device_recoveries.fetch_add(1, Relaxed);
                    tracing::warn!(error = %format!("{e:#}"), recent_recoveries = budget.used(), "D3D device lost; rebuilding capture, converter and encoder with identical settings");
                    drop(stack);
                    last = None;
                    let (s, info) = self.rebuild(fixed).map_err(|e| {
                        // The monitor being gone is its own reason; anything
                        // else is the device not coming back.
                        match reason_of(&e) {
                            StopReason::Error => stop_err(
                                StopReason::DeviceLost,
                                format!(
                                    "rebuilding the video pipeline after device loss failed: {e:#}"
                                ),
                            ),
                            _ => e,
                        }
                    })?;
                    tracing::info!(encoder = %info.encoder.name, monitor_id = %info.geometry.monitor_id, "video pipeline rebuilt after device loss");
                    *self
                        .counters
                        .encoder
                        .lock()
                        .unwrap_or_else(|p| p.into_inner()) = Some(info.encoder);
                    stack = s;
                    session.last_slot = None; // next frame is a forced IDR
                    resync = true;
                }
                Err(e) => return Err(e),
            }

            // 3. Where did the time go? Slots that passed while we were
            // inside our own calls are not owed, and are no clock jump.
            let done = Stamp::now(&clock);
            self.note_slow_slot(session, done.wall - woke.wall);
            match classify(woke, done, Phase::Work, self.counters.take_suspend_notice()) {
                Interval::Normal => {}
                Interval::Slept { asleep } => {
                    // Kept for whoever restarts the recording: by the
                    // time it looks, the clocks show no sleep any more.
                    // Only sleep the clocks measured: a stall next to a
                    // suspend notice also ends here, and is none.
                    self.counters.note_sleep(measured_sleep(woke, done));
                    return Err(slept(asleep));
                }
                // Longer than any call is given: the process was frozen
                // while it worked. Same answer as a freeze in the sleep.
                Interval::Jump { gap } => {
                    return Err(stop_err(
                        StopReason::ClockJump,
                        format!(
                            "the capture loop was held up for {:.1} s inside a capture, encoder or display call although the machine was awake, longer than the {} s a blocked call is given (the process was frozen, or the clock jumped); ending the recording at the last frame before that",
                            gap as f64 / HNS_PER_SEC as f64,
                            MAX_BLOCKED / HNS_PER_SEC
                        ),
                    ))
                }
                Interval::Blocked { took } => {
                    self.counters.loop_stalls.fetch_add(1, Relaxed);
                    session.last_slot = None; // next frame is a forced IDR
                    resync = true;
                    tracing::warn!(
                        blocked_ms = took / segcap_core::model::HNS_PER_MS,
                        "the capture loop was blocked inside a capture, encoder or display call; resynchronising (the hole is recorded as a video_gap)"
                    );
                    self.counters.add_notice(
                        "a graphics or display call blocked for several seconds at some point: the video has a gap there (see video_gap events)".into(),
                    );
                }
            }
            if resync {
                let passed = pacer.resync(done.wall);
                self.counters.slots_skipped.fetch_add(passed, Relaxed);
            }
            mark = done;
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
        self.finish_declarations(session);
        // Release the encoder (a hardware encoder session is a scarce
        // resource), the capture session and the device now, not whenever
        // the thread happens to be joined.
        drop(last);
        drop(stack);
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
            self.counters.add_notice(format!(
                "GPU colour conversion failed; switched to CPU conversion and the software encoder {} (higher CPU use)",
                stack.encoder.info().name
            ));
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
        pacer: &mut FramePacer,
        session: &mut Session,
    ) -> Result<()> {
        let polling = Instant::now();
        let polled = stack.source.poll(clock);
        session.times.add(SlotStage::Poll, hns_since(polling));
        let (frame, arrived) = polled?;
        // `tick` was taken before the layout check and this poll. If they
        // blocked, the frame is from now and gets the slot that is due
        // now; the time in between becomes the gap in front of it.
        let now = clock.now();
        let tick = match after_capture(tick.pts, now, MAX_VIDEO_HOLD) {
            AfterCapture::Keep => tick,
            AfterCapture::Retick => {
                let fresh = pacer.retick(tick, now);
                self.counters
                    .slots_skipped
                    .fetch_add(fresh.skipped, Relaxed);
                tracing::warn!(
                    blocked_ms = (now - tick.pts) / segcap_core::model::HNS_PER_MS,
                    "a display or capture call blocked before this frame; stamping the frame with the current slot"
                );
                fresh
            }
            // The loop ends the session when it classifies this interval;
            // nothing is encoded across it.
            AfterCapture::Abandon => return Ok(()),
        };
        self.counters
            .frames_captured
            .fetch_add(arrived as u64, Relaxed);
        if let Some(f) = &frame {
            session.frame_shape = Some((f.content_width, f.content_height, f.rotation));
        }
        // Asked after the poll, so the frame in hand is older than the
        // look at the foreground window this makes. A frame is therefore
        // only ever shown when a look made after it was captured found
        // the foreground clear; one that was captured before a blocked
        // window was noticed never is.
        let looking = Instant::now();
        let gate = self.redaction_gate(stack, session, frame, arrived, tick.pts);
        session.times.add(SlotStage::Redaction, hns_since(looking));
        let (frame, arrived) = match gate {
            Some(shown) => shown,
            None => {
                // Nothing of the screen in this slot, and nothing of it
                // kept to be repeated in a later one.
                *last = None;
                session.blacked = true;
                self.counters.frames_redacted.fetch_add(1, Relaxed);
                let converting = Instant::now();
                let vf = match stack.converter.black(&stack.d3d, session.frame_shape) {
                    Ok(v) => v,
                    Err(e) if stack.converter.is_gpu() && !is_device_lost(&e) => {
                        self.fall_back_to_cpu(stack, session, e)?;
                        stack.converter.black(&stack.d3d, session.frame_shape)?
                    }
                    Err(e) => return Err(e),
                };
                session.times.add(SlotStage::Convert, hns_since(converting));
                return self.submit(stack, clock, session, tick, &vf);
            }
        };
        let converting = Instant::now();
        let vf = match decide(arrived, last.is_some()) {
            // The slot before was black and nothing new may be shown yet
            // (the foreground is being looked at again): it repeats the
            // black frame, so the slot has a frame of its own.
            SlotAction::Wait if session.blacked => {
                self.counters.frames_redacted.fetch_add(1, Relaxed);
                match stack.converter.black(&stack.d3d, session.frame_shape) {
                    Ok(v) => v,
                    Err(e) if stack.converter.is_gpu() && !is_device_lost(&e) => {
                        self.fall_back_to_cpu(stack, session, e)?;
                        stack.converter.black(&stack.d3d, session.frame_shape)?
                    }
                    Err(e) => return Err(e),
                }
            }
            SlotAction::Wait => return Ok(()),
            SlotAction::EncodeNew { dropped } => {
                self.counters
                    .frames_dropped
                    .fetch_add(dropped as u64, Relaxed);
                let frame = frame.context("source reported frames but returned none")?;
                self.note_frame(session, &frame, stack.source.cursor_in_video());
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
        session.times.add(SlotStage::Convert, hns_since(converting));
        self.submit(stack, clock, session, tick, &vf)
    }

    /// Work on one slot took `work` in all: when that is long enough to
    /// hold up the slots after it, say which call took the time (at most
    /// once per [`SLOW_SLOT_LOG_INTERVAL`]). The slots it held up are
    /// declared as `video_gap` all the same; this only says where the
    /// time went, so that a gap seen on one machine can be traced to the
    /// call behind it.
    fn note_slow_slot(&self, session: &mut Session, work: Hns) {
        let Some((stage, took)) = session.times.slow(work) else {
            return;
        };
        let Some(suppressed) = session.slow_log.check(session.started.elapsed()) else {
            return;
        };
        tracing::warn!(
            what = stage.map_or("elsewhere", SlotStage::as_str),
            took_ms = took / segcap_core::model::HNS_PER_MS,
            blocked_ms = work / segcap_core::model::HNS_PER_MS,
            suppressed,
            "the work on one frame slot took long and held up the slots after it"
        );
    }

    /// Whether this slot, at `slot_pts`, may show the screen. `Some`: yes,
    /// with the frame to use and the count of new frames (after a
    /// redaction that is the newest frame kept while it lasted). `None`:
    /// the slot is black.
    fn redaction_gate(
        &self,
        stack: &mut Stack,
        session: &mut Session,
        frame: Option<CapturedFrame>,
        arrived: u32,
        slot_pts: Hns,
    ) -> Option<(Option<CapturedFrame>, u32)> {
        let (gate, now) = session.redaction.video_gate();
        if gate == VideoGate::Hold {
            // No window is in front for a moment. Nothing new is shown:
            // the slot repeats the frame before it. What was captured is
            // kept, and shown once a look at the foreground made after
            // it has found a window that may be recorded.
            if frame.is_some() {
                stack.pending = frame;
            }
            return Some((None, 0));
        }
        if let VideoGate::Black { fresh_after } = gate {
            if let Some(f) = frame {
                stack.pending = Some(f);
            } else if stack.pending.is_none() {
                // The screen has not changed since the frame encoded last.
                stack.pending = stack.held.take();
            }
            // The cause is gone and there is a frame captured since, or
            // the screen has stayed as it is for a while: then the newest
            // frame is what it shows.
            let ready = match (fresh_after, &stack.pending) {
                (Some(since), Some(p)) => p.timestamp >= since || now - since >= VIDEO_RESUME_GRACE,
                _ => false,
            };
            if !ready || !session.redaction.video_resumed(slot_pts) {
                return None;
            }
            session.blacked = false;
            return Some((stack.pending.take(), arrived.max(1)));
        }
        session.blacked = false;
        if frame.is_none() {
            // Kept while the video was black or held, and older than the
            // look that just found the foreground clear.
            if let Some(p) = stack.pending.take() {
                return Some((Some(p), arrived.max(1)));
            }
        }
        stack.pending = None;
        Some((frame, arrived))
    }

    /// Hand a converted frame to the encoder for the slot of `tick` and
    /// pass on what the encoder has finished.
    fn submit(
        &self,
        stack: &mut Stack,
        clock: &SessionClock,
        session: &mut Session,
        tick: Tick,
        vf: &VideoFrame,
    ) -> Result<()> {
        // A keyframe is due once per second, and at once when the writer
        // has room again after video was dropped under back-pressure.
        // More than the segmenter holds a frame for since the last one: a
        // hole. The frame after it must be a keyframe (the segmenter starts
        // a new segment there). The hole itself, like every shorter one,
        // is declared when the frame after it is delivered (`deliver`).
        let hole = session
            .last_submitted
            .is_some_and(|pts| tick.pts - pts > MAX_VIDEO_HOLD);
        let force = keyframe_due(session.last_slot, tick.slot, session.fps)
            || hole
            || session
                .throttle
                .take_keyframe_request(&session.sink, clock.now());
        let encoding = Instant::now();
        session.submitted.submit(tick.pts, encoding);
        let r = self.encode_and_deliver(stack, session, tick, vf, force);
        session.times.add(SlotStage::Encode, hns_since(encoding));
        r
    }

    fn encode_and_deliver(
        &self,
        stack: &mut Stack,
        session: &mut Session,
        tick: Tick,
        vf: &VideoFrame,
        force: bool,
    ) -> Result<()> {
        let outs = stack.encoder.encode(vf, tick.pts, tick.duration, force)?;
        session.declarations.submitted(tick.slot);
        session.last_slot = Some(tick.slot);
        session.last_submitted = Some(tick.pts);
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
        if session.declarations.waiting() > 0 {
            self.send_declarations(session);
        }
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
                    return Err(stop_err(
                        StopReason::EncoderChanged,
                        format!(
                            "encoder {} emitted different SPS/PPS mid-session (after a device rebuild or an encoder fallback); \
                             ending this session rather than writing a stream that does not match its init segment",
                            encoder.info().name
                        ),
                    ));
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
        let now = session.clock.now();
        let (delivery, hole) =
            session
                .declarations
                .deliver(&mut session.throttle, &mut session.sink, sample, now)?;
        self.count_lost_declarations(session);
        if let Some(hole) = hole {
            self.note_gap(session, hole);
        }
        match delivery {
            Delivery::Sent | Delivery::Resumed(_) => {}
            Delivery::Dropped => {
                let n = self
                    .counters
                    .frames_dropped_backpressure
                    .fetch_add(1, Relaxed);
                if n == 0 {
                    tracing::warn!(pts = out.pts, "the segment writer is not keeping up (slow disk?); dropping video until it has room for a keyframe");
                    self.counters.add_notice(
                        "the disk could not keep up at some point: video was dropped and resumed at a keyframe (see video_gap events)".into(),
                    );
                }
            }
        }
        Ok(())
    }
}

/// The stop for a suspend the loop found out about from the clocks.
fn slept(asleep: Hns) -> anyhow::Error {
    stop_err(
        StopReason::Suspend,
        format!(
            "the system was suspended for about {:.0} s; ending the recording at the last frame before the suspend",
            asleep as f64 / HNS_PER_SEC as f64
        ),
    )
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
