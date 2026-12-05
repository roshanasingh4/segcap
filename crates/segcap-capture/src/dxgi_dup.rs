//! DXGI Desktop Duplication fallback source.
//!
//! Used when WGC is unavailable (older Windows, some remote/virtual
//! sessions) or when forced by config. Limitations, by design of the API and
//! kept deliberately simple here:
//! - the mouse cursor is not composited into the image (duplication reports
//!   it separately; WGC draws it for us);
//! - rotated monitors are delivered unrotated;
//! - access is lost on desktop switches (UAC secure desktop, lock screen,
//!   mode changes). We re-create the duplication and keep repeating the last
//!   frame meanwhile.
//!
//! The acquired desktop image is copied into a texture we own and released
//! at once, so the OS can keep composing.

use crate::clock::SessionClock;
use crate::d3d::{Monitor, D3D};
use crate::source::{CapturedFrame, FrameSource};
use crate::winerr::HrExt;
use anyhow::{Context, Result};
use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_BIND_RENDER_TARGET,
    D3D11_BIND_SHADER_RESOURCE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
};
use windows::Win32::Graphics::Dxgi::{
    IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource, DXGI_ERROR_ACCESS_LOST,
    DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
};

pub struct DuplicationSource {
    output: IDXGIOutput1,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    dup: Option<IDXGIOutputDuplication>,
    copy: Option<(ID3D11Texture2D, D3D11_TEXTURE2D_DESC)>,
    device_name: String,
    lost_logged: bool,
    /// The first frame after (re)creating the duplication always carries
    /// the full desktop image, even when `LastPresentTime` is 0 (static
    /// desktop); without this a static screen would never yield a frame.
    need_first: bool,
}

fn duplicate(
    output: &IDXGIOutput1,
    device: &ID3D11Device,
    name: &str,
) -> Result<IDXGIOutputDuplication> {
    // SAFETY: valid output and device on the same adapter.
    unsafe { output.DuplicateOutput(device) }.with_ctx(|| {
        format!(
            "IDXGIOutput1::DuplicateOutput({name}) (E_ACCESSDENIED: secure desktop or session 0; \
             DXGI_ERROR_UNSUPPORTED: hybrid GPU adapter mismatch or old driver; \
             DXGI_ERROR_NOT_CURRENTLY_AVAILABLE: too many duplication clients)"
        )
    })
}

impl DuplicationSource {
    pub fn new(monitor: &Monitor, d3d: &D3D) -> Result<Self> {
        let output: IDXGIOutput1 = monitor
            .output
            .cast()
            .ctx("IDXGIOutput::QueryInterface(IDXGIOutput1)")?;
        let dup = duplicate(&output, &d3d.device, &monitor.info.device_name)?;
        // SAFETY: valid duplication object.
        let desc = unsafe { dup.GetDesc() };
        tracing::info!(
            capture_method = "dxgi_duplication",
            monitor = %monitor.info.device_name,
            width = desc.ModeDesc.Width,
            height = desc.ModeDesc.Height,
            system_memory = desc.DesktopImageInSystemMemory.as_bool(),
            "DXGI Desktop Duplication started (cursor is not composited in this mode)"
        );
        Ok(Self {
            output,
            device: d3d.device.clone(),
            context: d3d.context.clone(),
            dup: Some(dup),
            copy: None,
            device_name: monitor.info.device_name.clone(),
            lost_logged: false,
            need_first: true,
        })
    }

    fn ensure_copy(&mut self, src: &D3D11_TEXTURE2D_DESC) -> Result<ID3D11Texture2D> {
        if let Some((t, d)) = &self.copy {
            if d.Width == src.Width && d.Height == src.Height && d.Format == src.Format {
                return Ok(t.clone());
            }
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: src.Width,
            Height: src.Height,
            MipLevels: 1,
            ArraySize: 1,
            Format: src.Format,
            SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            // The video processor input view requires a render-target (or
            // decoder) bindable texture; shader resource alone is rejected.
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut tex = None;
        // SAFETY: valid descriptor and out pointer.
        unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut tex)) }.with_ctx(|| {
            format!(
                "ID3D11Device::CreateTexture2D(duplication copy {}x{} format {})",
                desc.Width, desc.Height, desc.Format.0
            )
        })?;
        let tex = tex.context("CreateTexture2D returned no texture")?;
        self.copy = Some((tex.clone(), desc));
        Ok(tex)
    }
}

impl FrameSource for DuplicationSource {
    fn name(&self) -> &'static str {
        "dxgi_duplication"
    }

    fn poll(&mut self, clock: &SessionClock) -> Result<(Option<CapturedFrame>, u32)> {
        let dup = match &self.dup {
            Some(d) => d.clone(),
            None => match duplicate(&self.output, &self.device, &self.device_name) {
                Ok(d) => {
                    tracing::info!("DXGI duplication re-established");
                    self.lost_logged = false;
                    self.need_first = true;
                    self.dup = Some(d.clone());
                    d
                }
                // Typically E_ACCESSDENIED while the secure desktop is up.
                Err(e) => {
                    if !self.lost_logged {
                        tracing::warn!(error = %format!("{e:#}"), "DXGI duplication unavailable; repeating last frame until it returns");
                        self.lost_logged = true;
                    }
                    return Ok((None, 0));
                }
            },
        };
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;
        // SAFETY: out pointers are valid; timeout 0 makes this non-blocking.
        match unsafe { dup.AcquireNextFrame(0, &mut info, &mut resource) } {
            Ok(()) => {}
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok((None, 0)),
            Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
                tracing::info!(
                    "DXGI duplication access lost (desktop switch or mode change); re-creating"
                );
                self.dup = None;
                return Ok((None, 0));
            }
            Err(e) => return Err(e).ctx("IDXGIOutputDuplication::AcquireNextFrame(timeout 0)"),
        }
        let result = (|| -> Result<Option<CapturedFrame>> {
            // LastPresentTime == 0: only the pointer moved, no new image.
            if info.LastPresentTime == 0 && !self.need_first {
                return Ok(None);
            }
            let res = resource.context("AcquireNextFrame returned no desktop resource")?;
            let src: ID3D11Texture2D = res
                .cast()
                .ctx("IDXGIResource::QueryInterface(ID3D11Texture2D)")?;
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            // SAFETY: valid texture and out pointer.
            unsafe { src.GetDesc(&mut desc) };
            let dst = self.ensure_copy(&desc)?;
            // SAFETY: same size and format, both on this device.
            unsafe { self.context.CopyResource(&dst, &src) };
            Ok(Some(CapturedFrame {
                texture: dst,
                timestamp: if info.LastPresentTime != 0 {
                    clock.ticks_to_session(info.LastPresentTime)
                } else {
                    clock.now()
                },
                content_width: desc.Width,
                content_height: desc.Height,
                _hold: None,
            }))
        })();
        // SAFETY: a frame was acquired above and must be released exactly once.
        let _ = unsafe { dup.ReleaseFrame() };
        let frame = result?;
        if frame.is_some() {
            self.need_first = false;
        }
        let n = if frame.is_some() {
            info.AccumulatedFrames.max(1)
        } else {
            0
        };
        Ok((frame, n))
    }
}
