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
//! app to close through the Restart Manager (`ENDSESSION_CLOSEAPP`).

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
pub trait SessionEndHandler: Send + 'static {
    /// Windows asks whether the session may end. Must return within the
    /// five seconds Windows allows, better well within.
    fn query(&mut self, block: &dyn ShutdownBlock);
    /// The answer to the question: `ending` when the session ends now,
    /// false when the end was called off. When this returns with
    /// `ending`, the process can be ended at any moment.
    fn end(&mut self, ending: bool, block: &dyn ShutdownBlock);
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

/// Starts watching for the end of the session. On other platforms the
/// handler is dropped and nothing is ever delivered.
pub fn watch(handler: Box<dyn SessionEndHandler>) -> std::io::Result<SessionEndWatch> {
    Ok(SessionEndWatch {
        _inner: imp::watch(handler)?,
    })
}

#[cfg(windows)]
mod imp {
    use super::{SessionEndHandler, ShutdownBlock};
    use std::cell::RefCell;
    use std::io;
    use std::sync::mpsc;
    use windows::core::{w, HSTRING};
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Shutdown::{ShutdownBlockReasonCreate, ShutdownBlockReasonDestroy};
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
        PostThreadMessageW, RegisterClassW, TranslateMessage, MSG, WINDOW_EX_STYLE, WM_ENDSESSION,
        WM_QUERYENDSESSION, WM_QUIT, WNDCLASSW, WS_OVERLAPPED,
    };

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
                with_handler(|h| h.query(&Block(hwnd)));
                // The session may end: whatever has to be saved is saved
                // by the time WM_ENDSESSION returns, or the shutdown
                // screen shows the reason.
                LRESULT(1)
            }
            WM_ENDSESSION => {
                let ending = wparam.0 != 0;
                with_handler(|h| h.end(ending, &Block(hwnd)));
                LRESULT(0)
            }
            // SAFETY: default handling for everything else.
            _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        }
    }

    fn with_handler(f: impl FnOnce(&mut dyn SessionEndHandler)) {
        // A panic must not unwind into the system's caller.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            HANDLER.with(|slot| {
                // Not re-entered: a handler that is already running (a
                // message sent while it waits) is left alone.
                if let Ok(mut slot) = slot.try_borrow_mut() {
                    if let Some(handler) = slot.as_mut() {
                        f(handler.as_mut());
                    }
                }
            });
        }));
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

    pub fn watch(handler: Box<dyn SessionEndHandler>) -> io::Result<Watch> {
        let (ready_tx, ready) = mpsc::channel::<Result<u32, String>>();
        let thread = std::thread::Builder::new()
            .name("segcap-session-end".into())
            .spawn(move || {
                HANDLER.with(|slot| *slot.borrow_mut() = Some(handler));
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
    use super::SessionEndHandler;

    pub struct Watch;

    pub fn watch(_handler: Box<dyn SessionEndHandler>) -> std::io::Result<Watch> {
        Ok(Watch)
    }
}
