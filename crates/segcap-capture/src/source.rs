//! The capture-source abstraction shared by WGC and DXGI duplication.

use crate::clock::SessionClock;
use crate::config::CaptureMethod;
use crate::d3d::{Monitor, D3D};
use crate::geometry::Rotation;
use crate::{dxgi_dup, wgc};
use anyhow::{bail, Context, Result};
use segcap_core::model::Hns;
use std::time::{Duration, Instant};
use windows::Graphics::Capture::Direct3D11CaptureFrame;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;

/// One captured desktop image on the GPU.
pub struct CapturedFrame {
    /// BGRA texture. Only the top-left `content_width` x `content_height`
    /// region is valid (a WGC texture can be larger than the content for one
    /// frame after a resize).
    pub texture: ID3D11Texture2D,
    /// Capture time on the session clock.
    pub timestamp: Hns,
    pub content_width: u32,
    pub content_height: u32,
    /// How far the image must be turned clockwise to be upright. Always
    /// `None` for WGC (it delivers upright images); DXGI duplication
    /// delivers the unrotated surface of a rotated monitor.
    pub rotation: Rotation,
    /// Keeps the WGC frame (and therefore its pool buffer) alive until the
    /// converter has consumed the texture; closed on drop.
    pub(crate) _hold: Option<WgcFrameHold>,
}

pub(crate) struct WgcFrameHold(pub Direct3D11CaptureFrame);

impl Drop for WgcFrameHold {
    fn drop(&mut self) {
        // Returning the buffer to the pool promptly matters: the pool only
        // has a few buffers.
        let _ = self.0.Close();
    }
}

/// A source of desktop frames.
pub trait FrameSource {
    /// Short name for logs and stats ("wgc", "dxgi_duplication").
    fn name(&self) -> &'static str;
    /// Non-blocking. Returns the newest frame captured since the previous
    /// call (older ones are released) and how many new frames arrived in
    /// total, so the caller can count drops.
    fn poll(&mut self, clock: &SessionClock) -> Result<(Option<CapturedFrame>, u32)>;
    /// Whether the mouse cursor is drawn into the frames right now.
    fn cursor_in_video(&self) -> bool;
}

/// How long WGC gets to deliver its first frame in `Auto` mode before we
/// fall back to DXGI duplication. WGC normally delivers one within a frame
/// interval of `StartCapture`, even for a static desktop.
pub const WGC_FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(2);
/// Total budget for getting a first frame from any capture method.
pub const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(5);

