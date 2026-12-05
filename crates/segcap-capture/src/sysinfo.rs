//! Host facts for `SessionMeta` and process CPU accounting.

use std::time::Instant;
use windows::core::PWSTR;
use windows::Wdk::System::SystemServices::RtlGetVersion;
use windows::Win32::Foundation::FILETIME;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
use windows::Win32::System::SystemInformation::{
    ComputerNamePhysicalDnsHostname, GetComputerNameExW, OSVERSIONINFOW,
};
use windows::Win32::System::Threading::{
    GetActiveProcessorCount, GetCurrentProcess, GetProcessTimes,
};
use windows::Win32::System::Threading::{
    GetCurrentThread, OpenProcess, OpenProcessToken, SetThreadPriority,
    PROCESS_QUERY_LIMITED_INFORMATION, THREAD_PRIORITY,
};
use windows::Win32::System::Time::{GetTimeZoneInformation, TIME_ZONE_INFORMATION};
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Input::KeyboardAndMouse::GetKeyboardLayout;
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};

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

/// Input locale of the thread that owns the foreground window, as eight
/// hex digits (layout handle in the high word, language id in the low
/// word), e.g. `04090409`. The layout is per thread on Windows, so the
/// calling thread's own (a capture thread that never receives input) says
/// nothing about what the user types with. `None` when no window is in the
/// foreground.
pub fn foreground_input_locale() -> Option<String> {
    // SAFETY: plain queries; a null window or thread id yields zero.
    let hkl = unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_invalid() {
            return None;
        }
        let thread = GetWindowThreadProcessId(hwnd, None);
        if thread == 0 {
            return None;
        }
        GetKeyboardLayout(thread)
    };
    let value = hkl.0 as usize as u32;
    (value != 0).then(|| format!("{value:08x}"))
}

/// Local time minus UTC, in minutes, right now.
pub fn utc_offset_minutes() -> Option<i32> {
    let mut tz = TIME_ZONE_INFORMATION::default();
    // SAFETY: valid out pointer.
    let id = unsafe { GetTimeZoneInformation(&mut tz) };
    // TIME_ZONE_ID_INVALID
    if id == u32::MAX {
        return None;
    }
    Some(crate::geometry::utc_offset_minutes(
        tz.Bias,
        tz.StandardBias,
        tz.DaylightBias,
        id,
    ))
}

/// Whether process `pid` runs elevated. Best effort: a process whose token
/// cannot even be opened from this (non-elevated) process is reported as
/// elevated, since that is what denies the access. `None` when the process
/// cannot be opened at all (it exited, or it is a protected system process).
pub fn process_elevated(pid: u32) -> Option<bool> {
    // SAFETY: handles are closed below; out pointers are valid.
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut token = HANDLE::default();
        let opened = OpenProcessToken(process, TOKEN_QUERY, &mut token);
        let _ = CloseHandle(process);
        if opened.is_err() {
            return Some(true);
        }
        let mut elevation = TOKEN_ELEVATION::default();
        let mut len = 0u32;
        let r = GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut elevation as *mut TOKEN_ELEVATION as *mut core::ffi::c_void),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        );
        let _ = CloseHandle(token);
        r.ok()?;
        Some(elevation.TokenIsElevated != 0)
    }
}

/// Set the calling thread's priority; failure is logged and ignored.
pub fn set_current_thread_priority(priority: THREAD_PRIORITY, what: &str) {
    // SAFETY: pseudo handle of the calling thread.
    if let Err(e) = unsafe { SetThreadPriority(GetCurrentThread(), priority) } {
        tracing::debug!(error = %e, thread = what, "SetThreadPriority not applied");
    }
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
