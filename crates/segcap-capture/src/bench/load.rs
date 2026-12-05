//! The synthetic workload for `--load ui` and `--load cpu`.
//!
//! It runs in a child process (`segcap-bench --load-child <kind>`), for two
//! reasons: its CPU time must not be charged to the process whose CPU the
//! benchmark attributes to the recorder, and it must be identical in the
//! baseline and the recording phase.
//!
//! Protocol, child to parent, one line each on stdout:
//! `ready`, then every [`REPORT_INTERVAL`] `stat <elapsed_micros>
//! <ui_frames> <cpu_iterations>` with cumulative counters. The child exits
//! when its stdin reaches end of file (the parent closed it or died) or
//! after its `--load-child-max-secs` lifetime.
//!
//! Forced exit: the window loop paces itself on the compositor and can
//! block there for good (a locked or disconnected session). A watchdog
//! thread therefore ends the process if the loop has not returned
//! [`WATCHDOG_GRACE`] after the stop request or the time limit. It prints
//! one line to stderr first and the process ends with exit code
//! [`FORCED_EXIT_CODE`], so a forced end can be told from a clean one (0)
//! and from an error (1). On Windows the process is terminated rather
//! than exited: a normal exit runs DLL detach routines, which can wait
//! for the very thread that is stuck.

use super::Load;
use anyhow::Result;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const REPORT_INTERVAL: Duration = Duration::from_millis(250);

/// How often the watchdog looks for a stop request or the time limit.
const WATCHDOG_POLL: Duration = Duration::from_millis(100);
/// How long the window loop gets to return after a stop before the process
/// ends itself.
pub const WATCHDOG_GRACE: Duration = Duration::from_secs(2);
/// Exit code of a child that its watchdog had to end. Not 0 (clean), not 1
/// (error); the parent only checks that the child is gone and accepts any.
pub const FORCED_EXIT_CODE: u32 = 3;

/// The lifetime limit of the child, checked: a NaN or infinite value would
/// make every `elapsed > max_secs` test false and the child immortal.
pub fn check_max_secs(max_secs: f64) -> Result<f64> {
    anyhow::ensure!(
        max_secs.is_finite() && max_secs > 0.0,
        "--load-child-max-secs must be a positive, finite number of seconds (got {max_secs})"
    );
    Ok(max_secs)
}

/// End this process now, without running exit handlers.
fn force_exit() -> ! {
    #[cfg(windows)]
    {
        use windows::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
        // SAFETY: the pseudo handle of the current process is always valid.
        // TerminateProcess does not notify DLLs, so a main thread stuck in
        // DwmFlush cannot hold up the exit the way ExitProcess (what
        // `std::process::exit` calls) could.
        let _ = unsafe { TerminateProcess(GetCurrentProcess(), FORCED_EXIT_CODE) };
    }
    // Not reached on Windows unless termination failed.
    std::process::exit(FORCED_EXIT_CODE as i32)
}
/// Each worker computes for this long, then sleeps for [`CPU_IDLE`].
pub const CPU_BUSY: Duration = Duration::from_millis(10);
pub const CPU_IDLE: Duration = Duration::from_millis(10);
const READY: &str = "ready";

/// Cumulative counters reported by the child.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoadStat {
    pub elapsed_micros: u64,
    pub ui_frames: u64,
    pub cpu_iterations: u64,
}

impl LoadStat {
    pub fn to_line(self) -> String {
        format!(
            "stat {} {} {}",
            self.elapsed_micros, self.ui_frames, self.cpu_iterations
        )
    }

    pub fn parse(line: &str) -> Option<Self> {
        let mut it = line.split_ascii_whitespace();
        if it.next()? != "stat" {
            return None;
        }
        let mut num = || it.next()?.parse::<u64>().ok();
        let s = Self {
            elapsed_micros: num()?,
            ui_frames: num()?,
            cpu_iterations: num()?,
        };
        it.next().is_none().then_some(s)
    }

    /// (UI frames per second, CPU iterations per second) between two
    /// reports; `None` unless `self` is strictly later than `earlier`.
    pub fn rates_since(self, earlier: LoadStat) -> Option<(f64, f64)> {
        let dt = self.elapsed_micros.checked_sub(earlier.elapsed_micros)?;
        if dt == 0 {
            return None;
        }
        let per_sec = |now: u64, then: u64| now.saturating_sub(then) as f64 * 1e6 / dt as f64;
        Some((
            per_sec(self.ui_frames, earlier.ui_frames),
            per_sec(self.cpu_iterations, earlier.cpu_iterations),
        ))
    }
}

