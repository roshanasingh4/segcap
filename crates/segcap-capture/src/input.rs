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
//! - what must not be recorded at all is decided by `crate::redaction`
//!   and asked about here for every key, button and focus change: keys
//!   typed into a password field, and everything while a blocked
//!   application (or, in allow-list mode, one that is not listed) is in
//!   front. Those are counted (`input_redacted`), never identified, and a
//!   focus change onto such a window is recorded without its name;
//! - while the secure desktop is active (UAC prompt, Ctrl+Alt+Del, lock
//!   screen password entry) low-level hooks are not called at all, so
//!   nothing typed there can ever be logged. This is an OS guarantee, not
//!   something this module has to enforce. What the stream does show is
//!   that it happened: the OS still reports input activity, so typing in a
//!   UAC prompt is logged as an `input_blind` event (no keys, only the
//!   fact that input was not seen) followed by `input_restored`.
//!
//! Health. Low-level hooks can go blind without any error: Windows does not
//! call them while a window of an elevated process is in the foreground
//! (UIPI), and silently removes a hook whose callback was too slow. A
//! watchdog on this thread's timer compares hook activity with the input
//! time the OS reports (`GetLastInputInfo`); when the OS sees input the
//! hooks do not, an `input_blind` event is recorded and the hooks are
//! reinstalled, and the first callback afterwards records `input_restored`.
//! Modifier state is re-read from the keyboard whenever a key-up may have
//! been missed (focus change, unlock, after a blind episode).
//!
//! The thread also owns a message-only window that receives workstation
//! lock and unlock notifications (`session_locked` / `session_unlocked`).
//! Those, like the health events, are context rather than user input and are
//! recorded even while input logging is paused or switched off.

use crate::clock::SessionClock;
use crate::coalesce::{
    Deferred, InputWatchdog, ModifierTracker, MouseCoalescer, PointerTracker, WatchdogAction,
};
use crate::gate::SinkMsg;
use crate::geometry::monitor_id_for_name;
use crate::redact_win::RedactionShared;
use crate::redaction::InputVerdict;
use crate::stats::Counters;
use crate::winerr::{wide_to_string, HrExt};
use anyhow::Result;
use crossbeam_channel::{Sender, TrySendError};
use segcap_core::model::{Hns, InputEvent, InputEventKind, MonitorDesc, MouseButton, PixelRect};
use segcap_core::redaction::REDACTED_LABEL;
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITORINFOEXW, MONITOR_DEFAULTTONULL,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::RemoteDesktop::{
    WTSRegisterSessionNotification, WTSUnRegisterSessionNotification, NOTIFY_FOR_THIS_SESSION,
};
use windows::Win32::System::Threading::{GetCurrentThreadId, THREAD_PRIORITY_HIGHEST};
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetLastInputInfo, LASTINPUTINFO,
};
use windows::Win32::UI::WindowsAndMessaging::*;

pub struct InputThread {
    pub tx: Sender<SinkMsg>,
    /// Input logging on/off (the user can pause it at any time).
    pub enabled: Arc<AtomicBool>,
    /// Install the keyboard, mouse and focus hooks. When false the thread
    /// only watches lock and unlock.
    pub install_hooks: bool,
    pub capture_titles: bool,
    pub counters: Arc<Counters>,
    /// Decides what may be recorded (see `crate::redaction`).
    pub redaction: Arc<RedactionShared>,
    /// Mouse moves are coalesced to one per video frame interval.
    pub frame_interval: Hns,
    /// Set to this thread's id as soon as its message queue exists (before
    /// any hook is installed), so `post_quit` can always reach it.
    pub thread_id: Arc<AtomicU32>,
}

/// How often the foreground window is re-checked for title changes, and the
/// hooks for blindness.
const FOCUS_POLL: Duration = Duration::from_millis(250);

/// What identifies the foreground window for change detection.
type FocusKey = (String, String, u32);

