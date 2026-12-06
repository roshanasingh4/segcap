//! `Recorder`: wires capture, audio, input and the segmenter together.
//!
//! ```text
//!   video thread  ──┐
//!   audio thread  ──┼── bounded channel (SinkMsg) ──> segmenter thread ──> files + journal
//!   input thread  ──┤                                  (Gate -> Segmenter)
//!   handle (InputLogging toggles) ──┘
//! ```
//!
//! Start-up order matters for crash safety and honest metadata:
//! 1. video and audio stacks are built (device, encoder, endpoint) so the
//!    real encoder name, output size and audio availability are known;
//! 2. `SessionMeta` is written with `journal.create_session`;
//! 3. only then the session clock starts and the threads begin producing.
//!    The segmenter itself starts once the first keyframe gave us SPS/PPS.

use crate::config::RecorderConfig;
use crate::stats::RecorderStats;
use crate::stop::StopReason;
use anyhow::Result;
use segcap_core::model::{DisplayGeometry, Hns, InputEvent, InputEventKind, SessionId};
use segcap_core::redaction::RedactionRules;
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub struct Recorder;

/// Final report returned by [`RecorderHandle::stop`].
#[derive(Debug, Clone, Serialize)]
pub struct RecorderSummary {
    pub session_id: SessionId,
    pub session_dir: PathBuf,
    pub segments: Vec<SealedInfo>,
    pub audio: bool,
    pub input_events: bool,
    pub duration_secs: f64,
    pub stats: RecorderStats,
    /// Why the session ended: `requested` for a normal `stop()`, the reason
    /// given to `stop_because()`, otherwise what ended it (also written to
    /// the journal as a `recorder_stopped` session event).
    pub stop_reason: StopReason,
    /// True when `stop_reason` is an interruption (suspend, clock jump,
    /// display or device lost, encoder changed) that the caller should
    /// answer by starting a new session.
    pub restartable: bool,
    /// How long the machine is known to have slept around the end of the
    /// session, in seconds, at least: what the capture loop measured when
    /// it noticed a sleep after the fact, or the sleep between the moment
    /// the pipeline began to stop on its own and this `stop()`, whichever
    /// is longer. Zero when no sleep was seen. A caller that restarts after `suspend` can tell
    /// from it that the machine really slept, even when it only gets to
    /// look at the clocks after the resume.
    pub slept_secs: f64,
    /// The display geometry at the end of the session (see the
    /// `display_geometry` event).
    pub geometry: Option<DisplayGeometry>,
    /// Set when the pipeline stopped on its own, for any reason other than
    /// a requested stop. Everything recorded up to that point was still
    /// sealed.
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SealedInfo {
    pub index: u32,
    pub path: PathBuf,
    pub events_path: PathBuf,
}

/// RFC 3339 UTC timestamp with second precision, e.g. `2026-12-05T17:03:09Z`.
pub fn rfc3339_utc(t: SystemTime) -> String {
    let secs = t
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Civil-from-days (Howard Hinnant), proleptic Gregorian.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// Join `h`, giving up after `timeout`. `None` means the thread is still
/// running; it is detached (it keeps running until it finishes on its own).
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn join_within<T>(
    h: std::thread::JoinHandle<T>,
    timeout: std::time::Duration,
) -> Option<std::thread::Result<T>> {
    let deadline = std::time::Instant::now() + timeout;
    while !h.is_finished() {
        if std::time::Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    Some(h.join())
}

/// How input logging begins for a session: whether events are recorded from
/// the first moment, and the event that opens the stream when they are not.
/// A paused start says so in the stream, as a later pause would; the default
/// start writes nothing extra.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn initial_input_logging(
    input_events: bool,
    paused: bool,
    t_hns: Hns,
) -> (bool, Option<InputEvent>) {
    if !input_events {
        return (false, None);
    }
    if !paused {
        return (true, None);
    }
    let event = InputEvent {
        t_hns,
        kind: InputEventKind::InputLogging { enabled: false },
    };
    (false, Some(event))
}

pub fn default_session_dir(data_dir: &Path, id: SessionId) -> PathBuf {
    data_dir.join("sessions").join(id.to_string())
}

impl Recorder {
    /// Start recording. Returns once the session exists in the journal and
    /// capture is running.
    pub fn start(cfg: RecorderConfig) -> Result<RecorderHandle> {
        cfg.validate()?;
        #[cfg(windows)]
        {
            win::start(cfg)
        }
        #[cfg(not(windows))]
        {
            Err(crate::UnsupportedPlatform.into())
        }
    }
}

pub struct RecorderHandle {
    #[cfg(windows)]
    inner: win::Inner,
    #[cfg(not(windows))]
    never: std::convert::Infallible,
}

impl RecorderHandle {
    pub fn session_id(&self) -> SessionId {
        #[cfg(windows)]
        {
            self.inner.session_id
        }
        #[cfg(not(windows))]
        match self.never {}
    }

    pub fn session_dir(&self) -> &Path {
        #[cfg(windows)]
        {
            &self.inner.session_dir
        }
        #[cfg(not(windows))]
        match self.never {}
    }

    /// Live counters. Also samples process CPU usage since the last call.
    pub fn stats(&self) -> RecorderStats {
        #[cfg(windows)]
        {
            self.inner.stats()
        }
        #[cfg(not(windows))]
        match self.never {}
    }

    /// Why the pipeline stopped on its own, once it has (`None` while it is
    /// recording). `StopReason::restartable` tells an interruption that a
    /// new session recovers from (suspend, monitor unplugged, device lost)
    /// from an error.
    pub fn stop_reason(&self) -> Option<StopReason> {
        #[cfg(windows)]
        {
            self.inner.counters.stop_reason()
        }
        #[cfg(not(windows))]
        match self.never {}
    }

    /// The recorded monitor, where its image sits in the video, and the
    /// desktop topology, as of now.
    pub fn geometry(&self) -> Option<DisplayGeometry> {
        #[cfg(windows)]
        {
            self.inner.counters.geometry()
        }
        #[cfg(not(windows))]
        match self.never {}
    }

    /// True once the pipeline stopped on its own (an error, or an
    /// interruption such as a suspend; see [`RecorderHandle::stop_reason`]).
    /// The caller should `stop()` to seal what was recorded.
    pub fn is_failed(&self) -> bool {
        #[cfg(windows)]
        {
            self.inner
                .counters
                .failed
                .load(std::sync::atomic::Ordering::Relaxed)
        }
        #[cfg(not(windows))]
        match self.never {}
    }

    /// Pause or resume input logging. Emits an `InputLogging` event when the
    /// state changes; while paused no input or focus event is recorded.
    /// Context events that carry no user input (display geometry, lock
    /// state, audio endpoint changes, video gaps) are still recorded.
    pub fn set_input_logging(&self, enabled: bool) {
        #[cfg(windows)]
        {
            self.inner.set_input_logging(enabled)
        }
        #[cfg(not(windows))]
        {
            let _ = enabled;
            match self.never {}
        }
    }

    /// Replace the redaction rules of the running session. They apply to
    /// whatever is in the foreground right now: a newly blocked
    /// application goes black with the next frame. Rules that do not
    /// validate are refused and the old ones stay.
    pub fn set_redaction_rules(&self, rules: RedactionRules) -> Result<()> {
        rules
            .validate()
            .map_err(|e| anyhow::anyhow!("redaction rules: {e}"))?;
        #[cfg(windows)]
        {
            self.inner.redaction.set_rules(rules);
            Ok(())
        }
        #[cfg(not(windows))]
        match self.never {}
    }

    /// Stop all threads, seal the last segment and mark the session stopped.
    pub fn stop(self) -> Result<RecorderSummary> {
        self.stop_because(StopReason::Requested)
    }

    /// [`RecorderHandle::stop`], saying why the caller stops: `Requested`
    /// for the user's own stop, `SessionEnd` when Windows ends the
    /// session, `AppUpdate` before the caller installs an update of
    /// itself. The reason is what the summary and the journal's
    /// `recorder_stopped` event say, unless the pipeline had already
    /// stopped on its own: then its own reason stands.
    pub fn stop_because(self, reason: StopReason) -> Result<RecorderSummary> {
        #[cfg(windows)]
        {
            let mut inner = self.inner;
            inner.counters.ask_stop(reason);
            inner.shutdown()
        }
        #[cfg(not(windows))]
        {
            let _ = reason;
            match self.never {}
        }
    }
}

#[cfg(windows)]
mod win {
    use super::*;
    use crate::audio::AudioThread;
    use crate::clock::SessionClock;
    use crate::config::OnSealed;
    use crate::gate::{Gate, SinkMsg};
    use crate::input::{self, InputThread};
    use crate::power::PowerWatch;
    use crate::redact_win::{self, RedactionShared};
    use crate::stats::Counters;
    use crate::stop::reason_or;
    use crate::sysinfo::{self, CpuMeter};
    use crate::video::{VideoReady, VideoSettings, VideoThread};
    use anyhow::{anyhow, bail, Context};
    use crossbeam_channel::{bounded, Sender};
    use segcap_core::journal::Journal;
    use segcap_core::model::{SessionMeta, SessionState};
    use segcap_core::segmenter::{Segmenter, SegmenterConfig};
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant};

    const CHANNEL_CAPACITY: usize = 2048;
    const INPUT_JOIN_TIMEOUT: Duration = Duration::from_secs(2);
    /// The focus probe may be inside a call into another application.
    const PROBE_JOIN_TIMEOUT: Duration = Duration::from_secs(1);
    /// Finishing the last segment includes an fsync; allow it time, but
    /// never hang `stop()` on a dead disk.
    const SEGMENTER_JOIN_TIMEOUT: Duration = Duration::from_secs(30);

    pub struct Inner {
        pub session_id: SessionId,
        pub session_dir: PathBuf,
        pub counters: Arc<Counters>,
        stop: Arc<AtomicBool>,
        tx: Option<Sender<SinkMsg>>,
        clock: SessionClock,
        input_enabled: Arc<AtomicBool>,
        input_configured: bool,
        audio: bool,
        video: Option<JoinHandle<()>>,
        audio_thread: Option<JoinHandle<()>>,
        input_thread: Option<(JoinHandle<()>, Arc<AtomicU32>)>,
        pub redaction: Arc<RedactionShared>,
        focus_probe: Option<JoinHandle<()>>,
        power: Option<PowerWatch>,
        segmenter: Option<JoinHandle<Result<Vec<SealedInfo>>>>,
        cpu: Mutex<CpuMeter>,
        started: Instant,
        done: bool,
    }

    fn spawn<T: Send + 'static>(
        name: &str,
        f: impl FnOnce() -> T + Send + 'static,
    ) -> Result<JoinHandle<T>> {
        std::thread::Builder::new()
            .name(name.into())
            .spawn(f)
            .with_context(|| format!("spawning thread {name}"))
    }

