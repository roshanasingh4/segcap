//! The end of the Windows session: sign-out, restart, shutdown.
//!
//! Windows asks every top-level window first (`WM_QUERYENDSESSION`) and
//! then tells it (`WM_ENDSESSION`). A window has about five seconds to
//! answer each; after `WM_ENDSESSION` returns the process can be ended at
//! any moment. A program that needs longer can give a reason
//! (`ShutdownBlockReasonCreate`), which Windows shows on its "these apps
//! are preventing shutdown" screen until the reason is taken back; the
//! user can still force the shutdown from there.
//!
//! This module owns a hidden top-level window on a thread of its own and
//! hands both messages to a [`SessionEndHandler`]. What to do with them
//! (seal the recording, how long to wait, when to give a reason) is the
//! handler's business and lives with the engine, where it is tested
//! without Windows. The same messages arrive when an installer asks the
//! app to close through the Restart Manager (`ENDSESSION_CLOSEAPP`); the
//! handler is told, because then nobody ends the process for it.
//!
//! The handler also needs to act when no message arrives: to take a
//! reason back the moment its work is done (while a reason is held
//! Windows waits and sends nothing), and to give up waiting for an
//! answer that never comes. So every call returns how long the handler
//! wants to be left alone at most, and the window then calls
//! [`SessionEndHandler::tick`] on its own thread, from a timer. Other
//! threads ask for a tick at once through the [`SessionEndWaker`].

use std::sync::Arc;
use std::time::Duration;

/// The reason Windows shows while this program holds up the end of the
/// session. Calls on other platforms do nothing.
pub trait ShutdownBlock {
    /// Shows `reason` (at most 256 characters are shown) until
    /// [`Self::release`]. Calling it again replaces the text.
    fn hold(&self, reason: &str);
    /// Takes the reason back. Harmless when none is held.
    fn release(&self);
}

/// Receives the two messages, on the window's thread, one at a time.
///
/// Every method returns when it wants [`Self::tick`] called at the
/// latest: `Some(after)` arms a timer (replacing any earlier one), `None`
/// stops it.
pub trait SessionEndHandler: 'static {
    /// Windows asks whether the session may end. Must return within the
    /// five seconds Windows allows, better well within.
    fn query(&mut self, block: &dyn ShutdownBlock) -> Option<Duration>;
    /// The answer to the question: `ending` when the session ends now,
    /// false when the end was called off. When this returns with
    /// `ending`, the process can be ended at any moment. `close_app`:
    /// the message came from the Restart Manager on behalf of an
    /// installer, which expects this process to exit by itself.
    fn end(&mut self, ending: bool, close_app: bool, block: &dyn ShutdownBlock)
        -> Option<Duration>;
    /// The timer ran out, or a [`SessionEndWaker`] asked.
    fn tick(&mut self, block: &dyn ShutdownBlock) -> Option<Duration>;
}

/// Asks the window's thread to call [`SessionEndHandler::tick`] soon.
/// Can be used from any thread; does nothing once the window is gone,
/// and on other platforms.
#[derive(Clone)]
pub struct SessionEndWaker(Arc<dyn Fn() + Send + Sync>);

impl SessionEndWaker {
    pub fn new(wake: impl Fn() + Send + Sync + 'static) -> Self {
        Self(Arc::new(wake))
    }

    pub fn wake(&self) {
        (self.0)()
    }
}

/// Keeps the watch alive; dropping it ends the window and its thread.
pub struct SessionEndWatch {
    /// Held for its `Drop`.
    _inner: imp::Watch,
}

// The app keeps the watch in shared state.
const _: fn() = || {
    fn sendable<T: Send>() {}
    sendable::<SessionEndWatch>();
};

/// Starts watching for the end of the session. `make` builds the
/// handler on the window's thread, with the waker for its window. On
/// other platforms `make` is never called and nothing is ever delivered.
pub fn watch(
    make: impl FnOnce(SessionEndWaker) -> Box<dyn SessionEndHandler> + Send + 'static,
) -> std::io::Result<SessionEndWatch> {
    Ok(SessionEndWatch {
        _inner: imp::watch(Box::new(make))?,
    })
}

type MakeHandler = Box<dyn FnOnce(SessionEndWaker) -> Box<dyn SessionEndHandler> + Send>;

