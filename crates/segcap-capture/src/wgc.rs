//! Windows.Graphics.Capture monitor source.
//!
//! The frame pool is free-threaded. Its `FrameArrived` handler (on a WGC
//! worker thread) takes every new frame with `TryGetNextFrame` and keeps
//! only the newest in a shared slot, closing the one it replaces, so the
//! pool never runs dry while the capture thread is busy encoding. The
//! capture thread takes the slot at each frame slot, so the pacing loop
//! stays in control of timing. The handler body runs under `catch_unwind`
//! and always returns `Ok`, so nothing unwinds across the FFI boundary.
//! The item's `Closed` event (monitor unplugged) is forwarded as a flag that
//! turns the next `poll` into an error.
//!
//! Buffers: one frame can sit in the slot, one is held by the capture loop
//! until its conversion has executed on the GPU (see `video.rs`), one more
//! is kept by it while the video is black or held for a redaction (the
//! newest frame, to be shown when the redaction ends), and WGC needs one
//! to render into, hence a pool of four.

use crate::clock::SessionClock;
use crate::d3d::{Monitor, D3D};
use crate::geometry::Rotation;
use crate::source::{CapturedFrame, FrameSource, WgcFrameHold};
use crate::stop::{stop_err, StopReason};
use crate::winerr::HrExt;
use anyhow::{bail, Result};
use segcap_core::model::HNS_PER_MS;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use windows::core::{IInspectable, Interface, HSTRING};
use windows::Foundation::Metadata::ApiInformation;
use windows::Foundation::{TimeSpan, TypedEventHandler};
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
const POOL_BUFFERS: i32 = 4;

/// Newest frame delivered by the `FrameArrived` handler, not yet taken.
type FrameSlot = Arc<Mutex<Option<Direct3D11CaptureFrame>>>;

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
    slot: FrameSlot,
    arrived: Arc<AtomicU64>,
    arrived_seen: u64,
    closed: Arc<AtomicBool>,
    frame_token: i64,
    closed_token: i64,
}

impl WgcSource {
    pub fn new(monitor: &Monitor, d3d: &D3D, fps: u32) -> Result<Self> {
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
        let slot: FrameSlot = Arc::default();
        let (a, sl) = (arrived.clone(), slot.clone());
        let frame_token = pool
            .FrameArrived(
                &TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(
                    move |sender, _| {
                        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            let Some(pool) = sender.as_ref() else { return };
                            // TryGetNextFrame yields null (an Err in windows-rs)
                            // once the pool is empty.
                            while let Ok(f) = pool.TryGetNextFrame() {
                                a.fetch_add(1, Ordering::Relaxed);
                                let old = sl.lock().unwrap_or_else(|p| p.into_inner()).replace(f);
                                if let Some(old) = old {
                                    let _ = old.Close();
                                }
                            }
                        }));
                        if r.is_err() {
                            tracing::error!(
                                "panic in the WGC FrameArrived handler (frame skipped)"
                            );
                        }
                        Ok(())
                    },
                ),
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
        // Windows 11 24H2 (build 26100) and later: let the compositor skip
        // updates the session cannot use. Half a frame period, kept at 1 ms
        // or more: with a full period the compositor's interval and the
        // pacer's slots are two clocks of the same rate with an arbitrary
        // phase between them, and whenever a delivery lands just after a
        // slot that slot repeats the old frame and the new one waits a
        // whole period (a beat that shows as judder). At half a period a
        // fresh frame is always at most half a slot old. Older systems
        // deliver every composed frame and the capture loop drops the
        // surplus.
        //
        // Dirty regions (`DirtyRegionMode`, `Direct3D11CaptureFrame::
        // DirtyRegions`, same builds) are deliberately not used to skip
        // conversion work: it is not established that a cursor-only update
        // reports a non-empty region, and a wrong "nothing changed" would
        // freeze the cursor in the video. WGC already delivers no frame at
        // all while the desktop is idle, which is the case that matters.
        let mut min_interval_ms = None;
        if has_session_property("MinUpdateInterval") {
            let interval = crate::pacing::min_update_interval(fps);
            match session.SetMinUpdateInterval(TimeSpan { Duration: interval }) {
                Ok(()) => min_interval_ms = Some(interval as f64 / HNS_PER_MS as f64),
                Err(e) => {
                    tracing::debug!(error = %e, "GraphicsCaptureSession::SetMinUpdateInterval not applied")
                }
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
            min_update_interval_ms = ?min_interval_ms,
            "Windows.Graphics.Capture session started"
        );
        Ok(Self {
            device,
            _item: item,
            pool,
            session,
            pool_size: size,
            slot,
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

    fn cursor_in_video(&self) -> bool {
        // WGC draws the cursor unless it is switched off, which this
        // recorder never does (the switch only exists from Windows 10 2004).
        true
    }

    fn poll(&mut self, clock: &SessionClock) -> Result<(Option<CapturedFrame>, u32)> {
        if self.closed.load(Ordering::Acquire) {
            return Err(stop_err(
                StopReason::DisplayLost,
                "the captured monitor went away (GraphicsCaptureItem::Closed fired)",
            ));
        }
        let latest = self.slot.lock().unwrap_or_else(|p| p.into_inner()).take();
        // Frames the handler took since the last poll; all but the newest
        // were superseded in the slot and count as dropped.
        let total = self.arrived.load(Ordering::Relaxed);
        let arrived = (total - self.arrived_seen).min(u32::MAX as u64) as u32;
        self.arrived_seen = total;
        let Some(frame) = latest else {
            return Ok((None, 0));
        };
        let count = arrived.max(1);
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
                rotation: Rotation::None,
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
        if let Some(f) = self.slot.lock().unwrap_or_else(|p| p.into_inner()).take() {
            let _ = f.Close();
        }
        let _ = self.pool.Close();
    }
}
