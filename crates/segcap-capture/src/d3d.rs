//! D3D11 device creation and monitor/adapter enumeration via DXGI.

use crate::config::MonitorSelector;
use crate::geometry::{pick_monitor, MonitorPick};
use crate::stop::{stop_err, StopReason};
use crate::winerr::{wide_to_string, HrExt};
use anyhow::{bail, Context, Result};
use segcap_core::model::{MonitorDesc, PixelRect};
use serde::Serialize;
use windows::core::{Interface, BOOL, PCWSTR};
use windows::Win32::Foundation::{HMODULE, LPARAM, RECT};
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
use windows::Win32::Graphics::Dxgi::Common::DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020;
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter1, IDXGIDevice, IDXGIFactory1, IDXGIOutput, IDXGIOutput6,
    DXGI_ADAPTER_FLAG_SOFTWARE,
};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayDevicesW, EnumDisplayMonitors, EnumDisplaySettingsW, GetMonitorInfoW, DEVMODEW,
    DISPLAY_DEVICEW, ENUM_CURRENT_SETTINGS, HDC, HMONITOR, MONITORINFO,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::{
    EDD_GET_DEVICE_INTERFACE_NAME, MONITORINFOF_PRIMARY,
};

/// GPU scheduling priority of the capture device relative to other
/// processes (range -7..=7, 0 is normal). Slightly below normal: when the
/// GPU is saturated the recorder gives way to what the user is doing.
const GPU_THREAD_PRIORITY: i32 = -2;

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
    /// Stable id: the monitor device interface path when the OS reports one
    /// (it survives re-enumeration and reboots), else the GDI device name.
    pub stable_id: String,
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
    pub dpi: Option<u32>,
    /// DXGI_MODE_ROTATION value (1 = identity).
    pub rotation: i32,
    /// Current refresh rate in Hz, when the mode reports one.
    pub refresh_hz: Option<f32>,
    /// True when the output runs in HDR (ST.2084 / BT.2020).
    pub hdr: Option<bool>,
    pub adapter_index: u32,
    pub adapter_name: String,
}

