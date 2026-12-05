//! HRESULT errors with the failing call and its parameters attached.
//!
//! Every Windows call in this crate goes through `.ctx(..)` / `.with_ctx(..)`
//! so a failure reads like
//! `ID3D11Device::CreateTexture2D(NV12 1920x1080, bind=RENDER_TARGET) failed: HRESULT 0x80070057 (The parameter is incorrect.)`
//! and the HRESULT stays machine-readable for recovery decisions
//! (device removed, access lost, ...).

use std::fmt;
use windows::Win32::Graphics::Dxgi::{DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET};
use windows_core::HRESULT;

#[derive(Debug, Clone)]
pub struct HrError {
    pub call: String,
    pub code: HRESULT,
    pub message: String,
}

impl fmt::Display for HrError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} failed: HRESULT {:#010X}",
            self.call, self.code.0 as u32
        )?;
        if !self.message.is_empty() {
            write!(f, " ({})", self.message)?;
        }
        Ok(())
    }
}

impl std::error::Error for HrError {}

pub fn hr_error(call: impl Into<String>, e: &windows_core::Error) -> anyhow::Error {
    anyhow::Error::new(HrError {
        call: call.into(),
        code: e.code(),
        message: e.message().trim().to_string(),
    })
}

pub trait HrExt<T> {
    /// Attach the failing call description.
    fn ctx(self, call: &str) -> anyhow::Result<T>;
    /// Attach a lazily formatted call description (for parameters).
    fn with_ctx<F: FnOnce() -> String>(self, f: F) -> anyhow::Result<T>;
}

impl<T> HrExt<T> for windows_core::Result<T> {
    fn ctx(self, call: &str) -> anyhow::Result<T> {
        self.map_err(|e| hr_error(call, &e))
    }
    fn with_ctx<F: FnOnce() -> String>(self, f: F) -> anyhow::Result<T> {
        self.map_err(|e| hr_error(f(), &e))
    }
}

/// The HRESULT anywhere in an error chain, if any.
pub fn hresult_of(e: &anyhow::Error) -> Option<HRESULT> {
    e.chain().find_map(|c| {
        c.downcast_ref::<HrError>()
            .map(|h| h.code)
            .or_else(|| c.downcast_ref::<windows_core::Error>().map(|w| w.code()))
    })
}

/// True if the error means the D3D device is gone (driver update, TDR,
/// adapter removed) and the whole GPU stack must be rebuilt.
pub fn is_device_lost(e: &anyhow::Error) -> bool {
    matches!(hresult_of(e), Some(c) if c == DXGI_ERROR_DEVICE_REMOVED || c == DXGI_ERROR_DEVICE_RESET)
}

/// Decode a fixed-size, NUL-terminated UTF-16 buffer.
pub fn wide_to_string(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

/// Initialise COM (multithreaded apartment) for the current thread and
/// uninitialise it when dropped.
pub struct ComGuard {
    owned: bool,
}

impl ComGuard {
    pub fn mta() -> anyhow::Result<Self> {
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
        // SAFETY: called once per thread; balanced by CoUninitialize in Drop
        // only when it succeeded (S_OK or S_FALSE).
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_err() {
            // RPC_E_CHANGED_MODE: thread already in an STA. COM still works
            // for our free-threaded objects, so continue without owning it.
            tracing::warn!(
                hresult = format_args!("{:#010X}", hr.0 as u32),
                "CoInitializeEx(MTA) failed; continuing with existing apartment"
            );
            return Ok(Self { owned: false });
        }
        Ok(Self { owned: true })
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.owned {
            // SAFETY: balances the successful CoInitializeEx on this thread.
            unsafe { windows::Win32::System::Com::CoUninitialize() };
        }
    }
}