struct HookState {
    tx: Sender<SinkMsg>,
    clock: SessionClock,
    enabled: Arc<AtomicBool>,
    capture_titles: bool,
    counters: Arc<Counters>,
    redaction: Arc<RedactionShared>,
    coalescer: MouseCoalescer,
    mods: ModifierTracker,
    last_focus: Option<FocusKey>,
    /// Rectangle last reported for the foreground window, and a changed one
    /// that is only reported once it stops changing (a window being dragged
    /// would otherwise produce an event on every poll).
    last_rect: Option<PixelRect>,
    settling_rect: Option<PixelRect>,
    watchdog: InputWatchdog,
    pointer: PointerTracker,
    /// The recorded monitor and the desktop topology, cached from the
    /// shared geometry (`geometry_generation` says when to refresh).
    monitor_rect: Option<PixelRect>,
    topology: Vec<MonitorDesc>,
    geometry_generation: Option<u32>,
    locked: bool,
}

thread_local! {
    static STATE: RefCell<Option<HookState>> = const { RefCell::new(None) };
    /// Lock and unlock notifications (locked, raw clock ticks) that arrived
    /// while `STATE` was borrowed: the session window procedure can be
    /// entered from inside another callback of this thread, when a call
    /// made there (reading a window title, say) dispatches sent messages.
    /// Borrowed only for a push or a pop, never across a call.
    static LOCK_NOTICES: RefCell<Option<Deferred<(bool, i64)>>> = const { RefCell::new(None) };
}

/// Most lock notifications kept while the state is busy.
const MAX_LOCK_NOTICES: usize = 16;

fn queue_lock_notice(locked: bool, ticks: i64) {
    LOCK_NOTICES.with(|q| {
        if let Ok(mut q) = q.try_borrow_mut() {
            q.get_or_insert_with(|| Deferred::new(MAX_LOCK_NOTICES))
                .push((locked, ticks));
        }
    });
}

/// Apply queued lock notifications, oldest first, for as long as the state
/// is free. Called when one arrives and again from the message loop, so a
/// notification that found the state borrowed is recorded a moment later
/// (with the time it arrived at) instead of being lost.
fn drain_lock_notices() {
    loop {
        let next = LOCK_NOTICES.with(|q| {
            q.try_borrow_mut()
                .ok()
                .and_then(|mut q| q.as_mut().and_then(Deferred::take))
        });
        let Some((locked, ticks)) = next else {
            return;
        };
        let mut handled = false;
        with_state(|st| {
            handled = true;
            st.locked = locked;
            st.counters.set_session_locked(locked);
            // Nothing is recorded while locked, whatever was in front.
            st.redaction.set_locked(locked);
            tracing::info!(locked, "workstation lock state changed");
            if !locked {
                // Win+L locks before the key-ups arrive.
                st.mods.resync(key_is_down);
            }
            let t = st.clock.ticks_to_session(ticks);
            st.emit_context(InputEvent {
                t_hns: t,
                kind: if locked {
                    InputEventKind::SessionLocked
                } else {
                    InputEventKind::SessionUnlocked
                },
            });
        });
        if !handled {
            LOCK_NOTICES.with(|q| {
                if let Ok(mut q) = q.try_borrow_mut() {
                    if let Some(q) = q.as_mut() {
                        q.put_back((locked, ticks));
                    }
                }
            });
            return;
        }
    }
}

fn key_is_down(vk: u32) -> bool {
    // SAFETY: no preconditions; the high bit means the key is down now.
    unsafe { GetAsyncKeyState(vk as i32) as u16 & 0x8000 != 0 }
}