#[cfg(windows)]
mod imp {
    use super::{MakeHandler, SessionEndHandler, SessionEndWaker, ShutdownBlock};
    use std::cell::RefCell;
    use std::io;
    use std::sync::mpsc;
    use std::time::Duration;
    use windows::core::{w, HSTRING};
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Shutdown::{ShutdownBlockReasonCreate, ShutdownBlockReasonDestroy};
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, KillTimer,
        PostMessageW, PostThreadMessageW, RegisterClassW, SetTimer, TranslateMessage, MSG,
        WINDOW_EX_STYLE, WM_APP, WM_ENDSESSION, WM_QUERYENDSESSION, WM_QUIT, WM_TIMER, WNDCLASSW,
        WS_OVERLAPPED,
    };

    /// Posted by a [`SessionEndWaker`]: tick now.
    const WM_WAKE: u32 = WM_APP + 1;
    /// The one timer of the window.
    const TICK_TIMER: usize = 1;
    /// `lParam` bit of both messages when the Restart Manager sends them.
    const ENDSESSION_CLOSEAPP: isize = 0x1;

    thread_local! {
        /// The handler of the window this thread owns.
        static HANDLER: RefCell<Option<Box<dyn SessionEndHandler>>> = const { RefCell::new(None) };
    }

    struct Block(HWND);

    impl ShutdownBlock for Block {
        fn hold(&self, reason: &str) {
            let reason = HSTRING::from(reason);
            // SAFETY: called on the thread that owns the window, as the
            // API requires; the string outlives the call.
            if let Err(e) = unsafe { ShutdownBlockReasonCreate(self.0, &reason) } {
                tracing::warn!(error = %e, "ShutdownBlockReasonCreate failed");
            }
        }

        fn release(&self) {
            // SAFETY: as above. Fails harmlessly when no reason is held.
            let _ = unsafe { ShutdownBlockReasonDestroy(self.0) };
        }
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_QUERYENDSESSION => {
                arm(hwnd, with_handler(|h| h.query(&Block(hwnd))));
                // The session may end: whatever has to be saved is saved
                // by the time WM_ENDSESSION returns, or the shutdown
                // screen shows the reason.
                LRESULT(1)
            }
            WM_ENDSESSION => {
                let ending = wparam.0 != 0;
                let close_app = lparam.0 & ENDSESSION_CLOSEAPP != 0;
                arm(
                    hwnd,
                    with_handler(|h| h.end(ending, close_app, &Block(hwnd))),
                );
                LRESULT(0)
            }
            WM_WAKE => {
                arm(hwnd, with_handler(|h| h.tick(&Block(hwnd))));
                LRESULT(0)
            }
            WM_TIMER if wparam.0 == TICK_TIMER => {
                arm(hwnd, with_handler(|h| h.tick(&Block(hwnd))));
                LRESULT(0)
            }
            // SAFETY: default handling for everything else.
            _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        }
    }

    /// Runs `f` on the handler. `None` when it did not run: the timer is
    /// then left as it is.
    fn with_handler(
        f: impl FnOnce(&mut dyn SessionEndHandler) -> Option<Duration>,
    ) -> Option<Option<Duration>> {
        // A panic must not unwind into the system's caller.
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            HANDLER.with(|slot| {
                // Not re-entered: a handler that is already running (a
                // message sent while it waits) is left alone.
                let mut slot = slot.try_borrow_mut().ok()?;
                let handler = slot.as_mut()?;
                Some(f(handler.as_mut()))
            })
        }))
        .ok()
        .flatten()
    }

    /// Sets the timer to what the handler asked for.
    fn arm(hwnd: HWND, next: Option<Option<Duration>>) {
        match next {
            None => {}
            Some(Some(after)) => {
                let ms = u32::try_from(after.as_millis()).unwrap_or(u32::MAX).max(10);
                // SAFETY: a timer on the window this thread owns; setting
                // it again replaces the earlier one.
                let _ = unsafe { SetTimer(Some(hwnd), TICK_TIMER, ms, None) };
            }
            Some(None) => {
                // SAFETY: as above. Fails harmlessly when no timer runs.
                let _ = unsafe { KillTimer(Some(hwnd), TICK_TIMER) };
            }
        }
    }

    pub struct Watch {
        thread_id: u32,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl Drop for Watch {
        fn drop(&mut self) {
            // SAFETY: posting to a thread id; fails harmlessly when the
            // thread is gone.
            let _ = unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) };
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    pub fn watch(make: MakeHandler) -> io::Result<Watch> {
        let (ready_tx, ready) = mpsc::channel::<Result<u32, String>>();
        let thread = std::thread::Builder::new()
            .name("segcap-session-end".into())
            .spawn(move || {
                // SAFETY: plain Win32 calls on the thread that pumps the
                // window's messages; class name and procedure are 'static.
                unsafe {
                    let hwnd = match create_window() {
                        Ok(hwnd) => hwnd,
                        Err(e) => {
                            let _ = ready_tx.send(Err(e.to_string()));
                            return;
                        }
                    };
                    // The handle as a number: it crosses threads only to
                    // be posted to, which any thread may do.
                    let target = hwnd.0 as isize;
                    let waker = SessionEndWaker::new(move || {
                        // Posting to a window handle (covered by the
                        // block around this closure); fails harmlessly
                        // when the window is gone.
                        let _ = PostMessageW(
                            Some(HWND(target as *mut core::ffi::c_void)),
                            WM_WAKE,
                            WPARAM(0),
                            LPARAM(0),
                        );
                    });
                    HANDLER.with(|slot| *slot.borrow_mut() = Some(make(waker)));
                    let _ = ready_tx.send(Ok(GetCurrentThreadId()));
                    let mut msg = MSG::default();
                    while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                    let _ = DestroyWindow(hwnd);
                }
                HANDLER.with(|slot| *slot.borrow_mut() = None);
            })?;
        match ready.recv() {
            Ok(Ok(thread_id)) => Ok(Watch {
                thread_id,
                thread: Some(thread),
            }),
            Ok(Err(e)) => Err(io::Error::other(e)),
            Err(_) => Err(io::Error::other("the session watch thread ended early")),
        }
    }

    /// A top-level window that is never shown. It has to be top-level:
    /// a message-only window is not asked about the end of the session.
    unsafe fn create_window() -> windows::core::Result<HWND> {
        // SAFETY: see the caller.
        unsafe {
            let module = GetModuleHandleW(None)?;
            let class_name = w!("segcap.session-end");
            let class = WNDCLASSW {
                lpfnWndProc: Some(wnd_proc),
                hInstance: module.into(),
                lpszClassName: class_name,
                ..Default::default()
            };
            // Fails harmlessly when the class is registered already;
            // CreateWindowExW decides.
            let _ = RegisterClassW(&class);
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class_name,
                w!("segcap"),
                WS_OVERLAPPED,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(module.into()),
                None,
            )
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use super::MakeHandler;

    pub struct Watch;

    pub fn watch(_make: MakeHandler) -> std::io::Result<Watch> {
        Ok(Watch)
    }
}
