//! Host facts for `SessionMeta` and process CPU accounting.

use std::time::Instant;
use windows::core::PWSTR;
use windows::Wdk::System::SystemServices::RtlGetVersion;
use windows::Win32::Foundation::FILETIME;
use windows::Win32::System::SystemInformation::{
    ComputerNamePhysicalDnsHostname, GetComputerNameExW, OSVERSIONINFOW,
};
use windows::Win32::System::Threading::{
    GetActiveProcessorCount, GetCurrentProcess, GetProcessTimes,
};
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};

/// Physical (not scaled) pixel coordinates everywhere: monitor sizes, hook
/// mouse positions. Best effort; fails harmlessly if already set (for
/// example by an application manifest).
pub fn set_dpi_awareness() {
    // SAFETY: no preconditions.
    if let Err(e) =
        unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) }
    {
        tracing::debug!(error = %e, "SetProcessDpiAwarenessContext(PER_MONITOR_AWARE_V2) not applied (already set?)");
    }
}

pub fn computer_name() -> String {
    let mut buf = [0u16; 256];
    let mut len = buf.len() as u32;
    // SAFETY: buffer and length describe the same allocation.
    match unsafe {
        GetComputerNameExW(
            ComputerNamePhysicalDnsHostname,
            Some(PWSTR(buf.as_mut_ptr())),
            &mut len,
        )
    } {
        Ok(()) => String::from_utf16_lossy(&buf[..len as usize]),
        Err(e) => {
            tracing::warn!(error = %e, "GetComputerNameExW failed");
            "unknown".into()
        }
    }
}

/// "Windows 10.0.22631" (RtlGetVersion is not subject to the manifest-based
/// version lie of GetVersionEx).
pub fn os_version() -> String {
    let mut v = OSVERSIONINFOW {
        dwOSVersionInfoSize: std::mem::size_of::<OSVERSIONINFOW>() as u32,
        ..Default::default()
    };
    // SAFETY: properly sized struct.
    let status = unsafe { RtlGetVersion(&mut v) };
    if status.is_err() {
        return "Windows (unknown version)".into();
    }
    format!(
        "Windows {}.{}.{}",
        v.dwMajorVersion, v.dwMinorVersion, v.dwBuildNumber
    )
}

fn ft(f: FILETIME) -> u64 {
    ((f.dwHighDateTime as u64) << 32) | f.dwLowDateTime as u64
}

/// Tracks process CPU time between calls.
pub struct CpuMeter {
    last: Option<(Instant, u64)>,
    cpus: u32,
}

impl CpuMeter {
    pub fn new() -> Self {
        // SAFETY: no preconditions. 0xFFFF = ALL_PROCESSOR_GROUPS.
        let cpus = unsafe { GetActiveProcessorCount(0xFFFF) }.max(1);
        let mut m = Self { last: None, cpus };
        m.last = Self::process_time().map(|t| (Instant::now(), t));
        m
    }

    fn process_time() -> Option<u64> {
        let (mut c, mut e, mut k, mut u) = Default::default();
        // SAFETY: pseudo handle and valid out pointers.
        unsafe { GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u) }.ok()?;
        Some(ft(k) + ft(u))
    }

    /// CPU percent of all logical processors since the previous call.
    pub fn sample(&mut self) -> Option<f64> {
        let now = Instant::now();
        let t = Self::process_time()?;
        let prev = self.last.replace((now, t));
        let (then, t0) = prev?;
        let wall = now.duration_since(then).as_nanos() as u64 / 100;
        crate::stats::cpu_percent(t.saturating_sub(t0), wall, self.cpus)
    }
}

impl Default for CpuMeter {
    fn default() -> Self {
        Self::new()
    }
}