pub fn is_ready_line(line: &str) -> bool {
    line.trim() == READY
}

/// Number of duty-cycled workers for `--load cpu`: half the logical
/// processors, at least one.
pub fn cpu_workers(logical_processors: usize) -> usize {
    (logical_processors / 2).max(1)
}

/// One-line description for the report.
pub fn describe(load: Load, logical_processors: usize) -> String {
    let ui = "full-screen animated window (moving gradient, bars, scrolling text) paced by the compositor";
    match load {
        Load::None => "not requested".to_string(),
        Load::Ui => ui.to_string(),
        Load::Cpu => format!(
            "{ui}, plus {} worker threads busy {} ms out of every {} ms",
            cpu_workers(logical_processors),
            CPU_BUSY.as_millis(),
            (CPU_BUSY + CPU_IDLE).as_millis()
        ),
    }
}

/// A fixed amount of integer work (xorshift); returns the new state.
#[inline(never)]
fn work_batch(mut x: u64) -> u64 {
    for _ in 0..BATCH {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
    }
    x
}
const BATCH: u64 = 4096;

/// Busy for [`CPU_BUSY`], idle for [`CPU_IDLE`], until `stop`. Adds the
/// iterations it completed to `iterations`.
fn cpu_worker(stop: &AtomicBool, iterations: &AtomicU64) {
    let mut x = 0x9E37_79B9_7F4A_7C15u64;
    while !stop.load(Relaxed) {
        let until = Instant::now() + CPU_BUSY;
        while Instant::now() < until {
            x = std::hint::black_box(work_batch(x));
            iterations.fetch_add(BATCH, Relaxed);
        }
        std::thread::sleep(CPU_IDLE);
    }
}

fn spawn_cpu_workers(
    n: usize,
    stop: &Arc<AtomicBool>,
    iterations: &Arc<AtomicU64>,
) -> Result<Vec<std::thread::JoinHandle<()>>> {
    (0..n)
        .map(|i| {
            let (stop, iterations) = (stop.clone(), iterations.clone());
            Ok(std::thread::Builder::new()
                .name(format!("bench-load-cpu-{i}"))
                .spawn(move || cpu_worker(&stop, &iterations))?)
        })
        .collect()
}

/// Entry point of the child process. Returns when the parent went away,
/// the window was closed or `max_secs` elapsed. If the window loop does not
/// return within [`WATCHDOG_GRACE`] of that, this function never returns:
/// the watchdog prints one line to stderr and ends the process with
/// [`FORCED_EXIT_CODE`]. A `max_secs` that is not a positive finite number
/// is refused before anything starts.
pub fn child_main(load: Load, max_secs: f64) -> Result<()> {
    let max_secs = check_max_secs(max_secs)?;
    let stop = Arc::new(AtomicBool::new(false));
    let frames = Arc::new(AtomicU64::new(0));
    let iterations = Arc::new(AtomicU64::new(0));

    // The parent holds our stdin; end of file means it is gone.
    {
        let stop = stop.clone();
        std::thread::Builder::new()
            .name("bench-load-stdin".into())
            .spawn(move || {
                let mut buf = [0u8; 64];
                let mut stdin = std::io::stdin();
                while matches!(stdin.read(&mut buf), Ok(n) if n > 0) {}
                stop.store(true, Relaxed);
            })?;
    }

    let workers = if load == Load::Cpu {
        let n = cpu_workers(std::thread::available_parallelism().map_or(1, |n| n.get()));
        spawn_cpu_workers(n, &stop, &iterations)?
    } else {
        Vec::new()
    };

    let started = Instant::now();
    let reporter = {
        let (stop, frames, iterations) = (stop.clone(), frames.clone(), iterations.clone());
        move || {
            let mut out = std::io::stdout();
            while !stop.load(Relaxed) {
                if started.elapsed().as_secs_f64() > max_secs {
                    stop.store(true, Relaxed);
                    break;
                }
                let stat = LoadStat {
                    elapsed_micros: started.elapsed().as_micros() as u64,
                    ui_frames: frames.load(Relaxed),
                    cpu_iterations: iterations.load(Relaxed),
                };
                if writeln!(out, "{}", stat.to_line())
                    .and_then(|_| out.flush())
                    .is_err()
                {
                    stop.store(true, Relaxed);
                    break;
                }
                std::thread::sleep(REPORT_INTERVAL);
            }
        }
    };
    let on_ready = move || -> Result<()> {
        println!("{READY}");
        std::io::stdout().flush()?;
        std::thread::Builder::new()
            .name("bench-load-report".into())
            .spawn(reporter)?;
        Ok(())
    };

    // The window loop paces itself on the compositor and can block there
    // (a locked or disconnected session). A topmost window must never
    // outlive the benchmark, so once a stop is requested or the time limit
    // passes, the process ends itself if the loop has not returned.
    {
        let stop = stop.clone();
        std::thread::Builder::new()
            .name("bench-load-watchdog".into())
            .spawn(move || {
                while !stop.load(Relaxed) && started.elapsed().as_secs_f64() <= max_secs {
                    std::thread::sleep(WATCHDOG_POLL);
                }
                stop.store(true, Relaxed);
                std::thread::sleep(WATCHDOG_GRACE);
                // Still here: the main thread is stuck. Ending the process
                // destroys the window with it.
                eprintln!(
                    "segcap-bench: load: the window loop did not return within {} s of the stop request; ending the process (exit code {FORCED_EXIT_CODE})",
                    WATCHDOG_GRACE.as_secs()
                );
                force_exit();
            })?;
    }

    let result = match load {
        Load::None => Ok(()),
        Load::Ui | Load::Cpu => run_window(&stop, &frames, on_ready),
    };
    stop.store(true, Relaxed);
    for w in workers {
        let _ = w.join();
    }
    result
}