impl HookState {
    fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    /// Record a context event (lock state, hook health). Not gated by input
    /// logging: these carry no user input.
    fn emit_context(&mut self, e: InputEvent) {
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

    fn emit(&mut self, e: InputEvent) {
        if !self.enabled() {
            return;
        }
        self.emit_context(e);
    }

    /// Emit a non-move event, flushing any pending coalesced move first.
    fn emit_ordered(&mut self, e: InputEvent) {
        if let Some(m) = self.coalescer.flush() {
            self.emit(m);
        }
        self.emit(e);
    }

    /// A hook callback ran at `t`: feed the watchdog, and close a blind
    /// episode if one was open.
    fn hook_seen(&mut self, t: Hns) {
        if self.watchdog.on_hook(t) {
            tracing::info!("input hooks are receiving events again");
            // Key-ups during the blind episode never arrived.
            self.mods.resync(key_is_down);
            self.redaction.keys_checked(key_is_down);
            self.emit_context(InputEvent {
                t_hns: t,
                kind: InputEventKind::InputRestored,
            });
        }
    }

    /// Pick up a new display geometry published by the video thread.
    fn refresh_geometry(&mut self) {
        let generation = self.counters.geometry_generation.load(Ordering::Relaxed);
        if self.geometry_generation == Some(generation) {
            return;
        }
        self.geometry_generation = Some(generation);
        if let Some(g) = self.counters.geometry() {
            if self.monitor_rect != Some(g.monitor_rect) {
                // The recorded monitor moved: report the pointer again.
                self.pointer.reset();
            }
            self.monitor_rect = Some(g.monitor_rect);
            self.topology = g.topology;
        }
    }

    /// Record whether the pointer is on the recorded monitor when that
    /// changes, so a reader knows when pointer coordinates are outside the
    /// video without testing every event against the geometry.
    fn pointer_at(&mut self, t: Hns, x: i32, y: i32) {
        let Some(rect) = self.monitor_rect else {
            return;
        };
        if !self.enabled() {
            // Nothing is recorded while paused; report afresh on resume.
            self.pointer.reset();
            return;
        }
        // Not while the screen is redacted, and not before the foreground
        // was looked at for the first time (which counts as redacted):
        // where the pointer is belongs to what is left out.
        let redacted = self.redaction.screen_redacted();
        if let Some(on_captured) = self.pointer.observe(rect.contains(x, y), redacted) {
            self.emit_ordered(InputEvent {
                t_hns: t,
                kind: InputEventKind::PointerMonitor { on_captured, x, y },
            });
        }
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
        // Synthesised by SendInput or similar (automation, remote control
        // tools, some assistive software), not by a physical device.
        let injected = info.flags & (LLMHF_INJECTED | LLMHF_LOWER_IL_INJECTED) != 0;
        with_state(|st| {
            let t = st.clock.ticks_to_session(ticks);
            st.hook_seen(t);
            let down = matches!(
                msg,
                WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN
            );
            if st.enabled() {
                let redact = match msg {
                    // Far too many to look at the foreground for each one;
                    // the video thread does that for every frame.
                    WM_MOUSEMOVE => st.redaction.screen_redacted(),
                    WM_LBUTTONUP | WM_RBUTTONUP | WM_MBUTTONUP | WM_XBUTTONUP => {
                        st.redaction.pointer(false, false) == InputVerdict::Redact
                    }
                    WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
                        st.redaction.pointer(true, false) == InputVerdict::Redact
                    }
                    _ if down => st.redaction.pointer(true, true) == InputVerdict::Redact,
                    _ => false,
                };
                if redact {
                    // Not where the pointer is, not what it did. A move
                    // still waiting to be written is from before; the
                    // pointer is reported afresh afterwards.
                    let _ = st.coalescer.flush();
                    st.pointer.reset();
                    return;
                }
            }
            // Before the pause check: while paused this only forgets the
            // pointer state, so it is reported afresh on resume.
            st.pointer_at(t, x, y);
            if !st.enabled() {
                return;
            }
            let button = |button| InputEventKind::MouseButton {
                x,
                y,
                button,
                down,
                injected,
            };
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
                    injected,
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
        let injected =
            info.flags.contains(LLKHF_INJECTED) || info.flags.contains(LLKHF_LOWER_IL_INJECTED);
        with_state(|st| {
            let t = st.clock.ticks_to_session(ticks);
            st.hook_seen(t);
            if !st.enabled() {
                // Modifier state is tracked even while paused so it is
                // right on resume.
                st.mods.update(vk, down);
                return;
            }
            let recorded = st.redaction.key(vk, down) == InputVerdict::Record;
            // A modifier whose press is not recorded is not reported on
            // the events that are.
            st.mods.apply(vk, down, recorded);
            if !recorded {
                return;
            }
            let modifiers = st.mods.modifiers();
            st.emit_ordered(InputEvent {
                t_hns: t,
                kind: InputEventKind::Key {
                    vk,
                    scan,
                    down,
                    modifiers,
                    injected,
                },
            });
        });
    }
    // SAFETY: always pass the event on.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

/// The window rectangle in virtual-desktop physical pixels (this process is
/// per-monitor DPI aware).
fn window_rect(hwnd: HWND) -> Option<PixelRect> {
    let mut r = RECT::default();
    // SAFETY: valid out pointer.
    unsafe { GetWindowRect(hwnd, &mut r) }.ok()?;
    Some(PixelRect {
        left: r.left,
        top: r.top,
        width: (r.right - r.left).max(0) as u32,
        height: (r.bottom - r.top).max(0) as u32,
    })
}

/// GDI device name of the monitor that shows most of the window.
fn window_monitor_name(hwnd: HWND) -> Option<String> {
    // SAFETY: plain queries; `info` is a properly sized MONITORINFOEXW,
    // which starts with a MONITORINFO.
    unsafe {
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONULL);
        if monitor.is_invalid() {
            return None;
        }
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        if !GetMonitorInfoW(
            monitor,
            &mut info as *mut MONITORINFOEXW as *mut MONITORINFO,
        )
        .as_bool()
        {
            return None;
        }
        Some(wide_to_string(&info.szDevice))
    }
}

/// Look at the foreground window: tell the redaction what is in front,
/// and record a focus change when the window, its title or its rectangle
/// changed.
fn report_focus() {
    let ticks = now_ticks();
    with_state(|st| {
        // Before the pause check: video and audio follow the foreground
        // whether or not input is being logged.
        let seen = st.redaction.observe_window();
        // A key release can be lost when the foreground changes hands.
        // Checked here, a few times per second and at every change, so a
        // key that is no longer held does not stay on the books.
        st.redaction.keys_checked(key_is_down);
        if !st.enabled() {
            return;
        }
        if seen.redacted {
            // That the focus went somewhere that is not recorded, once,
            // and nothing about where.
            let key = (REDACTED_LABEL.to_string(), REDACTED_LABEL.to_string(), 0);
            if st.last_focus.as_ref() == Some(&key) {
                return;
            }
            st.mods.resync(key_is_down);
            st.last_focus = Some(key);
            st.last_rect = None;
            st.settling_rect = None;
            let t = st.clock.ticks_to_session(ticks);
            st.emit_ordered(InputEvent {
                t_hns: t,
                kind: InputEventKind::FocusChange {
                    app: REDACTED_LABEL.to_string(),
                    title: REDACTED_LABEL.to_string(),
                    pid: 0,
                    rect: None,
                    monitor_id: None,
                },
            });
            return;
        }
        if seen.hwnd == 0 {
            // Between two windows; the next look says which.
            return;
        }
        let hwnd = HWND(seen.hwnd as *mut _);
        let pid = seen.pid;
        let app = seen.exe;
        let title = if st.capture_titles {
            seen.title
        } else {
            String::new()
        };
        let rect = window_rect(hwnd);
        let key = (app.clone(), title.clone(), pid);
        if st.last_focus.as_ref() == Some(&key) {
            // Same window: report a move or resize once it has settled.
            if rect == st.last_rect {
                st.settling_rect = None;
                return;
            }
            if st.settling_rect != rect {
                st.settling_rect = rect;
                return;
            }
        } else {
            // Another window has the focus: a key released while the switch
            // happened may never have reached the hook.
            st.mods.resync(key_is_down);
        }
        st.last_focus = Some(key);
        st.last_rect = rect;
        st.settling_rect = None;
        let monitor_id = window_monitor_name(hwnd)
            .and_then(|name| monitor_id_for_name(&st.topology, &name).map(str::to_string));
        let t = st.clock.ticks_to_session(ticks);
        st.emit_ordered(InputEvent {
            t_hns: t,
            kind: InputEventKind::FocusChange {
                app,
                title,
                pid,
                rect,
                monitor_id,
            },
        });
    });
}

unsafe extern "system" fn win_event_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    _hwnd: HWND,
    _id_object: i32,
    _id_child: i32,
    _thread: u32,
    _time: u32,
) {
    let _ = std::panic::catch_unwind(|| {
        if event == EVENT_SYSTEM_FOREGROUND {
            report_focus();
        } else if event == EVENT_OBJECT_FOCUS {
            // The keyboard focus moved to another control: whether it is
            // a password field has to be asked again.
            with_state(|st| st.redaction.focus_moved());
        }
    });
}

/// Window procedure of the message-only window that receives workstation
/// lock and unlock notifications.
unsafe extern "system" fn session_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_WTSSESSION_CHANGE {
        let locked = match wparam.0 as u32 {
            WTS_SESSION_LOCK => Some(true),
            WTS_SESSION_UNLOCK => Some(false),
            _ => None,
        };
        if let Some(locked) = locked {
            // Queued first, then applied if the state is free right now.
            queue_lock_notice(locked, now_ticks());
            drain_lock_notices();
        }
        return LRESULT(0);
    }
    // SAFETY: default handling for everything else.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// Create the message-only window and register it for session
/// notifications. `None` (with a log line) when that is not possible; the
/// recording works without it, only the lock events are missing.
///
/// # Safety
/// Must be called on the thread that pumps messages for the window.
unsafe fn create_session_window() -> Option<HWND> {
    // SAFETY: plain Win32 calls; the class name and window procedure are
    // 'static.
    unsafe {
        let module = GetModuleHandleW(None).ok()?;
        let class_name = w!("segcap.session-watch");
        let class = WNDCLASSW {
            lpfnWndProc: Some(session_wnd_proc),
            hInstance: module.into(),
            lpszClassName: class_name,
            ..Default::default()
        };
        // Fails harmlessly when an earlier session in this process already
        // registered the class; CreateWindowExW decides.
        let _ = RegisterClassW(&class);
        let hwnd = match CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class_name,
            w!("segcap"),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(module.into()),
            None,
        ) {
            Ok(h) => h,
            Err(e) => {
                tracing::warn!(error = %e, "CreateWindowExW(message-only) failed; lock and unlock are not recorded");
                return None;
            }
        };
        if let Err(e) = WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION) {
            tracing::warn!(error = %e, "WTSRegisterSessionNotification failed; lock and unlock are not recorded");
            let _ = DestroyWindow(hwnd);
            return None;
        }
        Some(hwnd)
    }
}

