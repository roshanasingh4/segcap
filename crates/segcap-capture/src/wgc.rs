//! Windows.Graphics.Capture monitor source.
//!
//! The frame pool is free-threaded and polled from the capture thread at
//! every frame slot (`TryGetNextFrame` until empty), so the pacing loop
//! stays in control of timing. The `FrameArrived` handler only counts
//! arrivals; it never touches frames and cannot panic across the FFI
//! boundary. The item's `Closed` event (monitor unplugged) is forwarded as a
//! flag that turns the next `poll` into an error.

use crate::clock::SessionClock;
use crate::d3d::{Monitor, D3D};
use crate::source::{CapturedFrame, FrameSource, WgcFrameHold};
use crate::winerr::HrExt;
use anyhow::{bail, Result};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use windows::core::{IInspectable, Interface, HSTRING};
use windows::Foundation::Metadata::ApiInformation;
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;

const SESSION_TYPE: &str = "Windows.Graphics.Capture.GraphicsCaptureSession";
const POOL_BUFFERS: i32 = 2;

pub fn is_supported() -> bool {
    GraphicsCaptureSession::IsSupported().unwrap_or(false)
}

/// Whether `GraphicsCaptureSession` has the named property on this OS build
/// (IsCursorCaptureEnabled: 2004+, IsBorderRequired: Windows 11 / 20348+).
pub fn has_session_property(name: &str) -> bool {
    ApiInformation::IsPropertyPresent(&HSTRING::from(SESSION_TYPE), &HSTRING::from(name))
        .unwrap_or(false)
}

pub struct WgcSource {
    device: IDirect3DDevice,
    _item: GraphicsCaptureItem,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    pool_size: SizeInt32,
    arrived: Arc<AtomicU64>,
    arrived_seen: u64,
    closed: Arc<AtomicBool>,
    frame_token: i64,
    closed_token: i64,
}

impl WgcSource {
    pub fn new(monitor: &Monitor, d3d: &D3D) -> Result<Self> {
        if !is_supported() {
            bail!("GraphicsCaptureSession::IsSupported() returned false (Windows 10 1903+ with a desktop session required)");
        }
        let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
            .ctx("RoGetActivationFactory(GraphicsCaptureItem, IGraphicsCaptureItemInterop)")?;
        // SAFETY: valid HMONITOR obtained from DXGI enumeration.
        let item: GraphicsCaptureItem = unsafe { interop.CreateForMonitor(monitor.hmonitor) }
            .with_ctx(|| {
                format!(
                    "IGraphicsCaptureItemInterop::CreateForMonitor({})",
                    monitor.info.device_name
                )
            })?;
        let size = item.Size().ctx("GraphicsCaptureItem::Size")?;
        let dxgi: IDXGIDevice = d3d
            .device
            .cast()
            .ctx("ID3D11Device::QueryInterface(IDXGIDevice)")?;
        // SAFETY: valid DXGI device.
        let device: IDirect3DDevice = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi) }
            .ctx("CreateDirect3D11DeviceFromDXGIDevice")?
            .cast()
            .ctx("IInspectable::QueryInterface(IDirect3DDevice)")?;
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            POOL_BUFFERS,
            size,
        )
        .with_ctx(|| {
            format!(
                "Direct3D11CaptureFramePool::CreateFreeThreaded(B8G8R8A8UIntNormalized, {POOL_BUFFERS} buffers, {}x{})",
                size.Width, size.Height
            )
        })?;

        let arrived = Arc::new(AtomicU64::new(0));
        let a = arrived.clone();
        let frame_token = pool
            .FrameArrived(
                &TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(move |_, _| {
                    a.fetch_add(1, Ordering::Relaxed);
                    Ok(())
                }),
            )
            .ctx("Direct3D11CaptureFramePool::FrameArrived(add)")?;
        let closed = Arc::new(AtomicBool::new(false));
        let c = closed.clone();
        let closed_token = item
            .Closed(
                &TypedEventHandler::<GraphicsCaptureItem, IInspectable>::new(move |_, _| {
                    c.store(true, Ordering::Release);
                    Ok(())
                }),
            )
            .ctx("GraphicsCaptureItem::Closed(add)")?;

        let session = pool
            .CreateCaptureSession(&item)
            .ctx("Direct3D11CaptureFramePool::CreateCaptureSession")?;
        if has_session_property("IsCursorCaptureEnabled") {
            if let Err(e) = session.SetIsCursorCaptureEnabled(true) {
                tracing::warn!(error = %e, "GraphicsCaptureSession::SetIsCursorCaptureEnabled(true) failed");
            }
        }
        // The yellow border is a privacy indicator; turning it off may require
        // the graphicsCaptureWithoutBorder capability on some builds and then
        // fails with E_ACCESSDENIED. Keep going either way.
        if has_session_property("IsBorderRequired") {
            if let Err(e) = session.SetIsBorderRequired(false) {
                tracing::info!(error = %e, "GraphicsCaptureSession::SetIsBorderRequired(false) not permitted; border stays visible");
            }
        }
        session
            .StartCapture()
            .ctx("GraphicsCaptureSession::StartCapture")?;
        tracing::info!(
            capture_method = "wgc",
            monitor = %monitor.info.device_name,
            width = size.Width,
            height = size.Height,
            cursor = has_session_property("IsCursorCaptureEnabled"),
            "Windows.Graphics.Capture session started"
        );
        Ok(Self {
            device,
            _item: item,
            pool,
            session,
            pool_size: size,
            arrived,
            arrived_seen: 0,
            closed,
            frame_token,
            closed_token,
        })
    }

    fn texture_of(frame: &Direct3D11CaptureFrame) -> Result<ID3D11Texture2D> {
        let surface = frame.Surface().ctx("Direct3D11CaptureFrame::Surface")?;
        let access: IDirect3DDxgiInterfaceAccess = surface
            .cast()
            .ctx("IDirect3DSurface::QueryInterface(IDirect3DDxgiInterfaceAccess)")?;
        // SAFETY: plain COM call; the surface is a D3D11 texture.
        unsafe { access.GetInterface::<ID3D11Texture2D>() }
            .ctx("IDirect3DDxgiInterfaceAccess::GetInterface(ID3D11Texture2D)")
    }
}

