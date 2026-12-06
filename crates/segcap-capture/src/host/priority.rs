//! Keeping background work out of the way of the edit.
//!
//! Uploading and hashing are not urgent; the editing application and the
//! recorder's own capture threads are. Two knobs, both per object and
//! both undone when the object goes away:
//!
//! - [`lower_current_thread`] puts the calling thread at
//!   `THREAD_PRIORITY_BELOW_NORMAL`: it runs when nothing at normal
//!   priority wants the CPU; [`restore_current_thread`] puts it back.
//!   Only for threads that never hold the journal's lock: a low thread
//!   that holds it while the CPU is busy would keep the recorder waiting
//!   on the journal (priority inversion).
//! - [`low_io_priority`] marks one open file so that reads through that
//!   handle queue behind normal disk I/O (`IoPriorityHintLow`). It is set
//!   on the handle, not the thread, so a thread that also writes the
//!   journal does not slow the journal down.
//!
//! The thread-wide background mode (`THREAD_MODE_BACKGROUND_BEGIN`) is
//! deliberately not used: it would also lower the I/O priority of journal
//! writes made on the same thread, and the recorder waits on the journal.
//!
//! On other platforms both calls do nothing and return false.

/// Lowers the CPU priority of the calling thread one step. Returns
/// whether it was done.
pub fn lower_current_thread() -> bool {
    imp::lower_current_thread()
}

/// Puts the calling thread back at normal CPU priority. Returns whether
/// it was done.
pub fn restore_current_thread() -> bool {
    imp::restore_current_thread()
}

/// Makes reads through `file` low priority disk I/O. Returns whether it
/// was done; a file system that does not support the hint (some network
/// shares) is read at normal priority.
pub fn low_io_priority(file: &std::fs::File) -> bool {
    imp::low_io_priority(file)
}

#[cfg(windows)]
mod imp {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{
        FileIoPriorityHintInfo, IoPriorityHintLow, SetFileInformationByHandle,
        FILE_IO_PRIORITY_HINT_INFO,
    };
    use windows::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL, THREAD_PRIORITY_NORMAL,
    };

    pub fn lower_current_thread() -> bool {
        // SAFETY: the pseudo handle of the calling thread is always valid.
        unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL).is_ok() }
    }

    pub fn restore_current_thread() -> bool {
        // SAFETY: as above.
        unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_NORMAL).is_ok() }
    }

    pub fn low_io_priority(file: &std::fs::File) -> bool {
        let hint = FILE_IO_PRIORITY_HINT_INFO {
            PriorityHint: IoPriorityHintLow,
        };
        // SAFETY: the handle is open for the life of `file`; `hint` is a
        // valid structure of the size given.
        unsafe {
            SetFileInformationByHandle(
                HANDLE(file.as_raw_handle()),
                FileIoPriorityHintInfo,
                std::ptr::from_ref(&hint).cast(),
                std::mem::size_of::<FILE_IO_PRIORITY_HINT_INFO>() as u32,
            )
            .is_ok()
        }
    }
}

#[cfg(not(windows))]
mod imp {
    pub fn lower_current_thread() -> bool {
        false
    }

    pub fn restore_current_thread() -> bool {
        false
    }

    pub fn low_io_priority(_file: &std::fs::File) -> bool {
        false
    }
}

#[cfg(all(test, not(windows)))]
mod tests {
    use super::*;

    #[test]
    fn other_platforms_change_nothing() {
        assert!(!lower_current_thread());
        assert!(!restore_current_thread());
        // Any file that can be opened will do: this test binary.
        let file = std::fs::File::open(std::env::current_exe().unwrap()).unwrap();
        assert!(!low_io_priority(&file));
    }
}
