//! D3D11 device creation and monitor/adapter enumeration via DXGI.

use crate::config::MonitorSelector;
use crate::winerr::{wide_to_string, HrExt};
use anyhow::{bail, Context, Result};
use serde::Serialize;
use windows::core::Interface;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL, D3D_FEATURE_LEVEL_10_0, D3D_FEATURE_LEVEL_10_1,
    D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D10::ID3D10Multithread;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11VideoDevice,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_FLAG, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
    D3D11_SDK_VERSION,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput, DXGI_ADAPTER_FLAG_SOFTWARE,
};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, HMONITOR, MONITORINFO};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::MONITORINFOF_PRIMARY;

#[derive(Debug, Clone, Serialize)]
pub struct AdapterInfo {
    pub index: u32,
    pub name: String,
    pub vendor_id: u32,
    pub device_id: u32,
    pub dedicated_video_memory_mb: u64,
    /// Adapter LUID as `high:low` hex, matches MF/WGC diagnostics.
    pub luid: String,
    pub software: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct MonitorInfo {
    /// Index used by `MonitorSelector::Index`.
    pub index: usize,
    /// GDI device name, e.g. `\\.\DISPLAY1`.
    pub device_name: String,
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
    pub dpi: Option<u32>,
    /// DXGI_MODE_ROTATION value (1 = identity).
    pub rotation: i32,
    pub adapter_index: u32,
    pub adapter_name: String,
}

/// A monitor plus the DXGI objects needed to capture it.
pub struct Monitor {
    pub info: MonitorInfo,
    pub hmonitor: HMONITOR,
    pub adapter: IDXGIAdapter1,
    pub output: IDXGIOutput,
    pub adapter_info: AdapterInfo,
}

fn adapter_info(index: u32, a: &IDXGIAdapter1) -> Result<AdapterInfo> {
    // SAFETY: plain COM call on a valid adapter.
    let d =
        unsafe { a.GetDesc1() }.with_ctx(|| format!("IDXGIAdapter1::GetDesc1(adapter {index})"))?;
    Ok(AdapterInfo {
        index,
        name: wide_to_string(&d.Description),
        vendor_id: d.VendorId,
        device_id: d.DeviceId,
        dedicated_video_memory_mb: d.DedicatedVideoMemory as u64 / (1024 * 1024),
        luid: format!(
            "{:08x}:{:08x}",
            d.AdapterLuid.HighPart as u32, d.AdapterLuid.LowPart
        ),
        software: d.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0,
    })
}

fn factory() -> Result<IDXGIFactory1> {
    // SAFETY: no preconditions.
    unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }.ctx("CreateDXGIFactory1")
}

/// All DXGI adapters, in enumeration order.
pub fn adapters() -> Result<Vec<(AdapterInfo, IDXGIAdapter1)>> {
    let f = factory()?;
    let mut out = Vec::new();
    for i in 0.. {
        // SAFETY: EnumAdapters1 returns DXGI_ERROR_NOT_FOUND past the end.
        let Ok(a) = (unsafe { f.EnumAdapters1(i) }) else {
            break;
        };
        out.push((adapter_info(i, &a)?, a));
    }
    Ok(out)
}

/// All monitors attached to the desktop, in the order adapters and their
/// outputs enumerate. This order defines `MonitorSelector::Index`.
pub fn monitors() -> Result<Vec<Monitor>> {
    let mut out: Vec<Monitor> = Vec::new();
    for (ainfo, adapter) in adapters()? {
        for o in 0.. {
            // SAFETY: EnumOutputs returns DXGI_ERROR_NOT_FOUND past the end.
            let Ok(output) = (unsafe { adapter.EnumOutputs(o) }) else {
                break;
            };
            // SAFETY: plain COM call on a valid output.
            let d = unsafe { output.GetDesc() }.with_ctx(|| {
                format!("IDXGIOutput::GetDesc(adapter {}, output {o})", ainfo.index)
            })?;
            if !d.AttachedToDesktop.as_bool() {
                continue;
            }
            if out.iter().any(|m| m.hmonitor == d.Monitor) {
                continue;
            }
            let mut mi = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            // SAFETY: mi is a properly sized MONITORINFO.
            let primary = unsafe { GetMonitorInfoW(d.Monitor, &mut mi) }.as_bool()
                && mi.dwFlags & MONITORINFOF_PRIMARY != 0;
            let (mut dx, mut dy) = (0u32, 0u32);
            // SAFETY: valid HMONITOR and out pointers.
            let dpi = unsafe { GetDpiForMonitor(d.Monitor, MDT_EFFECTIVE_DPI, &mut dx, &mut dy) }
                .ok()
                .map(|_| dx);
            let r = d.DesktopCoordinates;
            out.push(Monitor {
                info: MonitorInfo {
                    index: out.len(),
                    device_name: wide_to_string(&d.DeviceName),
                    left: r.left,
                    top: r.top,
                    width: (r.right - r.left).max(0) as u32,
                    height: (r.bottom - r.top).max(0) as u32,
                    primary,
                    dpi,
                    rotation: d.Rotation.0,
                    adapter_index: ainfo.index,
                    adapter_name: ainfo.name.clone(),
                },
                hmonitor: d.Monitor,
                adapter: adapter.clone(),
                output,
                adapter_info: ainfo.clone(),
            });
        }
    }
    Ok(out)
}

