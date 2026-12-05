//! Suspend and resume notifications.
//!
//! A recording cannot continue across a suspend: the session clock keeps
//! counting while nothing is captured, and devices come back in an unknown
//! state. On `PBT_APMSUSPEND` the session is stopped with
//! [`StopReason::Suspend`] (restartable) and the callback waits briefly for
//! the last segment to be sealed, so the file on disk is complete before the
//! machine sleeps. The caller starts a new session after resume.
//!
//! A suspend the callback did not announce is still caught afterwards: the
//! video loop compares the session clock with the unbiased interrupt time,
//! which stands still during sleep (see `stall`).
//!
//! The registration uses a callback (no window or message loop needed); the
//! system calls it on a thread of its own.

use crate::gate::{self, SinkMsg};
use crate::stats::Counters;
use crate::stop::StopReason;
use anyhow::{bail, Result};
use crossbeam_channel::Sender;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Power::{
    PowerRegisterSuspendResumeNotification, PowerUnregisterSuspendResumeNotification,
    DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS, HPOWERNOTIFY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DEVICE_NOTIFY_CALLBACK, PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND, PBT_APMSUSPEND,
};

/// How long the suspend callback waits for the last segment to be sealed.
/// The system allows a callback about two seconds.
const SEAL_WAIT: Duration = Duration::from_millis(1500);

struct Context {
    counters: Arc<Counters>,
    stop: Arc<AtomicBool>,
    tx: Sender<SinkMsg>,
}

/// Registration handle; unregisters on drop.
pub struct PowerWatch {
    handle: HPOWERNOTIFY,
    context: *mut Context,
}

// SAFETY: the handle is only used to unregister, and the context is only
// touched by the system callback (which borrows it immutably; its fields
// are `Sync`) and freed in `Drop` after unregistering.
unsafe impl Send for PowerWatch {}

unsafe extern "system" fn on_power(
    context: *const c_void,
    kind: u32,
    _setting: *const c_void,
) -> u32 {
    let _ = std::panic::catch_unwind(|| {
        if context.is_null() {
            return;
        }
        // SAFETY: `context` is the `Context` leaked in `register`, alive
        // until `Drop` has unregistered this callback.
        let ctx = unsafe { &*(context as *const Context) };
        match kind {
            PBT_APMSUSPEND => {
                ctx.counters.suspend_seen.store(true, Ordering::Relaxed);
                let first = ctx.counters.set_stop(
                    StopReason::Suspend,
                    "the system is suspending; the recording ends here".into(),
                );
                ctx.stop.store(true, Ordering::Release);
                if first {
                    tracing::warn!("system suspend: ending the session (restartable)");
                    gate::send_fatal(
                        &ctx.tx,
                        StopReason::Suspend,
                        "power",
                        "the system is suspending".into(),
                    );
                }
                let deadline = Instant::now() + SEAL_WAIT;
                while !ctx.counters.segmenter_done.load(Ordering::Acquire)
                    && Instant::now() < deadline
                {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
            PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND => {
                // A resume without a suspend notification (it can be missed)
                // still explains the clock step the video loop is about to
                // see. The loop consumes the flag on its next iteration
                // (`Counters::take_suspend_notice`), so it cannot explain
                // an unrelated step later in the session.
                ctx.counters.suspend_seen.store(true, Ordering::Relaxed);
                tracing::info!("system resumed from suspend");
            }
            _ => {}
        }
    });
    0
}

impl PowerWatch {
    pub fn register(
        counters: Arc<Counters>,
        stop: Arc<AtomicBool>,
        tx: Sender<SinkMsg>,
    ) -> Result<Self> {
        let context = Box::into_raw(Box::new(Context { counters, stop, tx }));
        let mut params = DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS {
            Callback: Some(on_power),
            Context: context as *mut c_void,
        };
        let mut handle: *mut c_void = std::ptr::null_mut();
        // SAFETY: with DEVICE_NOTIFY_CALLBACK the "recipient" is a pointer to
        // the subscribe parameters, which the system copies during the call;
        // `handle` is a valid out pointer.
        let status = unsafe {
            PowerRegisterSuspendResumeNotification(
                DEVICE_NOTIFY_CALLBACK,
                HANDLE(&mut params as *mut DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS as *mut c_void),
                &mut handle,
            )
        };
        if status.0 != 0 || handle.is_null() {
            // SAFETY: registration failed, so nothing else refers to it.
            drop(unsafe { Box::from_raw(context) });
            bail!(
                "PowerRegisterSuspendResumeNotification failed with Win32 error {}",
                status.0
            );
        }
        Ok(Self {
            handle: HPOWERNOTIFY(handle as isize),
            context,
        })
    }
}

impl Drop for PowerWatch {
    fn drop(&mut self) {
        // SAFETY: the handle came from a successful registration. After
        // unregistering returns no callback is running or will run, so the
        // context can be freed.
        unsafe {
            let _ = PowerUnregisterSuspendResumeNotification(self.handle);
            drop(Box::from_raw(self.context));
        }
    }
}