#[cfg(not(windows))]
fn run_window(
    _stop: &AtomicBool,
    _frames: &AtomicU64,
    _on_ready: impl FnOnce() -> Result<()>,
) -> Result<()> {
    Err(crate::UnsupportedPlatform.into())
}

#[cfg(windows)]
use window::run as run_window;

/// The animated window: GDI drawing into a back buffer, one `BitBlt` per
/// frame, paced by `DwmFlush` (one compositor frame, so display refresh).
/// Animation is a function of elapsed time, so the content moves at the
/// same speed whatever frame rate is achieved.
#[cfg(windows)]
mod window {
    use super::*;
    use crate::winerr::HrExt;
    use anyhow::{bail, Context};
    use windows::core::w;
    use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
    use windows::Win32::Graphics::Dwm::DwmFlush;
    use windows::Win32::Graphics::Gdi::{
        BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreateFontW, CreateSolidBrush,
        DeleteDC, DeleteObject, FillRect, GetDC, ReleaseDC, SelectObject, SetBkMode, SetTextColor,
        TextOutW, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, HDC, OUT_DEFAULT_PRECIS,
        SRCCOPY, TRANSPARENT,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetSystemMetrics,
        PeekMessageW, PostQuitMessage, RegisterClassW, ShowWindow, TranslateMessage, MSG,
        PM_REMOVE, SM_CXSCREEN, SM_CYSCREEN, SW_SHOWNOACTIVATE, WM_DESTROY, WM_ERASEBKGND,
        WM_LBUTTONDOWN, WM_QUIT, WM_RBUTTONDOWN, WNDCLASSW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
        WS_EX_TOPMOST, WS_POPUP,
    };

    unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
        match msg {
            WM_DESTROY => {
                // SAFETY: plain call on the window's own thread.
                unsafe { PostQuitMessage(0) };
                LRESULT(0)
            }
            // A click closes the window (and with it the workload).
            WM_LBUTTONDOWN | WM_RBUTTONDOWN => {
                // SAFETY: hwnd is the window this procedure was called for.
                let _ = unsafe { DestroyWindow(hwnd) };
                LRESULT(0)
            }
            // Every frame repaints the whole client area.
            WM_ERASEBKGND => LRESULT(1),
            // SAFETY: forwarding the unmodified message.
            _ => unsafe { DefWindowProcW(hwnd, msg, w, l) },
        }
    }

    fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
        COLORREF(r as u32 | (g as u32) << 8 | (b as u32) << 16)
    }

    /// A smooth colour wheel; `phase` wraps at 1.0.
    fn wheel(phase: f64) -> COLORREF {
        let ch = |offset: f64| {
            let v = ((phase + offset) * std::f64::consts::TAU).sin() * 0.5 + 0.5;
            (40.0 + v * 180.0) as u8
        };
        rgb(ch(0.0), ch(1.0 / 3.0), ch(2.0 / 3.0))
    }

    fn fill(dc: HDC, rect: RECT, color: COLORREF) {
        // SAFETY: the brush is created, used and deleted here; `rect`
        // outlives the call.
        unsafe {
            let brush = CreateSolidBrush(color);
            FillRect(dc, &rect, brush);
            let _ = DeleteObject(brush.into());
        }
    }

    const STRIPS: i32 = 48;
    const TEXT_LINES: i32 = 14;

    fn draw(dc: HDC, w: i32, h: i32, t: f64, line_height: i32) {
        // Moving gradient: vertical strips whose colours travel sideways.
        for i in 0..STRIPS {
            let rect = RECT {
                left: i * w / STRIPS,
                top: 0,
                right: (i + 1) * w / STRIPS,
                bottom: h,
            };
            fill(dc, rect, wheel(i as f64 / STRIPS as f64 + t * 0.15));
        }
        // Horizontal bars sweeping down at different speeds.
        let bar = (h / 40).max(4);
        for i in 0..6 {
            let speed = 0.11 + 0.07 * i as f64;
            let y = ((t * speed + i as f64 * 0.17).fract() * (h + bar) as f64) as i32 - bar;
            let rect = RECT {
                left: 0,
                top: y,
                right: w,
                bottom: y + bar,
            };
            fill(dc, rect, wheel(0.5 + i as f64 * 0.13));
        }
        // Vertical bars sweeping across.
        let bar = (w / 60).max(4);
        for i in 0..4 {
            let speed = 0.09 + 0.05 * i as f64;
            let x = ((t * speed + i as f64 * 0.23).fract() * (w + bar) as f64) as i32 - bar;
            let rect = RECT {
                left: x,
                top: 0,
                right: x + bar,
                bottom: h,
            };
            fill(dc, rect, rgb(245, 245, 245));
        }
        // Scrolling text, two line heights per second.
        let scroll = t * 2.0;
        let first = scroll.floor() as i64;
        let offset = (scroll.fract() * line_height as f64) as i32;
        for i in 0..=TEXT_LINES {
            let n = first + i as i64;
            let text: Vec<u16> = format!(
                "segcap-bench synthetic load, line {n:06}: the quick brown fox jumps over the lazy dog 0123456789"
            )
            .encode_utf16()
            .collect();
            let y = h / 8 + i * line_height - offset;
            // SAFETY: valid device context and a live slice.
            let _ = unsafe { TextOutW(dc, w / 16, y, &text) };
        }
    }

    pub fn run(
        stop: &AtomicBool,
        frames: &AtomicU64,
        on_ready: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        crate::sysinfo::set_dpi_awareness();
        let class = w!("SegcapBenchLoad");
        // SAFETY: standard window creation on this thread; every handle
        // created below is released before returning.
        unsafe {
            let hinstance: HINSTANCE = GetModuleHandleW(None).ctx("GetModuleHandleW")?.into();
            let wc = WNDCLASSW {
                lpfnWndProc: Some(wndproc),
                hInstance: hinstance,
                lpszClassName: class,
                ..Default::default()
            };
            if RegisterClassW(&wc) == 0 {
                bail!(
                    "RegisterClassW(SegcapBenchLoad) failed: {}",
                    windows::core::Error::from_win32()
                );
            }
            let (w, h) = (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN));
            if w <= 0 || h <= 0 {
                bail!("GetSystemMetrics reports a {w}x{h} primary display");
            }
            let hwnd = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                class,
                w!("segcap-bench synthetic load"),
                WS_POPUP,
                0,
                0,
                w,
                h,
                None,
                None,
                Some(hinstance),
                None,
            )
            .with_ctx(|| format!("CreateWindowExW(borderless {w}x{h})"))?;
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);

            let window_dc = GetDC(Some(hwnd));
            let mem_dc = CreateCompatibleDC(Some(window_dc));
            let bitmap = CreateCompatibleBitmap(window_dc, w, h);
            if window_dc.is_invalid() || mem_dc.is_invalid() || bitmap.is_invalid() {
                bail!("creating the {w}x{h} GDI back buffer failed");
            }
            let old_bitmap = SelectObject(mem_dc, bitmap.into());
            let line_height = (h / 28).max(12);
            let font = CreateFontW(
                line_height * 3 / 4,
                0,
                0,
                0,
                600,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                OUT_DEFAULT_PRECIS,
                CLIP_DEFAULT_PRECIS,
                CLEARTYPE_QUALITY,
                0,
                w!("Segoe UI"),
            );
            let old_font = SelectObject(mem_dc, font.into());
            SetBkMode(mem_dc, TRANSPARENT);
            SetTextColor(mem_dc, rgb(255, 255, 255));

            on_ready().context("reporting readiness to the benchmark")?;
            let started = Instant::now();
            let mut msg = MSG::default();
            'frames: while !stop.load(Relaxed) {
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    if msg.message == WM_QUIT {
                        break 'frames;
                    }
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                draw(mem_dc, w, h, started.elapsed().as_secs_f64(), line_height);
                let _ = BitBlt(window_dc, 0, 0, w, h, Some(mem_dc), 0, 0, SRCCOPY);
                frames.fetch_add(1, Relaxed);
                // Wait for the compositor's next frame; without composition
                // fall back to a 60 Hz sleep.
                if DwmFlush().is_err() {
                    std::thread::sleep(Duration::from_micros(16_667));
                }
            }

            SelectObject(mem_dc, old_font);
            SelectObject(mem_dc, old_bitmap);
            let _ = DeleteObject(font.into());
            let _ = DeleteObject(bitmap.into());
            let _ = DeleteDC(mem_dc);
            ReleaseDC(Some(hwnd), window_dc);
            let _ = DestroyWindow(hwnd);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_lifetime_limit_must_be_finite_and_positive() {
        assert_eq!(check_max_secs(600.0).unwrap(), 600.0);
        assert_eq!(check_max_secs(0.5).unwrap(), 0.5);
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 0.0, -1.0] {
            let e = check_max_secs(bad).unwrap_err().to_string();
            assert!(e.contains("--load-child-max-secs"), "{e}");
            // Refused before any thread or window exists.
            assert!(child_main(Load::None, bad).is_err());
        }
        // Distinct from a clean exit and from an error exit.
        const { assert!(FORCED_EXIT_CODE != 0 && FORCED_EXIT_CODE != 1) };
    }

    #[test]
    fn stat_lines_round_trip() {
        let s = LoadStat {
            elapsed_micros: 1_250_000,
            ui_frames: 75,
            cpu_iterations: 9_000_000_000,
        };
        assert_eq!(s.to_line(), "stat 1250000 75 9000000000");
        assert_eq!(LoadStat::parse(&s.to_line()), Some(s));
        assert_eq!(
            LoadStat::parse("stat 1 2 3\r"),
            Some(LoadStat {
                elapsed_micros: 1,
                ui_frames: 2,
                cpu_iterations: 3,
            })
        );
        for bad in [
            "",
            "ready",
            "stat 1 2",
            "stat 1 2 3 4",
            "stat a b c",
            "stats 1 2 3",
        ] {
            assert_eq!(LoadStat::parse(bad), None, "{bad:?}");
        }
        assert!(is_ready_line("ready\r\n"));
        assert!(!is_ready_line("stat 1 2 3"));
    }

    #[test]
    fn rates_between_reports() {
        let a = LoadStat {
            elapsed_micros: 1_000_000,
            ui_frames: 60,
            cpu_iterations: 1_000,
        };
        let b = LoadStat {
            elapsed_micros: 1_500_000,
            ui_frames: 90,
            cpu_iterations: 3_000,
        };
        assert_eq!(b.rates_since(a), Some((60.0, 4_000.0)));
        assert_eq!(a.rates_since(a), None);
        assert_eq!(a.rates_since(b), None);
    }

    #[test]
    fn worker_count_and_description() {
        assert_eq!(cpu_workers(1), 1);
        assert_eq!(cpu_workers(16), 8);
        assert_eq!(describe(Load::None, 16), "not requested");
        assert!(describe(Load::Cpu, 16).contains("8 worker threads busy 10 ms out of every 20 ms"));
        assert!(!describe(Load::Ui, 16).contains("worker"));
    }

    #[test]
    fn cpu_worker_counts_work_and_stops() {
        let stop = Arc::new(AtomicBool::new(false));
        let iterations = Arc::new(AtomicU64::new(0));
        let workers = spawn_cpu_workers(2, &stop, &iterations).unwrap();
        std::thread::sleep(Duration::from_millis(60));
        stop.store(true, Relaxed);
        for w in workers {
            w.join().unwrap();
        }
        let n = iterations.load(Relaxed);
        assert!(n > 0 && n.is_multiple_of(BATCH), "{n}");
    }
}