pub fn select_monitor(sel: MonitorSelector) -> Result<Monitor> {
    let all = monitors()?;
    if all.is_empty() {
        bail!(
            "no monitor is attached to the desktop (DXGI enumerated no outputs with \
             AttachedToDesktop); is this a non-interactive session?"
        );
    }
    let n = all.len();
    let m = match sel {
        MonitorSelector::Primary => {
            let i = all.iter().position(|m| m.info.primary).unwrap_or(0);
            all.into_iter().nth(i)
        }
        MonitorSelector::Index(i) => all.into_iter().nth(i),
    };
    m.with_context(|| format!("monitor {sel:?} does not exist ({n} monitors attached)"))
}

/// The D3D11 device every stage shares.
#[derive(Clone)]
pub struct D3D {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    pub video: Option<ID3D11VideoDevice>,
    pub adapter: AdapterInfo,
}

pub fn create_device(adapter: &IDXGIAdapter1, info: &AdapterInfo) -> Result<D3D> {
    let levels = [
        D3D_FEATURE_LEVEL_11_1,
        D3D_FEATURE_LEVEL_11_0,
        D3D_FEATURE_LEVEL_10_1,
        D3D_FEATURE_LEVEL_10_0,
    ];
    let try_create = |flags: D3D11_CREATE_DEVICE_FLAG| -> Result<(ID3D11Device, ID3D11DeviceContext, D3D_FEATURE_LEVEL)> {
        let mut device = None;
        let mut context = None;
        let mut level = D3D_FEATURE_LEVEL::default();
        // SAFETY: out pointers are valid; driver type must be UNKNOWN when an
        // explicit adapter is passed.
        unsafe {
            D3D11CreateDevice(
                adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                flags,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                Some(&mut level),
                Some(&mut context),
            )
        }
        .with_ctx(|| {
            format!(
                "D3D11CreateDevice(adapter {:?}, flags {:#x}, feature levels 11_1..10_0)",
                info.name, flags.0
            )
        })?;
        Ok((
            device.context("D3D11CreateDevice returned no device")?,
            context.context("D3D11CreateDevice returned no context")?,
            level,
        ))
    };
    let (device, context, level) =
        match try_create(D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT) {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!(error = %e, "retrying D3D11CreateDevice without VIDEO_SUPPORT");
                try_create(D3D11_CREATE_DEVICE_BGRA_SUPPORT)?
            }
        };
    // Media Foundation and WGC call into the immediate context from their own
    // threads; without this the context is not safe to share.
    let mt: ID3D10Multithread = device
        .cast()
        .ctx("ID3D11Device::QueryInterface(ID3D10Multithread)")?;
    // SAFETY: plain COM call.
    unsafe {
        let _ = mt.SetMultithreadProtected(true);
    }
    let video = device.cast::<ID3D11VideoDevice>().ok();
    tracing::info!(
        adapter = %info.name,
        vendor = format_args!("{:#06x}", info.vendor_id),
        luid = %info.luid,
        software = info.software,
        feature_level = format_args!("{:#x}", level.0),
        video_device = video.is_some(),
        "created D3D11 device"
    );
    Ok(D3D {
        device,
        context,
        video,
        adapter: info.clone(),
    })
}
