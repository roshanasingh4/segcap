//! The capture-source abstraction shared by WGC and DXGI duplication.

use crate::clock::SessionClock;
use crate::config::CaptureMethod;
use crate::d3d::{Monitor, D3D};
use crate::{dxgi_dup, wgc};
use anyhow::{bail, Result};
use segcap_core::model::Hns;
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
    /// Keeps the WGC frame (and therefore its pool buffer) alive until the
    /// converter has consumed the texture; closed on drop.
    pub(crate) _hold: Option<WgcFrameHold>,
}

pub(crate) struct WgcFrameHold(pub Direct3D11CaptureFrame);

impl Drop for WgcFrameHold {
    fn drop(&mut self) {
        // Returning the buffer to the pool promptly matters: the pool only
        // has 2 buffers.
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
}

/// Open the capture source for `method`, falling back from WGC to DXGI
/// duplication in `Auto` mode.
pub fn open(method: CaptureMethod, monitor: &Monitor, d3d: &D3D) -> Result<Box<dyn FrameSource>> {
    match method {
        CaptureMethod::Wgc => Ok(Box::new(wgc::WgcSource::new(monitor, d3d)?)),
        CaptureMethod::DxgiDuplication => {
            Ok(Box::new(dxgi_dup::DuplicationSource::new(monitor, d3d)?))
        }
        CaptureMethod::Auto => {
            let wgc_err = if wgc::is_supported() {
                match wgc::WgcSource::new(monitor, d3d) {
                    Ok(s) => return Ok(Box::new(s)),
                    Err(e) => e,
                }
            } else {
                anyhow::anyhow!("GraphicsCaptureSession::IsSupported() returned false")
            };
            tracing::warn!(error = %format!("{wgc_err:#}"), "Windows.Graphics.Capture unavailable; falling back to DXGI Desktop Duplication");
            match dxgi_dup::DuplicationSource::new(monitor, d3d) {
                Ok(s) => Ok(Box::new(s)),
                Err(dup_err) => bail!(
                    "no capture method works for monitor {}: WGC: {wgc_err:#}; DXGI duplication: {dup_err:#}",
                    monitor.info.device_name
                ),
            }
        }
    }
}