/// The two low-level hooks, installed and removed together.
struct Hooks {
    mouse: HHOOK,
    keyboard: HHOOK,
}

impl Hooks {
    /// # Safety
    /// Must be called on the thread that pumps messages for the hooks.
    unsafe fn install() -> Result<Self> {
        // SAFETY: plain Win32 calls; the procedures are 'static.
        unsafe {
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
            Ok(Self { mouse, keyboard })
        }
    }

    fn remove(self) {
        // SAFETY: handles from a successful install, removed exactly once.
        unsafe {
            let _ = UnhookWindowsHookEx(self.keyboard);
            let _ = UnhookWindowsHookEx(self.mouse);
        }
    }
}

/// `dwTime` of the last input the OS saw in this session.
fn os_input_tick() -> Option<u32> {
    let mut info = LASTINPUTINFO {
        cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    // SAFETY: properly sized out structure.
    unsafe { GetLastInputInfo(&mut info) }
        .as_bool()
        .then_some(info.dwTime)
}

/// Whether the foreground window belongs to an elevated process (the usual
/// reason for blind hooks). Best effort.
fn foreground_elevated() -> Option<bool> {
    let mut pid = 0u32;
    // SAFETY: plain queries with a valid out pointer.
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_invalid() {
            return None;
        }
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    (pid != 0)
        .then(|| crate::sysinfo::process_elevated(pid))
        .flatten()
}

impl InputThread {
    /// Publish the thread id, install hooks, report readiness through
    /// `ready`, and pump messages until WM_QUIT.
    pub fn run(self, clock: SessionClock, ready: crossbeam_channel::Sender<Result<()>>) {
        self.run_inner(clock, &ready);
        STATE.with(|s| *s.borrow_mut() = None);
        LOCK_NOTICES.with(|q| *q.borrow_mut() = None);
    }

    fn run_inner(&self, clock: SessionClock, ready: &crossbeam_channel::Sender<Result<()>>) {
        let mut mods = ModifierTracker::default();
        mods.resync(key_is_down);
        STATE.with(|s| {
            *s.borrow_mut() = Some(HookState {
                tx: self.tx.clone(),
                clock,
                enabled: self.enabled.clone(),
                capture_titles: self.capture_titles,
                counters: self.counters.clone(),
                redaction: self.redaction.clone(),
                coalescer: MouseCoalescer::new(self.frame_interval),
                mods,
                last_focus: None,
                last_rect: None,
                settling_rect: None,
                watchdog: InputWatchdog::default(),
                pointer: PointerTracker::default(),
                monitor_rect: None,
                topology: Vec::new(),
                geometry_generation: None,
                locked: false,
            })
        });
        with_state(|st| st.refresh_geometry());
        // SAFETY: all calls below are plain Win32 calls on this thread; the
        // hooks, the timer and the window are removed before returning.
        unsafe {
            // Create the message queue before anyone posts to it.
            let mut msg = MSG::default();
            let _ = PeekMessageW(&mut msg, None, WM_USER, WM_USER, PM_NOREMOVE);
            self.thread_id
                .store(GetCurrentThreadId(), Ordering::Release);
            let session_window = create_session_window();
            let mut hooks = None;
            let mut fg = HWINEVENTHOOK::default();
            let mut focus = HWINEVENTHOOK::default();
            let mut timer = 0usize;
            if self.install_hooks {
                // A hook callback that waits too long for the CPU delays
                // the user's input and gets the hook removed by Windows.
                // The callbacks do almost nothing, so running them ahead of
                // normal threads costs nobody anything.
                crate::sysinfo::set_current_thread_priority(THREAD_PRIORITY_HIGHEST, "input");
                match Hooks::install() {
                    Ok(h) => hooks = Some(h),
                    Err(e) => {
                        tracing::error!(error = %format!("{e:#}"), "input hooks could not be installed; no input events will be recorded");
                        let _ = ready.send(Err(e));
                    }
                }
            }
            if hooks.is_some() {
                let flags = WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS;
                fg = SetWinEventHook(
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
                focus = SetWinEventHook(
                    EVENT_OBJECT_FOCUS,
                    EVENT_OBJECT_FOCUS,
                    None,
                    Some(win_event_proc),
                    0,
                    0,
                    flags,
                );
                if focus.is_invalid() {
                    tracing::warn!("SetWinEventHook(EVENT_OBJECT_FOCUS) failed; a focus that moves without a click or a key is noticed by polling only");
                }
                let interval_ms = ((self.frame_interval / 10_000).max(1)) as u32;
                // With no window, SetTimer ignores the id argument and returns
                // a new one; that returned id is what KillTimer needs.
                timer = SetTimer(None, 0, interval_ms, None);
                if timer == 0 {
                    tracing::warn!("SetTimer failed; mouse moves are flushed only by other input and focus is not polled");
                }
                tracing::info!(
                    capture_titles = self.capture_titles,
                    coalesce_ms = interval_ms,
                    focus_poll_ms = FOCUS_POLL.as_millis() as u64,
                    lock_notifications = session_window.is_some(),
                    "input hooks installed (WH_MOUSE_LL, WH_KEYBOARD_LL, WinEvent foreground)"
                );
                let _ = ready.send(Ok(()));
                // The foreground first: until it has been looked at,
                // nothing may be recorded, the pointer included.
                report_focus();
                // Where the pointer is before the first mouse event.
                // Not written if that look found something to redact
                // (see `pointer_at`); it is then reported with the first
                // mouse event after the redaction.
                let mut pt = POINT::default();
                if GetCursorPos(&mut pt).is_ok() {
                    with_state(|st| {
                        let t = st.clock.now();
                        st.pointer_at(t, pt.x, pt.y);
                    });
                }
            } else if !self.install_hooks {
                tracing::info!(
                    lock_notifications = session_window.is_some(),
                    "input events are off; watching lock state only"
                );
                let _ = ready.send(Ok(()));
            }
            let mut last_focus_poll = Instant::now();

            loop {
                let r = GetMessageW(&mut msg, None, 0, 0);
                if r.0 <= 0 {
                    break; // WM_QUIT (0) or error (-1)
                }
                if msg.message == WM_TIMER && msg.hwnd.is_invalid() {
                    drain_lock_notices();
                    with_state(|st| {
                        st.refresh_geometry();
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
                        report_focus();
                        self.check_hooks(&mut hooks);
                    }
                    continue;
                }
                DispatchMessageW(&msg);
                // Anything that arrived while the state was borrowed.
                drain_lock_notices();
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
            if !focus.is_invalid() {
                let _ = UnhookWinEvent(focus);
            }
            if let Some(h) = hooks.take() {
                h.remove();
            }
            if let Some(hwnd) = session_window {
                let _ = WTSUnRegisterSessionNotification(hwnd);
                let _ = DestroyWindow(hwnd);
            }
        }
    }

    /// Watchdog step: compare hook activity with the input the OS reports
    /// and reinstall the hooks when they went blind.
    ///
    /// # Safety
    /// Must be called on the hook thread.
    unsafe fn check_hooks(&self, hooks: &mut Option<Hooks>) {
        if hooks.is_none() {
            return;
        }
        let Some(tick) = os_input_tick() else {
            return;
        };
        let mut action = WatchdogAction::Nothing;
        with_state(|st| {
            // While the workstation is locked the input belongs to the
            // secure desktop, which hooks never see; that is not blindness.
            if st.locked {
                return;
            }
            let now = st.clock.now();
            action = st.watchdog.on_timer(now, tick);
            if action == WatchdogAction::Blind {
                st.counters
                    .input_blind_episodes
                    .fetch_add(1, Ordering::Relaxed);
                let foreground_elevated = foreground_elevated();
                tracing::warn!(?foreground_elevated, "the OS reports user input that the hooks do not receive (an elevated window in the foreground, or the hooks were removed); reinstalling the hooks");
                st.emit_context(InputEvent {
                    t_hns: now,
                    kind: InputEventKind::InputBlind {
                        foreground_elevated,
                    },
                });
            }
        });
        if action == WatchdogAction::Nothing {
            return;
        }
        // Reinstalling repairs hooks that Windows removed. It cannot help
        // while an elevated window has the focus; input comes back by
        // itself when that window loses it.
        // SAFETY: on the hook thread, as the caller guarantees.
        match unsafe { Hooks::install() } {
            Ok(new) => {
                if let Some(old) = hooks.replace(new) {
                    old.remove();
                }
                tracing::debug!("input hooks reinstalled");
            }
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), "reinstalling the input hooks failed; keeping the existing ones")
            }
        }
    }
}

/// Ask the input thread to exit its message loop.
pub fn post_quit(thread_id: u32) {
    // SAFETY: plain Win32 call; failure means the thread already exited.
    let _ = unsafe { PostThreadMessageW(thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) };
}
