//! Input and focus events from low-level hooks and WinEvents.
//!
//! Runs on a dedicated thread with its own message loop (low-level hooks
//! are called on the installing thread, through its message queue). The hook
//! callbacks only timestamp, coalesce and `try_send` into a bounded channel;
//! they never block, never allocate beyond the event itself, and never let a
//! panic unwind into user32. A full channel drops the event and counts it.
//!
//! Privacy:
//! - keys are recorded as virtual-key + scan code + modifiers, never as
//!   characters; an ordered key stream can still reveal typed text, which is
//!   why logging can be paused at any time (`set_input_logging(false)`):
//!   while paused nothing is recorded or traced, not even mouse moves or
//!   focus changes;
//! - window titles are only recorded when `capture_window_titles` is on.
//!   Title changes of the foreground window are picked up by polling it a
//!   few times per second from this thread's timer, not by a global
//!   EVENT_OBJECT_NAMECHANGE hook (which fires for every caption and
//!   control in the session and is far too chatty);
//! - while the secure desktop is active (UAC prompt, Ctrl+Alt+Del, lock
//!   screen password entry) low-level hooks are not called at all, so
//!   nothing typed there can ever be logged. This is an OS guarantee, not
//!   something this module has to enforce.

use crate::clock::SessionClock;
use crate::coalesce::{ModifierTracker, MouseCoalescer};
use crate::gate::SinkMsg;
use crate::stats::Counters;
use crate::winerr::HrExt;
use anyhow::Result;
use crossbeam_channel::{Sender, TrySendError};
use segcap_core::model::{Hns, InputEvent, InputEventKind, MouseButton};
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::core::PWSTR;
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{
    GetCurrentThreadId, OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
use windows::Win32::UI::WindowsAndMessaging::*;

pub struct InputThread {
    pub tx: Sender<SinkMsg>,
    pub enabled: Arc<AtomicBool>,
    pub capture_titles: bool,
    pub counters: Arc<Counters>,
    /// Mouse moves are coalesced to one per video frame interval.
    pub frame_interval: Hns,
    /// Set to this thread's id as soon as its message queue exists (before
    /// any hook is installed), so `post_quit` can always reach it.
    pub thread_id: Arc<AtomicU32>,
}

/// How often the foreground window is re-checked for title changes.
const FOCUS_POLL: Duration = Duration::from_millis(250);

struct HookState {
    tx: Sender<SinkMsg>,
    clock: SessionClock,
    enabled: Arc<AtomicBool>,
    capture_titles: bool,
    counters: Arc<Counters>,
    coalescer: MouseCoalescer,
    mods: ModifierTracker,
    last_focus: Option<(String, String, u32)>,
    /// Executable name of the last foreground window, keyed by (hwnd, pid),
    /// so the 4 Hz poll does not open the process every time.
    exe_cache: Option<(isize, u32, String)>,
}

thread_local! {
    static STATE: RefCell<Option<HookState>> = const { RefCell::new(None) };
}

impl HookState {
    fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    fn emit(&mut self, e: InputEvent) {
        if !self.enabled() {
            return;
        }
        match self.tx.try_send(SinkMsg::Event(e)) {
            Ok(()) => {
                self.counters.input_events.fetch_add(1, Ordering::Relaxed);
            }
            Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
                self.counters
                    .input_events_dropped
                    .fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Emit a non-move event, flushing any pending coalesced move first.
    fn emit_ordered(&mut self, e: InputEvent) {
        if let Some(m) = self.coalescer.flush() {
            self.emit(m);
        }
        self.emit(e);
    }
}

fn with_state(f: impl FnOnce(&mut HookState)) {
    // A panic must not unwind into user32: catch and drop the event.
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        STATE.with(|s| {
            if let Ok(mut g) = s.try_borrow_mut() {
                if let Some(st) = g.as_mut() {
                    f(st);
                }
            }
        })
    }));
}

fn now_ticks() -> i64 {
    crate::clock::raw_now().0
}

unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let ticks = now_ticks();
        // SAFETY: for WH_MOUSE_LL with HC_ACTION, lparam points at an MSLLHOOKSTRUCT.
        let info = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
        let msg = wparam.0 as u32;
        let (x, y) = (info.pt.x, info.pt.y);
        let hi = (info.mouseData >> 16) as u16;
        with_state(|st| {
            if !st.enabled() {
                return;
            }
            let t = st.clock.ticks_to_session(ticks);
            let down = matches!(
                msg,
                WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN
            );
            let button = |button| InputEventKind::MouseButton { x, y, button, down };
            let kind = match msg {
                WM_MOUSEMOVE => {
                    if let Some(e) = st.coalescer.on_move(t, x, y) {
                        st.emit(e);
                    }
                    return;
                }
                WM_LBUTTONDOWN | WM_LBUTTONUP => button(MouseButton::Left),
                WM_RBUTTONDOWN | WM_RBUTTONUP => button(MouseButton::Right),
                WM_MBUTTONDOWN | WM_MBUTTONUP => button(MouseButton::Middle),
                WM_XBUTTONDOWN | WM_XBUTTONUP => button(if hi == 2 {
                    MouseButton::X2
                } else {
                    MouseButton::X1
                }),
                WM_MOUSEWHEEL | WM_MOUSEHWHEEL => InputEventKind::MouseWheel {
                    x,
                    y,
                    delta: hi as i16 as i32,
                    horizontal: msg == WM_MOUSEHWHEEL,
                },
                _ => return,
            };
            st.emit_ordered(InputEvent { t_hns: t, kind });
        });
    }
    // SAFETY: always pass the event on.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

unsafe extern "system" fn keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let ticks = now_ticks();
        // SAFETY: for WH_KEYBOARD_LL with HC_ACTION, lparam points at a KBDLLHOOKSTRUCT.
        let info = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        let down = matches!(wparam.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
        let vk = info.vkCode;
        // Extended keys (right Ctrl/Alt, arrows, ...) get the 0xE0 prefix,
        // like a set-1 scan code, so they stay distinguishable.
        let scan = if info.flags.contains(LLKHF_EXTENDED) {
            0xE000 | info.scanCode
        } else {
            info.scanCode
        };
        with_state(|st| {
            // Modifier state is tracked even while paused so it is right on resume.
            st.mods.update(vk, down);
            if !st.enabled() {
                return;
            }
            let t = st.clock.ticks_to_session(ticks);
            let modifiers = st.mods.modifiers();
            st.emit_ordered(InputEvent {
                t_hns: t,
                kind: InputEventKind::Key {
                    vk,
                    scan,
                    down,
                    modifiers,
                },
            });
        });
    }
    // SAFETY: always pass the event on.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

fn exe_name(pid: u32) -> String {
    // SAFETY: handle is closed below; the buffer length is passed in/out.
    unsafe {
        let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            // Elevated or protected processes deny even limited queries.
            return String::new();
        };
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let r =
            QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len);
        let _ = CloseHandle(h);
        if r.is_err() {
            return String::new();
        }
        let path = String::from_utf16_lossy(&buf[..len as usize]);
        path.rsplit(['\\', '/']).next().unwrap_or(&path).to_string()
    }
}