    pub fn start(cfg: RecorderConfig) -> Result<RecorderHandle> {
        sysinfo::set_dpi_awareness();
        crate::mf::startup()?;
        let session_id = SessionId::new();
        let session_dir = cfg
            .session_dir
            .clone()
            .unwrap_or_else(|| default_session_dir(&cfg.data_dir, session_id));
        std::fs::create_dir_all(&session_dir)
            .with_context(|| format!("creating session directory {}", session_dir.display()))?;
        let counters = Arc::new(Counters::default());
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = bounded::<SinkMsg>(CHANNEL_CAPACITY);

        // 1. Video stack.
        let (vready_tx, vready_rx) = bounded(1);
        let (vgo_tx, vgo_rx) = bounded::<(SessionClock, Arc<RedactionShared>)>(1);
        let vt = VideoThread {
            settings: VideoSettings {
                monitor: cfg.monitor,
                monitor_id: cfg.monitor_id.clone(),
                method: cfg.capture_method,
                fps: cfg.fps,
                bitrate: cfg.bitrate,
                output_size: cfg.output_size,
                pref: cfg.encoder_pref,
                allow_heavy_software: cfg.allow_heavy_software_encode,
            },
            tx: tx.clone(),
            stop: stop.clone(),
            counters: counters.clone(),
        };
        let video = spawn("segcap-video", move || vt.run(vready_tx, vgo_rx))?;
        let vinfo: VideoReady = match vready_rx.recv_timeout(Duration::from_secs(30)) {
            Ok(Ok(v)) => v,
            Ok(Err(e)) => {
                let _ = video.join();
                return Err(e.context("starting the video pipeline"));
            }
            Err(_) => return Err(anyhow!("video pipeline did not initialise within 30 s")),
        };
        *counters.encoder.lock().unwrap_or_else(|p| p.into_inner()) = Some(vinfo.encoder.clone());
        *counters
            .capture_method
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(vinfo.capture_method.to_string());
        // Known before any thread runs, so the handle and the input thread
        // never see a session without geometry.
        counters.set_geometry(vinfo.geometry.clone());
        for n in &vinfo.notices {
            counters.add_notice(n.clone());
        }

        // 2. Audio stack. The session has an audio track whenever the AAC
        // encoder exists, whether or not an output device is present right
        // now: the track carries silence until one appears. Only a missing
        // encoder means no track.
        let mut audio_go = None;
        let mut audio_thread = None;
        let mut audio = false;
        if cfg.audio {
            let (aready_tx, aready_rx) = bounded(1);
            let (ago_tx, ago_rx) = bounded::<(SessionClock, Arc<RedactionShared>)>(1);
            let at = AudioThread {
                tx: tx.clone(),
                stop: stop.clone(),
                counters: counters.clone(),
            };
            let h = spawn("segcap-audio", move || at.run(aready_tx, ago_rx))?;
            match aready_rx.recv_timeout(Duration::from_secs(15)) {
                Ok(Ok(desc)) => {
                    tracing::info!(source = %desc, "audio capture ready");
                    audio = true;
                    audio_go = Some(ago_tx);
                    audio_thread = Some(h);
                }
                Ok(Err(e)) => {
                    tracing::warn!(error = %format!("{e:#}"), "no AAC encoder; recording video without an audio track");
                    counters.add_notice(
                        "no audio track: the AAC encoder is unavailable on this system".into(),
                    );
                    let _ = h.join();
                }
                Err(_) => tracing::warn!("audio initialisation timed out; recording without audio"),
            }
        }

        // 3. Session metadata, before any sample exists.
        let meta = SessionMeta {
            session_id,
            started_at: rfc3339_utc(SystemTime::now()),
            device_name: sysinfo::computer_name(),
            os_version: sysinfo::os_version(),
            width: vinfo.width,
            height: vinfo.height,
            fps: vinfo.fps,
            video_codec: cfg.codec.to_model(),
            encoder_name: vinfo.encoder.name.clone(),
            hardware_encoder: vinfo.encoder.hardware,
            audio,
            input_events: cfg.input_events,
            segment_target_hns: cfg.segment_target,
        };
        let journal = cfg.journal.clone();
        if let Err(e) = journal.create_session(&meta, &session_dir) {
            stop.store(true, Ordering::Release);
            drop(vgo_tx);
            drop(audio_go);
            let _ = video.join();
            if let Some(h) = audio_thread {
                let _ = h.join();
            }
            return Err(e.context("journal.create_session"));
        }
        tracing::info!(
            session = %session_id,
            dir = %session_dir.display(),
            encoder = %meta.encoder_name,
            hardware = meta.hardware_encoder,
            size = format_args!("{}x{}", meta.width, meta.height),
            fps = meta.fps,
            audio,
            input_events = cfg.input_events,
            capture_method = vinfo.capture_method,
            monitor = %vinfo.monitor.device_name,
            monitor_id = %vinfo.monitor.stable_id,
            "session created"
        );

        // 4. Segmenter thread.
        let seg_cfg = (session_id, session_dir.clone(), cfg.segment_target);
        let on_sealed = cfg.on_sealed;
        let seg_counters = counters.clone();
        let seg_stop = stop.clone();
        let seg_journal = journal.clone();
        // The segmenter runs at normal priority, like the capture threads.
        // A lower one would let any busy process on the machine starve it;
        // the queue would fill and video would be dropped for want of CPU
        // while the disk sat idle.
        let segmenter = spawn("segcap-segmenter", move || {
            segmenter_thread(
                rx,
                seg_journal,
                seg_cfg,
                audio,
                on_sealed,
                seg_counters,
                seg_stop,
            )
        })?;

        // 5. Go.
        let clock = SessionClock::start();
        // Suspend ends the session (typed, restartable) before the machine
        // sleeps. Without the notification the clock jump after resume
        // still does, just later.
        let power = match PowerWatch::register(counters.clone(), stop.clone(), tx.clone()) {
            Ok(p) => Some(p),
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), "suspend notifications unavailable; a suspend is detected after resume instead");
                None
            }
        };
        // Asked here, not earlier: a pause the caller requested while the
        // devices were coming up is honoured before any input is recorded.
        // (`cfg` is partly moved by now, hence the free function.)
        let paused = crate::config::starts_paused(
            cfg.input_logging_paused,
            cfg.input_logging_pause_request.as_deref(),
        );
        let (logging, paused_event) = initial_input_logging(cfg.input_events, paused, clock.now());
        let input_enabled = Arc::new(AtomicBool::new(logging));
        // What may be recorded is decided in one place for all threads.
        // Until the first of them has looked at the foreground window,
        // nothing may: the first frame is black unless that look, made
        // before the frame is encoded, finds a window that is clear.
        let (redaction, kicked) = RedactionShared::new(
            cfg.redaction.clone(),
            logging,
            tx.clone(),
            counters.clone(),
            clock,
        );
        let focus_probe = {
            let (shared, stop) = (redaction.clone(), stop.clone());
            spawn("segcap-focus-probe", move || {
                redact_win::run_focus_probe(shared, kicked, stop)
            })?
        };
        let _ = vgo_tx.send((clock, redaction.clone()));
        if let Some(g) = audio_go {
            let _ = g.send((clock, redaction.clone()));
        }
        // Queued before the input thread exists, so no input or focus
        // event can precede it. Context events from the video and audio
        // threads, which are already running (the display geometry at
        // t = 0, the audio endpoint), may; they carry no user input and
        // are recorded whether logging is paused or not.
        if let Some(e) = paused_event {
            // Worth a short wait: a reader relies on it to know that the
            // absence of input at the start is a pause, not idleness.
            let queued =
                crate::gate::send_within(&tx, SinkMsg::Event(e), Duration::from_millis(250));
            if queued.is_err() {
                counters
                    .input_events_dropped
                    .fetch_add(1, Ordering::Relaxed);
            }
        }
        // The thread runs even with input events off: it also owns the
        // lock/unlock notifications, which are context, not input.
        let input_thread = {
            let (iready_tx, iready_rx) = bounded(1);
            let it = InputThread {
                tx: tx.clone(),
                enabled: input_enabled.clone(),
                install_hooks: cfg.input_events,
                capture_titles: cfg.capture_window_titles,
                counters: counters.clone(),
                redaction: redaction.clone(),
                frame_interval: segcap_core::model::HNS_PER_SEC / vinfo.fps.max(1) as i64,
                thread_id: Arc::new(AtomicU32::new(0)),
            };
            let tid = it.thread_id.clone();
            let h = spawn("segcap-input", move || it.run(clock, iready_tx))?;
            match iready_rx.recv_timeout(Duration::from_secs(5)) {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    let _ = journal.log_event(
                        session_id,
                        "input_hooks_failed",
                        &serde_json::json!({ "error": format!("{e:#}") }),
                    );
                }
                Err(_) => {
                    tracing::warn!("input hook thread did not report readiness within 5 s");
                }
            }
            Some((h, tid))
        };

        Ok(RecorderHandle {
            inner: Inner {
                session_id,
                session_dir,
                counters,
                stop,
                tx: Some(tx),
                clock,
                input_enabled,
                input_configured: cfg.input_events,
                audio,
                video: Some(video),
                audio_thread,
                input_thread,
                redaction,
                focus_probe: Some(focus_probe),
                power,
                segmenter: Some(segmenter),
                cpu: Mutex::new(CpuMeter::new()),
                started: Instant::now(),
                done: false,
            },
        })
    }

    fn segmenter_thread(
        rx: crossbeam_channel::Receiver<SinkMsg>,
        journal: Journal,
        (session_id, dir, segment_target): (SessionId, PathBuf, i64),
        audio: bool,
        on_sealed: Option<OnSealed>,
        counters: Arc<Counters>,
        stop: Arc<AtomicBool>,
    ) -> Result<Vec<SealedInfo>> {
        let factory_journal = journal.clone();
        let factory_dir = dir.clone();
        let mut gate = Gate::new(audio, move |video, audio_cfg| {
            tracing::info!(
                width = video.width,
                height = video.height,
                fps = video.fps,
                audio = audio_cfg.is_some(),
                "starting segmenter"
            );
            Segmenter::new(
                SegmenterConfig {
                    session_id,
                    dir: factory_dir,
                    segment_target,
                    video,
                    audio: audio_cfg,
                },
                factory_journal,
            )
        });
        let mut sealed_all = Vec::new();
        let report = |s: segcap_core::segmenter::SealedSegment,
                      sealed_all: &mut Vec<SealedInfo>| {
            counters.segments_sealed.fetch_add(1, Ordering::Relaxed);
            counters
                .current_segment
                .store(s.index + 1, Ordering::Relaxed);
            tracing::info!(index = s.index, path = %s.path.display(), "segment sealed");
            sealed_all.push(SealedInfo {
                index: s.index,
                path: s.path.clone(),
                events_path: s.events_path.clone(),
            });
            if let Some(cb) = &on_sealed {
                // A panicking callback must not take the recording down.
                if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| cb(s))).is_err() {
                    tracing::error!("on_sealed callback panicked");
                }
            }
        };
        let fail = |reason: StopReason, source: &str, error: String| {
            counters.set_stop(reason, format!("{source}: {error}"));
            stop.store(true, Ordering::Release);
            // An interruption is not an error; it is recorded once, as the
            // stop reason, below.
            if reason.restartable() {
                return;
            }
            if let Err(e) = journal.log_event(
                session_id,
                "recorder_error",
                &serde_json::json!({ "source": source, "error": error, "reason": reason }),
            ) {
                tracing::warn!(error = %format!("{e:#}"), "could not log recorder_error to the journal");
            }
        };
        while let Ok(msg) = rx.recv() {
            match msg {
                SinkMsg::Fatal {
                    reason,
                    source,
                    error,
                } => {
                    fail(reason, source, error);
                    break;
                }
                // Shutdown asked for the last segment to be sealed. Producers
                // that matter are joined by now; an abandoned one may still
                // hold a sender, so waiting for a disconnect could hang.
                SinkMsg::Stop => break,
                SinkMsg::Notice { kind, detail } => {
                    if let Err(e) = journal.log_event(session_id, kind, &detail) {
                        tracing::warn!(error = %format!("{e:#}"), kind, "could not log a session event to the journal");
                    }
                }
                msg => match gate.handle(msg) {
                    Ok(sealed) => sealed.into_iter().for_each(|s| report(s, &mut sealed_all)),
                    Err(e) => {
                        tracing::error!(error = %format!("{e:#}"), "segmenter failed");
                        fail(
                            reason_or(&e, StopReason::WriteError),
                            "segmenter",
                            format!("{e:#}"),
                        );
                        break;
                    }
                },
            }
        }
        // Drain whatever producers still send while they shut down so their
        // sends cannot block, without writing more after a failure.
        let failed = counters.failed.load(Ordering::Relaxed);
        if failed {
            std::thread::spawn(move || while rx.recv().is_ok() {});
        }
        let started = gate.started();
        let counters_gate = gate.counters();
        if counters_gate.out_of_order > 0
            || counters_gate.overflow > 0
            || counters_gate.audio_ahead > 0
        {
            tracing::warn!(
                out_of_order = counters_gate.out_of_order,
                overflow = counters_gate.overflow,
                audio_ahead = counters_gate.audio_ahead,
                "samples dropped at the segmenter gate"
            );
        }
        let finished = gate.finish().and_then(|sealed| {
            sealed.into_iter().for_each(|s| report(s, &mut sealed_all));
            if !started {
                // No keyframe ever arrived; the segmenter never ran, so mark
                // the session stopped ourselves (recovery would otherwise
                // flag it as interrupted).
                journal.set_session_state(session_id, SessionState::Stopped)?;
            }
            Ok(())
        });
        if let Err(e) = &finished {
            counters.set_stop(
                reason_or(e, StopReason::WriteError),
                format!("sealing the last segment: {e:#}"),
            );
        }
        // The one place every session records how it ended.
        let reason = counters.final_reason();
        let message = if reason.is_abnormal() {
            counters
                .error
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone()
        } else {
            None
        };
        tracing::info!(reason = %reason, restartable = reason.restartable(), "recorder stopped");
        if let Err(e) = journal.log_event(
            session_id,
            "recorder_stopped",
            &serde_json::json!({
                "reason": reason,
                "restartable": reason.restartable(),
                "message": message,
                "segments": sealed_all.len(),
            }),
        ) {
            tracing::warn!(error = %format!("{e:#}"), "could not log recorder_stopped to the journal");
        }
        counters.segmenter_done.store(true, Ordering::Release);
        finished?;
        Ok(sealed_all)
    }

    impl Inner {
        pub fn stats(&self) -> RecorderStats {
            let cpu = self.cpu.lock().unwrap_or_else(|p| p.into_inner()).sample();
            self.counters.snapshot(cpu)
        }

        pub fn set_input_logging(&self, enabled: bool) {
            if !self.input_configured {
                return;
            }
            let prev = self.input_enabled.swap(enabled, Ordering::AcqRel);
            if prev == enabled {
                return;
            }
            tracing::info!(enabled, "input logging toggled");
            if !enabled {
                // Closes a password-field redaction and writes its counts
                // before the stream says that logging is off.
                self.redaction.set_keys_logging(false);
            }
            if let Some(tx) = &self.tx {
                let e = InputEvent {
                    t_hns: self.clock.now(),
                    kind: InputEventKind::InputLogging { enabled },
                };
                if tx.try_send(SinkMsg::Event(e)).is_err() {
                    self.counters
                        .input_events_dropped
                        .fetch_add(1, Ordering::Relaxed);
                }
            }
            if enabled {
                self.redaction.set_keys_logging(true);
            }
        }

        pub fn shutdown(&mut self) -> Result<RecorderSummary> {
            self.done = true;
            self.stop.store(true, Ordering::Release);
            // No more suspend callbacks into a pipeline that is going away.
            self.power.take();
            if let Some((h, tid)) = self.input_thread.take() {
                // The thread id is published before the hooks are installed,
                // so WM_QUIT always reaches the message loop. A thread that
                // still does not exit is abandoned rather than hanging stop().
                let tid = tid.load(Ordering::Acquire);
                if tid != 0 {
                    input::post_quit(tid);
                }
                if join_within(h, INPUT_JOIN_TIMEOUT).is_none() {
                    tracing::warn!("input hook thread did not exit within 2 s; abandoning it");
                }
            }
            if let Some(h) = self.video.take() {
                if h.join().is_err() {
                    self.counters.set_error("video thread panicked".into());
                }
            }
            if let Some(h) = self.audio_thread.take() {
                if h.join().is_err() {
                    tracing::error!("audio thread panicked");
                }
            }
            // Counts of redacted input not yet written.
            self.redaction.finish();
            if let Some(h) = self.focus_probe.take() {
                // It checks the stop flag at least every 200 ms, unless it
                // is waiting for an application that does not answer.
                if join_within(h, PROBE_JOIN_TIMEOUT).is_none() {
                    tracing::warn!("focus probe thread did not exit within 1 s; abandoning it");
                }
            }
            // Everything the video and audio threads sent is queued ahead of
            // this, so the segmenter writes it all and then seals. Dropping
            // our sender is not enough: an abandoned input thread still
            // holds one and the channel would never disconnect.
            if let Some(tx) = self.tx.take() {
                match tx.send_timeout(SinkMsg::Stop, crate::gate::SEND_TIMEOUT) {
                    Ok(()) => {}
                    // The segmenter already finished (for example after a
                    // fatal error); nothing to stop.
                    Err(crossbeam_channel::SendTimeoutError::Disconnected(_)) => {}
                    Err(crossbeam_channel::SendTimeoutError::Timeout(_)) => {
                        tracing::warn!("segmenter did not accept the stop request in time");
                    }
                }
            }
            let segments = match self.segmenter.take() {
                Some(h) => match join_within(h, SEGMENTER_JOIN_TIMEOUT) {
                    Some(r) => r.map_err(|_| anyhow!("segmenter thread panicked"))??,
                    None => {
                        let msg = format!(
                            "segmenter did not finish within {} s (disk stalled?); the open segment will be recovered on the next start",
                            SEGMENTER_JOIN_TIMEOUT.as_secs()
                        );
                        tracing::error!(
                            timeout_s = SEGMENTER_JOIN_TIMEOUT.as_secs(),
                            "segmenter did not finish in time (disk stalled?); the open segment will be recovered on the next start"
                        );
                        self.counters.set_error(msg.clone());
                        bail!(msg);
                    }
                },
                None => Vec::new(),
            };
            let stats = self.stats();
            let stop_reason = self.counters.final_reason();
            Ok(RecorderSummary {
                session_id: self.session_id,
                session_dir: self.session_dir.clone(),
                segments,
                audio: self.audio,
                input_events: self.input_configured,
                duration_secs: self.started.elapsed().as_secs_f64(),
                stop_reason,
                restartable: stop_reason.restartable(),
                slept_secs: self.counters.slept() as f64 / segcap_core::model::HNS_PER_SEC as f64,
                geometry: self.counters.geometry(),
                error: stats.error.clone(),
                stats,
            })
        }
    }

    impl Drop for Inner {
        fn drop(&mut self) {
            if !self.done {
                if let Err(e) = self.shutdown() {
                    tracing::error!(error = %format!("{e:#}"), "recorder shutdown on drop failed");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn join_within_times_out_and_joins() {
        let h = std::thread::spawn(|| 7);
        assert_eq!(join_within(h, Duration::from_secs(5)).unwrap().unwrap(), 7);
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let h = std::thread::spawn(move || {
            let _ = rx.recv();
        });
        assert!(join_within(h, Duration::from_millis(20)).is_none());
        drop(tx);
    }

    #[test]
    fn a_paused_start_opens_the_stream_with_input_logging_off() {
        use crate::gate::SinkMsg;
        use segcap_core::model::Modifiers;

        // Paused: nothing is recorded yet, and the stream says so first.
        let (tx, rx) = crossbeam_channel::bounded(8);
        let (logging, first) = initial_input_logging(true, true, 42);
        assert!(!logging);
        if let Some(e) = first {
            tx.try_send(SinkMsg::Event(e)).unwrap();
        }
        // Whatever the input thread sends once logging is resumed comes after.
        tx.try_send(SinkMsg::Event(InputEvent {
            t_hns: 50,
            kind: InputEventKind::Key {
                vk: 65,
                scan: 30,
                down: true,
                modifiers: Modifiers::default(),
                injected: false,
            },
        }))
        .unwrap();
        match rx.try_recv().unwrap() {
            SinkMsg::Event(e) => {
                assert_eq!(e.t_hns, 42);
                assert_eq!(e.kind, InputEventKind::InputLogging { enabled: false });
            }
            _ => panic!("the first stream message should be the InputLogging event"),
        }

        // The default start records at once and adds nothing to the stream.
        assert_eq!(initial_input_logging(true, false, 42), (true, None));
        // Without input capture there is nothing to pause or announce.
        assert_eq!(initial_input_logging(false, true, 42), (false, None));
        assert_eq!(initial_input_logging(false, false, 42), (false, None));
    }

    #[test]
    fn rfc3339() {
        assert_eq!(rfc3339_utc(UNIX_EPOCH), "1970-01-01T00:00:00Z");
        let t = UNIX_EPOCH + Duration::from_secs(951_782_400); // 2000-02-29
        assert_eq!(rfc3339_utc(t), "2000-02-29T00:00:00Z");
        let t = UNIX_EPOCH + Duration::from_secs(1_796_490_189);
        assert_eq!(rfc3339_utc(t), "2026-12-05T17:03:09Z");
    }
}