impl MonitorInfo {
    pub fn desc(&self) -> MonitorDesc {
        MonitorDesc {
            id: self.stable_id.clone(),
            name: self.device_name.clone(),
            rect: PixelRect {
                left: self.left,
                top: self.top,
                width: self.width,
                height: self.height,
            },
            primary: self.primary,
        }
    }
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

/// Device interface path of the monitor attached to GDI display `name`
/// (`\\?\DISPLAY#...#{guid}`), if the OS has one.
fn monitor_device_path(name: &[u16; 32]) -> Option<String> {
    let mut dd = DISPLAY_DEVICEW {
        cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32,
        ..Default::default()
    };
    // SAFETY: `name` is a NUL-terminated buffer from DXGI; `dd` is a
    // properly sized out structure.
    let ok = unsafe {
        EnumDisplayDevicesW(
            PCWSTR(name.as_ptr()),
            0,
            &mut dd,
            EDD_GET_DEVICE_INTERFACE_NAME,
        )
    }
    .as_bool();
    let id = wide_to_string(&dd.DeviceID);
    (ok && !id.is_empty()).then_some(id)
}

fn refresh_rate(name: &[u16; 32]) -> Option<f32> {
    let mut dm = DEVMODEW {
        dmSize: std::mem::size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    // SAFETY: NUL-terminated device name and a properly sized DEVMODEW.
    let ok = unsafe { EnumDisplaySettingsW(PCWSTR(name.as_ptr()), ENUM_CURRENT_SETTINGS, &mut dm) }
        .as_bool();
    // 0 and 1 mean "hardware default".
    (ok && dm.dmDisplayFrequency > 1).then_some(dm.dmDisplayFrequency as f32)
}

fn hdr_active(output: &IDXGIOutput) -> Option<bool> {
    let o6 = output.cast::<IDXGIOutput6>().ok()?;
    // SAFETY: plain COM call on a valid output.
    let d = unsafe { o6.GetDesc1() }.ok()?;
    Some(d.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020)
}

/// Cheap snapshot of the desktop layout (monitor handles and rectangles)
/// from GDI. Used to notice a topology change without re-enumerating DXGI
/// every time.
pub fn display_fingerprint() -> Vec<(isize, [i32; 4])> {
    unsafe extern "system" fn each(h: HMONITOR, _dc: HDC, rc: *mut RECT, data: LPARAM) -> BOOL {
        // SAFETY: `data` is the Vec passed to EnumDisplayMonitors below,
        // alive for the whole (synchronous) enumeration; `rc` is valid or null.
        unsafe {
            let v = &mut *(data.0 as *mut Vec<(isize, [i32; 4])>);
            let r = if rc.is_null() { RECT::default() } else { *rc };
            v.push((h.0 as isize, [r.left, r.top, r.right, r.bottom]));
        }
        true.into()
    }
    let mut v: Vec<(isize, [i32; 4])> = Vec::new();
    // SAFETY: the callback only touches `v`, which outlives the call.
    let _ = unsafe {
        EnumDisplayMonitors(
            None,
            None,
            Some(each),
            LPARAM(&mut v as *mut Vec<(isize, [i32; 4])> as isize),
        )
    };
    v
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
            let device_name = wide_to_string(&d.DeviceName);
            out.push(Monitor {
                info: MonitorInfo {
                    index: out.len(),
                    stable_id: monitor_device_path(&d.DeviceName)
                        .unwrap_or_else(|| device_name.clone()),
                    device_name,
                    left: r.left,
                    top: r.top,
                    width: (r.right - r.left).max(0) as u32,
                    height: (r.bottom - r.top).max(0) as u32,
                    primary,
                    dpi,
                    rotation: d.Rotation.0,
                    refresh_hz: refresh_rate(&d.DeviceName),
                    hdr: hdr_active(&output),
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

/// The desktop topology as stable ids and rectangles.
pub fn topology(all: &[Monitor]) -> Vec<MonitorDesc> {
    all.iter().map(|m| m.info.desc()).collect()
}

/// The monitor to record at session start, plus the whole topology.
/// `monitor_id` (a stable id or a GDI device name) wins over `sel`.
pub fn select_monitor(
    sel: MonitorSelector,
    monitor_id: Option<&str>,
) -> Result<(Monitor, Vec<MonitorDesc>)> {
    let all = monitors()?;
    if all.is_empty() {
        bail!(
            "no monitor is attached to the desktop (DXGI enumerated no outputs with \
             AttachedToDesktop); is this a non-interactive session?"
        );
    }
    let descs = topology(&all);
    let pick = match (monitor_id, sel) {
        (Some(id), _) => MonitorPick::Id(id),
        (None, MonitorSelector::Primary) => MonitorPick::Primary,
        (None, MonitorSelector::Index(i)) => MonitorPick::Index(i),
    };
    let i = pick_monitor(&descs, pick).map_err(anyhow::Error::msg)?;
    let m = all.into_iter().nth(i).context("monitor index in range")?;
    Ok((m, descs))
}

/// Find the monitor a running session records again, by stable id only.
/// When it is no longer attached the session ends with
/// [`StopReason::DisplayLost`]; it never moves to another screen.
pub fn reselect_monitor(stable_id: &str) -> Result<(Monitor, Vec<MonitorDesc>)> {
    let all = monitors()?;
    let descs = topology(&all);
    let Some(i) = crate::geometry::reselect_monitor(&descs, stable_id) else {
        return Err(stop_err(
            StopReason::DisplayLost,
            format!(
                "the recorded monitor {stable_id} is no longer attached ({} monitors attached)",
                descs.len()
            ),
        ));
    };
    let m = all.into_iter().nth(i).context("monitor index in range")?;
    Ok((m, descs))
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
    // Give way to interactive GPU work. Not every adapter supports it
    // (software rasterizers may refuse); nothing depends on it.
    match device.cast::<IDXGIDevice>() {
        // SAFETY: plain COM call on a valid device.
        Ok(dxgi) => match unsafe { dxgi.SetGPUThreadPriority(GPU_THREAD_PRIORITY) } {
            Ok(()) => tracing::debug!(priority = GPU_THREAD_PRIORITY, "GPU thread priority set"),
            Err(e) => {
                tracing::debug!(error = %e, "IDXGIDevice::SetGPUThreadPriority not applied")
            }
        },
        Err(e) => tracing::debug!(error = %e, "ID3D11Device has no IDXGIDevice"),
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