fn window_title(hwnd: HWND) -> String {
    let mut buf = [0u16; 512];
    // SAFETY: valid buffer; GetWindowTextW truncates to its length.
    let n = unsafe { GetWindowTextW(hwnd, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

fn report_focus(hwnd: HWND) {
    if hwnd.is_invalid() {
        return;
    }
    let ticks = now_ticks();
    let mut pid = 0u32;
    // SAFETY: valid out pointer.
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    with_state(|st| {
        if !st.enabled() {
            return;
        }
        let app = match &st.exe_cache {
            Some((h, p, name)) if *h == hwnd.0 as isize && *p == pid => name.clone(),
            _ => {
                let name = exe_name(pid);
                st.exe_cache = Some((hwnd.0 as isize, pid, name.clone()));
                name
            }
        };
        let title = if st.capture_titles {
            window_title(hwnd)
        } else {
            String::new()
        };
        let key = (app.clone(), title.clone(), pid);
        if st.last_focus.as_ref() == Some(&key) {
            return;
        }
        st.last_focus = Some(key);
        let t = st.clock.ticks_to_session(ticks);
        st.emit_ordered(InputEvent {
            t_hns: t,
            kind: InputEventKind::FocusChange { app, title, pid },
        });
    });
}

unsafe extern "system" fn win_event_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    _id_object: i32,
    _id_child: i32,
    _thread: u32,
    _time: u32,
) {
    let _ = std::panic::catch_unwind(|| {
        if event == EVENT_SYSTEM_FOREGROUND {
            report_focus(hwnd);
        }
    });
}

impl InputThread {
    /// Publish the thread id, install hooks, report readiness through
    /// `ready`, and pump messages until WM_QUIT.
    pub fn run(self, clock: SessionClock, ready: crossbeam_channel::Sender<Result<()>>) {
        let r = self.run_inner(clock, &ready);
        if let Err(e) = r {
            tracing::error!(error = %format!("{e:#}"), "input hook thread failed; no input events will be recorded");
            let _ = ready.send(Err(e));
        }
        STATE.with(|s| *s.borrow_mut() = None);
    }

    fn run_inner(
        &self,
        clock: SessionClock,
        ready: &crossbeam_channel::Sender<Result<()>>,
    ) -> Result<()> {
        let mut mods = ModifierTracker::default();
        for vk in [0xA0u32, 0xA1, 0xA2, 0xA3, 0xA4, 0xA5, 0x5B, 0x5C] {
            // SAFETY: no preconditions; high bit set means the key is down now.
            let down = unsafe { GetAsyncKeyState(vk as i32) } as u16 & 0x8000 != 0;
            mods.update(vk, down);
        }
        STATE.with(|s| {
            *s.borrow_mut() = Some(HookState {
                tx: self.tx.clone(),
                clock,
                enabled: self.enabled.clone(),
                capture_titles: self.capture_titles,
                counters: self.counters.clone(),
                coalescer: MouseCoalescer::new(self.frame_interval),
                mods,
                last_focus: None,
                exe_cache: None,
            })
        });
        // SAFETY: all calls below are plain Win32 calls on this thread; the
        // hooks are removed before returning.
        unsafe {
            // Create the message queue before anyone posts to it.
            let mut msg = MSG::default();
            let _ = PeekMessageW(&mut msg, None, WM_USER, WM_USER, PM_NOREMOVE);
            self.thread_id
                .store(GetCurrentThreadId(), Ordering::Release);
            let module = GetModuleHandleW(None).ctx("GetModuleHandleW(NULL)")?;
            let mouse = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), Some(module.into()), 0)
                .ctx("SetWindowsHookExW(WH_MOUSE_LL)")?;
            let keyboard = match SetWindowsHookExW(
                WH_KEYBOARD_LL,
                Some(keyboard_proc),
                Some(module.into()),
                0,
            ) {
                Ok(h) => h,
                Err(e) => {
                    let _ = UnhookWindowsHookEx(mouse);
                    return Err(e).ctx("SetWindowsHookExW(WH_KEYBOARD_LL)");
                }
            };
            let flags = WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS;
            let fg = SetWinEventHook(
                EVENT_SYSTEM_FOREGROUND,
                EVENT_SYSTEM_FOREGROUND,
                None,
                Some(win_event_proc),
                0,
                0,
                flags,
            );
            if fg.is_invalid() {
                tracing::warn!("SetWinEventHook(EVENT_SYSTEM_FOREGROUND) failed; focus changes are picked up by polling only");
            }
            let interval_ms = ((self.frame_interval / 10_000).max(1)) as u32;
            // With no window, SetTimer ignores the id argument and returns
            // a new one; that returned id is what KillTimer needs.
            let timer = SetTimer(None, 0, interval_ms, None);
            if timer == 0 {
                tracing::warn!("SetTimer failed; mouse moves are flushed only by other input and focus is not polled");
            }
            tracing::info!(
                capture_titles = self.capture_titles,
                coalesce_ms = interval_ms,
                focus_poll_ms = FOCUS_POLL.as_millis() as u64,
                "input hooks installed (WH_MOUSE_LL, WH_KEYBOARD_LL, WinEvent foreground)"
            );
            let _ = ready.send(Ok(()));
            report_focus(GetForegroundWindow());
            let mut last_focus_poll = Instant::now();

            loop {
                let r = GetMessageW(&mut msg, None, 0, 0);
                if r.0 <= 0 {
                    break; // WM_QUIT (0) or error (-1)
                }
                if msg.message == WM_TIMER && msg.hwnd.is_invalid() {
                    with_state(|st| {
                        let now = st.clock.now();
                        if let Some(e) = st.coalescer.poll(now) {
                            st.emit(e);
                        }
                    });
                    if last_focus_poll.elapsed() >= FOCUS_POLL {
                        last_focus_poll = Instant::now();
                        // Catches title changes of the foreground window
                        // (and any foreground change the WinEvent missed);
                        // report_focus only emits when something changed.
                        report_focus(GetForegroundWindow());
                    }
                    continue;
                }
                DispatchMessageW(&msg);
            }
            with_state(|st| {
                if let Some(e) = st.coalescer.flush() {
                    st.emit(e);
                }
            });
            if timer != 0 {
                let _ = KillTimer(None, timer);
            }
            if !fg.is_invalid() {
                let _ = UnhookWinEvent(fg);
            }
            let _ = UnhookWindowsHookEx(keyboard);
            let _ = UnhookWindowsHookEx(mouse);
        }
        Ok(())
    }
}

/// Ask the input thread to exit its message loop.
pub fn post_quit(thread_id: u32) {
    // SAFETY: plain Win32 call; failure means the thread already exited.
    let _ = unsafe { PostThreadMessageW(thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) };
}