/// Open the capture source for `method` and wait until it has produced a
/// first frame, so a source that opens fine but never delivers (seen with
/// WGC on some remote sessions and with protected content) is detected
/// before the session starts. In `Auto` mode a silent WGC is replaced by
/// DXGI duplication. The first frame is kept and handed out by the first
/// `poll`, so slot 0 of the session has a real image.
///
/// `fps` is the session frame rate; sources that can limit their update rate
/// use it so they do not produce frames nobody encodes.
pub fn open(
    method: CaptureMethod,
    monitor: &Monitor,
    d3d: &D3D,
    fps: u32,
) -> Result<Box<dyn FrameSource>> {
    let started = Instant::now();
    let dev = &monitor.info.device_name;
    let primed = match method {
        CaptureMethod::Wgc => {
            let mut s: Box<dyn FrameSource> = Box::new(wgc::WgcSource::new(monitor, d3d, fps)?);
            let first = first_frame(s.as_mut(), FIRST_FRAME_TIMEOUT)?.with_context(|| {
                format!("Windows.Graphics.Capture started but delivered no frame for monitor {dev} within {} s (try --capture dxgi)", FIRST_FRAME_TIMEOUT.as_secs())
            })?;
            Primed::new(s, first)
        }
        CaptureMethod::DxgiDuplication => {
            let mut s: Box<dyn FrameSource> =
                Box::new(dxgi_dup::DuplicationSource::new(monitor, d3d)?);
            let first = first_frame(s.as_mut(), FIRST_FRAME_TIMEOUT)?.with_context(|| {
                format!("DXGI Desktop Duplication started but delivered no frame for monitor {dev} within {} s", FIRST_FRAME_TIMEOUT.as_secs())
            })?;
            Primed::new(s, first)
        }
        CaptureMethod::Auto => {
            let wgc_problem = if wgc::is_supported() {
                match wgc::WgcSource::new(monitor, d3d, fps) {
                    Ok(s) => {
                        let mut s: Box<dyn FrameSource> = Box::new(s);
                        match first_frame(s.as_mut(), WGC_FIRST_FRAME_TIMEOUT) {
                            Ok(Some(first)) => {
                                return Ok(log_winner(Primed::new(s, first), started))
                            }
                            Ok(None) => format!(
                                "started but delivered no frame within {} s",
                                WGC_FIRST_FRAME_TIMEOUT.as_secs()
                            ),
                            Err(e) => format!("failed while waiting for the first frame: {e:#}"),
                        }
                    }
                    Err(e) => format!("{e:#}"),
                }
            } else {
                "GraphicsCaptureSession::IsSupported() returned false".to_string()
            };
            tracing::warn!(problem = %wgc_problem, "Windows.Graphics.Capture unusable; falling back to DXGI Desktop Duplication");
            let remaining = FIRST_FRAME_TIMEOUT
                .saturating_sub(started.elapsed())
                .max(Duration::from_secs(1));
            let mut s: Box<dyn FrameSource> = match dxgi_dup::DuplicationSource::new(monitor, d3d)
            {
                Ok(s) => Box::new(s),
                Err(dup_err) => bail!(
                    "no capture method works for monitor {dev}: WGC {wgc_problem}; DXGI duplication: {dup_err:#}"
                ),
            };
            match first_frame(s.as_mut(), remaining)? {
                Some(first) => Primed::new(s, first),
                None => bail!(
                    "no capture method produced a frame for monitor {dev}: WGC {wgc_problem}; DXGI duplication delivered no frame within {:.1} s",
                    remaining.as_secs_f64()
                ),
            }
        }
    };
    Ok(log_winner(primed, started))
}

fn log_winner(s: Primed, started: Instant) -> Box<dyn FrameSource> {
    tracing::info!(
        capture_method = s.name(),
        first_frame_ms = started.elapsed().as_millis() as u64,
        "capture source delivering frames"
    );
    Box::new(s)
}

/// Poll `src` until it yields a frame or `timeout` passes. Uses a private
/// clock: the session clock does not exist yet, and `Primed` re-stamps the
/// frame when the session starts.
fn first_frame(src: &mut dyn FrameSource, timeout: Duration) -> Result<Option<CapturedFrame>> {
    let clock = SessionClock::start();
    let deadline = Instant::now() + timeout;
    loop {
        if let (Some(f), _) = src.poll(&clock)? {
            return Ok(Some(f));
        }
        if Instant::now() >= deadline {
            return Ok(None);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A source whose first frame was already fetched while opening.
struct Primed {
    inner: Box<dyn FrameSource>,
    first: Option<CapturedFrame>,
}

impl Primed {
    fn new(inner: Box<dyn FrameSource>, first: CapturedFrame) -> Self {
        Self {
            inner,
            first: Some(first),
        }
    }
}

impl FrameSource for Primed {
    fn name(&self) -> &'static str {
        self.inner.name()
    }

    fn cursor_in_video(&self) -> bool {
        self.inner.cursor_in_video()
    }

    fn poll(&mut self, clock: &SessionClock) -> Result<(Option<CapturedFrame>, u32)> {
        let (newer, n) = self.inner.poll(clock)?;
        match self.first.take() {
            None => Ok((newer, n)),
            // Something newer arrived meanwhile: the primed frame counts as
            // one more superseded frame.
            Some(_) if newer.is_some() => Ok((newer, n + 1)),
            Some(mut first) => {
                first.timestamp = clock.now();
                Ok((Some(first), 1))
            }
        }
    }
}
