//! Single-instance guard per data directory.
//!
//! Two recorders on one data directory would both run crash recovery and
//! fight over the journal, so the CLI takes a named mutex
//! `Local\segcap-recorder-<hash of the data dir>` before recovery or
//! recording. The mutex is released by the OS when the process exits, even
//! on a crash, so a stale lock is impossible.

use anyhow::Result;
use std::path::Path;

/// 64-bit FNV-1a: stable across runs and platforms (unlike `DefaultHasher`).
pub fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Mutex name for a data directory. The path is canonicalised when possible
/// and compared case-insensitively (Windows paths are).
pub fn mutex_name(data_dir: &Path) -> String {
    let p = std::fs::canonicalize(data_dir).unwrap_or_else(|_| data_dir.to_path_buf());
    let key = p.to_string_lossy().to_lowercase();
    format!("Local\\segcap-recorder-{:016x}", fnv1a64(key.as_bytes()))
}

/// Held for the life of the process section that needs exclusivity.
pub struct InstanceGuard {
    #[cfg(windows)]
    handle: windows::Win32::Foundation::HANDLE,
    pub name: String,
}

impl InstanceGuard {
    /// Take the lock, or fail with a message naming the data directory.
    pub fn acquire(data_dir: &Path) -> Result<Self> {
        let name = mutex_name(data_dir);
        #[cfg(windows)]
        {
            use windows::core::HSTRING;
            use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS};
            use windows::Win32::System::Threading::CreateMutexW;
            // A named local so the wide string outlives the call.
            let wide_name = HSTRING::from(name.as_str());
            // SAFETY: plain Win32 call with a valid, NUL-terminated name; the
            // handle is closed in Drop.
            let created = unsafe { CreateMutexW(None, true, &wide_name) };
            // SAFETY: no preconditions. Read before anything else can run and
            // overwrite the thread's last-error value (error formatting
            // below, for one).
            let last_error = unsafe { GetLastError() };
            let handle = created.map_err(|e| {
                anyhow::anyhow!(
                    "CreateMutexW({name}) failed: HRESULT {:#010X} ({})",
                    e.code().0 as u32,
                    e.message()
                )
            })?;
            if last_error == ERROR_ALREADY_EXISTS {
                // SAFETY: we own this handle.
                let _ = unsafe { CloseHandle(handle) };
                anyhow::bail!(
                    "another segcap recorder is already running on data directory {} (mutex {name}); \
                     stop it first",
                    data_dir.display()
                );
            }
            Ok(Self { handle, name })
        }
        #[cfg(not(windows))]
        {
            // Recording is Windows-only; nothing to guard elsewhere.
            Ok(Self { name })
        }
    }
}

#[cfg(windows)]
impl Drop for InstanceGuard {
    fn drop(&mut self) {
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::System::Threading::ReleaseMutex;
        // SAFETY: we own the mutex (created with initial ownership) and its handle.
        unsafe {
            let _ = ReleaseMutex(self.handle);
            let _ = CloseHandle(self.handle);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fnv_reference_values() {
        assert_eq!(fnv1a64(b""), 0xcbf29ce484222325);
        assert_eq!(fnv1a64(b"a"), 0xaf63dc4c8601ec8c);
    }

    #[test]
    fn name_is_case_insensitive_and_stable() {
        let a = mutex_name(Path::new("C:\\Segcap\\Data-does-not-exist"));
        let b = mutex_name(Path::new("c:\\segcap\\data-DOES-not-exist"));
        assert_eq!(a, b);
        assert!(a.starts_with("Local\\segcap-recorder-"));
        assert_eq!(a.len(), "Local\\segcap-recorder-".len() + 16);
    }
}