impl FrameSource for WgcSource {
    fn name(&self) -> &'static str {
        "wgc"
    }

    fn poll(&mut self, clock: &SessionClock) -> Result<(Option<CapturedFrame>, u32)> {
        if self.closed.load(Ordering::Acquire) {
            bail!("the captured monitor went away (GraphicsCaptureItem::Closed fired)");
        }
        let mut latest: Option<Direct3D11CaptureFrame> = None;
        let mut count = 0u32;
        // TryGetNextFrame yields null (an Err in windows-rs) when empty.
        while let Ok(f) = self.pool.TryGetNextFrame() {
            count += 1;
            if let Some(old) = latest.replace(f) {
                let _ = old.Close();
            }
        }
        // FrameArrived can count frames that were superseded before we
        // drained the pool; take the larger of the two for drop stats.
        let total = self.arrived.load(Ordering::Relaxed);
        let arrived = (total - self.arrived_seen).min(u32::MAX as u64) as u32;
        self.arrived_seen = total;
        let Some(frame) = latest else {
            return Ok((None, 0));
        };
        let count = count.max(arrived);
        let content = frame
            .ContentSize()
            .ctx("Direct3D11CaptureFrame::ContentSize")?;
        if content.Width != self.pool_size.Width || content.Height != self.pool_size.Height {
            tracing::info!(
                from = format_args!("{}x{}", self.pool_size.Width, self.pool_size.Height),
                to = format_args!("{}x{}", content.Width, content.Height),
                "capture content size changed; recreating frame pool (encoder size unchanged, frames are scaled)"
            );
            self.pool
                .Recreate(
                    &self.device,
                    DirectXPixelFormat::B8G8R8A8UIntNormalized,
                    POOL_BUFFERS,
                    content,
                )
                .with_ctx(|| {
                    format!(
                        "Direct3D11CaptureFramePool::Recreate({}x{})",
                        content.Width, content.Height
                    )
                })?;
            self.pool_size = content;
        }
        let texture = Self::texture_of(&frame)?;
        let t = frame
            .SystemRelativeTime()
            .ctx("Direct3D11CaptureFrame::SystemRelativeTime")?;
        // The texture can be smaller than ContentSize right after a resize
        // (it still has the old pool size); clamp to the texture.
        let mut desc = Default::default();
        // SAFETY: valid texture and out pointer.
        unsafe { texture.GetDesc(&mut desc) };
        Ok((
            Some(CapturedFrame {
                texture,
                timestamp: clock.qpc_hns_to_session(t.Duration),
                content_width: (content.Width.max(1) as u32).min(desc.Width),
                content_height: (content.Height.max(1) as u32).min(desc.Height),
                _hold: Some(WgcFrameHold(frame)),
            }),
            count,
        ))
    }
}

impl Drop for WgcSource {
    fn drop(&mut self) {
        let _ = self.pool.RemoveFrameArrived(self.frame_token);
        let _ = self._item.RemoveClosed(self.closed_token);
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}
