//! Recorder configuration and its validation.

use anyhow::{bail, Result};
use segcap_core::journal::Journal;
use segcap_core::model::{Hns, VideoCodec, HNS_PER_SEC};
use segcap_core::redaction::RedactionRules;
use segcap_core::segmenter::SealedSegment;
use serde::Serialize;
use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// Which monitor to record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MonitorSelector {
    /// The monitor that contains the desktop origin (0, 0).
    #[default]
    Primary,
    /// Zero-based index in the order `segcap-rec probe` lists monitors.
    Index(usize),
}

/// Video codec requested by the user. Only H.264 is supported by the
/// segcap fMP4 muxer today; the others are rejected at config time so the
/// failure is immediate and explicit instead of a broken file later.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CodecChoice {
    #[default]
    H264,
    Hevc,
    Av1,
}

impl CodecChoice {
    pub fn to_model(self) -> VideoCodec {
        match self {
            Self::H264 => VideoCodec::H264,
            Self::Hevc => VideoCodec::Hevc,
            Self::Av1 => VideoCodec::Av1,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EncoderPreference {
    /// Hardware MFT on the capture adapter if one works, else the Microsoft
    /// software encoder.
    #[default]
    Auto,
    /// Hardware only; fail if no hardware MFT can be configured.
    Hardware,
    /// Microsoft software H.264 encoder only.
    Software,
}

impl FromStr for EncoderPreference {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        Ok(match s.to_ascii_lowercase().as_str() {
            "auto" => Self::Auto,
            "hw" | "hardware" => Self::Hardware,
            "sw" | "software" => Self::Software,
            other => bail!("unknown encoder preference {other:?} (expected auto, hw or sw)"),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureMethod {
    /// Windows.Graphics.Capture if supported, else DXGI Desktop Duplication.
    #[default]
    Auto,
    Wgc,
    DxgiDuplication,
}

impl FromStr for CaptureMethod {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        Ok(match s.to_ascii_lowercase().as_str() {
            "auto" => Self::Auto,
            "wgc" => Self::Wgc,
            "dxgi" | "dxgi_duplication" | "duplication" => Self::DxgiDuplication,
            other => bail!("unknown capture method {other:?} (expected auto, wgc or dxgi)"),
        })
    }
}

/// Callback invoked on the segmenter thread every time a segment is sealed.
pub type OnSealed = Box<dyn Fn(SealedSegment) + Send>;

pub struct RecorderConfig {
    /// Root data directory (holds the journal and the `sessions/` tree).
    pub data_dir: PathBuf,
    /// Directory for this session's segment files. `None` means
    /// `<data_dir>/sessions/<session id>`.
    pub session_dir: Option<PathBuf>,
    /// Open journal. `Journal` is a cheap clonable handle.
    pub journal: Journal,
    pub monitor: MonitorSelector,
    /// Record the monitor with this stable id (the `stable_id` that
    /// `segcap-rec probe` prints, or a GDI device name such as
    /// `\\.\DISPLAY2`). Takes precedence over `monitor`. Starting fails
    /// when no attached monitor has this id; the recorder never picks a
    /// different screen instead.
    pub monitor_id: Option<String>,
    /// Constant output frame rate.
    pub fps: u32,
    /// Target video bitrate in bits per second. `None` picks one from the
    /// output resolution and frame rate (see [`crate::geometry::default_bitrate`]).
    pub bitrate: Option<u32>,
    pub codec: CodecChoice,
    pub encoder_pref: EncoderPreference,
    pub capture_method: CaptureMethod,
    /// Output size override. `None` means the monitor's native resolution
    /// rounded down to even dimensions, reduced to at most 4096x2304 (see
    /// [`crate::geometry::clamp_output_size`]).
    pub output_size: Option<(u32, u32)>,
    /// When only a software encoder is available the recorder limits itself
    /// to 1920x1080 at 30 fps (and says so in the stats notices), because
    /// software H.264 above that costs more CPU than a background recorder
    /// should take. Set this to keep the requested size and frame rate.
    pub allow_heavy_software_encode: bool,
    pub audio: bool,
    /// Log user input: keys, mouse, focus changes. When false no hook is
    /// installed and `SessionMeta::input_events` is false, but the event
    /// file next to each segment is still written: it holds the context
    /// events that carry no user input (display geometry, workstation lock
    /// and unlock, audio endpoint changes, video gaps).
    pub input_events: bool,
    /// Record foreground window titles in `FocusChange` events. Titles can
    /// contain document names, so this is separate from `input_events`;
    /// when false the title is always an empty string.
    pub capture_window_titles: bool,
    /// Start with input logging paused: the hooks are installed (when
    /// `input_events` is set) but nothing is recorded until
    /// `RecorderHandle::set_input_logging(true)`. The stream starts with an
    /// `InputLogging { enabled: false }` event.
    pub input_logging_paused: bool,
    /// A pause request shared with the caller. `Recorder::start` can take
    /// seconds, and the caller has no handle to pause until it returns; this
    /// flag is read when the pipeline goes live, just before the input
    /// thread is created. If it is `true` then, the session starts paused
    /// exactly as with `input_logging_paused`. After the start, pausing and
    /// resuming go through `RecorderHandle::set_input_logging`.
    pub input_logging_pause_request: Option<Arc<AtomicBool>>,
    /// Which applications are never recorded (see `docs/privacy.md`). The
    /// default is the built-in blocklist. Keys typed into password fields
    /// are left out whatever this says. Can be replaced while recording
    /// with `RecorderHandle::set_redaction_rules`.
    pub redaction: RedactionRules,
    pub segment_target: Hns,
    pub on_sealed: Option<OnSealed>,
}

impl RecorderConfig {
    pub const DEFAULT_FPS: u32 = 60;
    pub const DEFAULT_SEGMENT_TARGET: Hns = 4 * HNS_PER_SEC;

    /// Defaults: primary monitor, 60 fps, H.264, automatic encoder and
    /// capture method, audio and input events on, 4 second segments.
    pub fn new(data_dir: impl Into<PathBuf>, journal: Journal) -> Self {
        Self {
            data_dir: data_dir.into(),
            session_dir: None,
            journal,
            monitor: MonitorSelector::Primary,
            monitor_id: None,
            fps: Self::DEFAULT_FPS,
            bitrate: None,
            codec: CodecChoice::H264,
            encoder_pref: EncoderPreference::Auto,
            capture_method: CaptureMethod::Auto,
            output_size: None,
            allow_heavy_software_encode: false,
            audio: true,
            input_events: true,
            capture_window_titles: true,
            input_logging_paused: false,
            input_logging_pause_request: None,
            redaction: RedactionRules::default(),
            segment_target: Self::DEFAULT_SEGMENT_TARGET,
            on_sealed: None,
        }
    }

    /// Whether the session starts with input logging paused, asked at the
    /// moment the pipeline goes live: the static choice, or a pause the
    /// caller requested through the shared flag in the meantime.
    pub fn starts_paused(&self) -> bool {
        starts_paused(
            self.input_logging_paused,
            self.input_logging_pause_request.as_deref(),
        )
    }

    /// Reject configurations the pipeline cannot honour. Called by
    /// `Recorder::start` before any device is touched.
    pub fn validate(&self) -> Result<()> {
        self.redaction
            .validate()
            .map_err(|e| anyhow::anyhow!("redaction rules: {e}"))?;
        validate_parts(
            self.fps,
            self.bitrate,
            self.codec,
            self.output_size,
            self.segment_target,
        )
    }
}

pub(crate) fn starts_paused(paused: bool, request: Option<&AtomicBool>) -> bool {
    paused || request.is_some_and(|flag| flag.load(Ordering::Acquire))
}

pub(crate) fn validate_parts(
    fps: u32,
    bitrate: Option<u32>,
    codec: CodecChoice,
    output_size: Option<(u32, u32)>,
    segment_target: Hns,
) -> Result<()> {
    if !(1..=240).contains(&fps) {
        bail!("fps must be between 1 and 240, got {fps}");
    }
    match codec {
        CodecChoice::H264 => {}
        CodecChoice::Hevc | CodecChoice::Av1 => bail!(
            "video codec {codec:?} is not yet supported by the segcap fMP4 muxer \
             (segcap-core writes avc1 tracks only); use H264"
        ),
    }
    if let Some(b) = bitrate {
        if !(100_000..=200_000_000).contains(&b) {
            bail!("bitrate must be between 100 kbit/s and 200 Mbit/s, got {b} bit/s");
        }
    }
    if let Some((w, h)) = output_size {
        if w < 64 || h < 64 || w > 8192 || h > 8192 || w % 2 != 0 || h % 2 != 0 {
            bail!("output size must be even and between 64x64 and 8192x8192, got {w}x{h}");
        }
    }
    if segment_target < HNS_PER_SEC {
        bail!(
            "segment target must be at least 1 second (the GOP length), got {segment_target} hns"
        );
    }
    Ok(())
}

impl fmt::Debug for RecorderConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RecorderConfig")
            .field("data_dir", &self.data_dir)
            .field("session_dir", &self.session_dir)
            .field("monitor", &self.monitor)
            .field("monitor_id", &self.monitor_id)
            .field("fps", &self.fps)
            .field("bitrate", &self.bitrate)
            .field("codec", &self.codec)
            .field("encoder_pref", &self.encoder_pref)
            .field("capture_method", &self.capture_method)
            .field("output_size", &self.output_size)
            .field(
                "allow_heavy_software_encode",
                &self.allow_heavy_software_encode,
            )
            .field("audio", &self.audio)
            .field("input_events", &self.input_events)
            .field("capture_window_titles", &self.capture_window_titles)
            .field("input_logging_paused", &self.input_logging_paused)
            .field(
                "input_logging_pause_request",
                &self
                    .input_logging_pause_request
                    .as_ref()
                    .map(|flag| flag.load(Ordering::Acquire)),
            )
            .field("segment_target", &self.segment_target)
            .field("on_sealed", &self.on_sealed.is_some())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_unsupported_codecs_with_clear_message() {
        let err = validate_parts(60, None, CodecChoice::Hevc, None, HNS_PER_SEC * 10)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("not yet supported by the segcap fMP4 muxer"),
            "{err}"
        );
        assert!(validate_parts(60, None, CodecChoice::Av1, None, HNS_PER_SEC).is_err());
        assert!(validate_parts(60, None, CodecChoice::H264, None, HNS_PER_SEC).is_ok());
    }

    #[test]
    fn rejects_bad_numbers() {
        assert!(validate_parts(0, None, CodecChoice::H264, None, HNS_PER_SEC).is_err());
        assert!(validate_parts(300, None, CodecChoice::H264, None, HNS_PER_SEC).is_err());
        assert!(validate_parts(30, Some(10), CodecChoice::H264, None, HNS_PER_SEC).is_err());
        assert!(
            validate_parts(30, None, CodecChoice::H264, Some((1921, 1080)), HNS_PER_SEC).is_err()
        );
        assert!(validate_parts(30, None, CodecChoice::H264, None, HNS_PER_SEC / 2).is_err());
    }

    #[test]
    fn a_pause_requested_while_starting_is_seen_when_the_pipeline_goes_live() {
        assert!(!starts_paused(false, None));
        // The caller keeps the flag and flips it while `start` is running.
        let request = AtomicBool::new(false);
        assert!(!starts_paused(false, Some(&request)));
        request.store(true, Ordering::Release);
        assert!(starts_paused(false, Some(&request)));
        request.store(false, Ordering::Release);
        assert!(!starts_paused(false, Some(&request)));
        // The static choice still works on its own.
        assert!(starts_paused(true, None));
        assert!(starts_paused(true, Some(&request)));
    }

    #[test]
    fn parses_cli_values() {
        assert_eq!(
            "sw".parse::<EncoderPreference>().unwrap(),
            EncoderPreference::Software
        );
        assert_eq!(
            "HW".parse::<EncoderPreference>().unwrap(),
            EncoderPreference::Hardware
        );
        assert_eq!(
            "dxgi".parse::<CaptureMethod>().unwrap(),
            CaptureMethod::DxgiDuplication
        );
        assert!("nvenc".parse::<EncoderPreference>().is_err());
    }
}
