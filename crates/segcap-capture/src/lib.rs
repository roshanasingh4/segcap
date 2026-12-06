//! segcap-capture: the native Windows recording pipeline.
//!
//! ```text
//!  Windows.Graphics.Capture ─┐            ┌─ D3D11 video processor ─┐
//!  (or DXGI duplication)     ├─ BGRA tex ─┤  BGRA -> NV12 + scale   ├─ MF H.264 MFT ─┐
//!                            ┘            └─ (CPU fallback)         ┘  (HW or SW)    │
//!  WASAPI loopback ─ PCM f32 -> s16 stereo 48k ─ silence fill ─ MF AAC MFT ──────────┤
//!  Low-level hooks + WinEvents ─ InputEvent (coalesced) ─────────────────────────────┤
//!                                                                                    v
//!                                                  segmenter thread (segcap_core::segmenter)
//! ```
//!
//! Everything that touches Windows APIs is behind `#[cfg(windows)]`. The
//! platform-neutral pieces (clock math, frame pacing, PCM conversion, audio
//! timeline, mouse coalescing, CPU colour conversion, the sample gate) are
//! plain Rust and unit tested on every platform. On non-Windows targets the
//! public API still exists and returns [`UnsupportedPlatform`] errors, so the
//! workspace builds and tests on Linux CI.
//!
//! Entry points:
//!
//! - [`Recorder::start`] with a [`RecorderConfig`] starts a session and
//!   returns a [`RecorderHandle`]: live [`RecorderStats`], the
//!   [`StopReason`] once the pipeline stops on its own, and
//!   [`RecorderHandle::stop`], which seals the last segment and returns a
//!   [`RecorderSummary`]. What a session contains: `docs/capture.md`.
//! - [`redaction`]: what capture-time redaction blacks out or leaves out,
//!   as plain decisions (`docs/privacy.md`); [`store_app`]: what is kept
//!   and read ahead to name Store applications from their packages.
//! - [`host`]: facts about the machine the tray app acts on (free disk
//!   space, network cost and battery, autostart, sign-out, proxies,
//!   priority, the recorder's own window).
//! - [`bench`](mod@bench): the overhead benchmark (`docs/benchmark.md`).
//! - Binaries: `segcap-rec` (record from the command line, one JSON line
//!   per sealed segment) and `segcap-bench`.

pub mod aac;
pub mod bench;
pub mod clock;
pub mod coalesce;
pub mod config;
pub mod cpu_convert;
pub mod cursor;
pub mod gate;
pub mod geometry;
pub mod holes;
pub mod host;
pub mod instance;
pub mod latency;
pub mod pacing;
pub mod pcm;
pub mod pipeline;
pub mod probe;
pub mod redaction;
pub mod stall;
pub mod stats;
pub mod stop;
pub mod store_app;
pub mod timeline;

#[cfg(windows)]
mod audio;
#[cfg(windows)]
mod convert;
#[cfg(windows)]
mod d3d;
#[cfg(windows)]
mod dxgi_dup;
#[cfg(windows)]
mod encoder;
#[cfg(windows)]
mod input;
#[cfg(windows)]
mod mf;
#[cfg(windows)]
mod power;
#[cfg(windows)]
mod redact_win;
#[cfg(windows)]
mod source;
#[cfg(windows)]
mod sysinfo;
#[cfg(windows)]
mod video;
#[cfg(windows)]
mod wgc;
#[cfg(windows)]
mod winerr;

pub use config::{CaptureMethod, CodecChoice, EncoderPreference, MonitorSelector, RecorderConfig};
pub use pipeline::{Recorder, RecorderHandle, RecorderSummary};
pub use stats::RecorderStats;
pub use stop::StopReason;

/// Returned by every entry point on platforms other than Windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnsupportedPlatform;

impl std::fmt::Display for UnsupportedPlatform {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "segcap-capture: unsupported platform: screen, audio and input capture require \
             Windows 10 version 1903 or later",
        )
    }
}

impl std::error::Error for UnsupportedPlatform {}

/// Information about the video encoder that was actually selected.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct EncoderInfo {
    /// MFT friendly name, e.g. "NVIDIA H.264 Encoder MFT" or "H264 Encoder MFT".
    pub name: String,
    /// True for a hardware (GPU) MFT.
    pub hardware: bool,
}
