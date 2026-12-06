//! Free space on the volume that holds the data folder.

use std::io;
use std::path::{Path, PathBuf};

/// The closest existing directory at or above `path`. The data folder may
/// not exist yet (it is created by the first recording); the volume it
/// will be on is the one of its nearest existing ancestor.
pub fn nearest_existing(path: &Path) -> Option<PathBuf> {
    path.ancestors()
        .find(|p| !p.as_os_str().is_empty() && p.is_dir())
        .map(Path::to_path_buf)
}

/// Bytes the current user may still write to the volume that holds `dir`
/// (a quota counts). An error when the platform or the volume does not
/// say; callers treat that as "unknown", not as "full".
pub fn free_space(dir: &Path) -> io::Result<u64> {
    let dir = nearest_existing(dir).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("no existing folder at or above {}", dir.display()),
        )
    })?;
    imp::free_space(&dir)
}

#[cfg(windows)]
mod imp {
    use std::io;
    use std::path::Path;
    use windows::core::HSTRING;
    use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    pub fn free_space(dir: &Path) -> io::Result<u64> {
        let wide = HSTRING::from(dir.as_os_str());
        let mut free_to_caller = 0u64;
        // SAFETY: `wide` is a NUL terminated string that outlives the call
        // and `free_to_caller` is a valid out pointer; the other two out
        // parameters are optional.
        unsafe { GetDiskFreeSpaceExW(&wide, Some(&mut free_to_caller), None, None) }
            .map_err(|e| io::Error::other(format!("GetDiskFreeSpaceExW failed: {e}")))?;
        Ok(free_to_caller)
    }
}

#[cfg(unix)]
mod imp {
    use std::ffi::CString;
    use std::io;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    pub fn free_space(dir: &Path) -> io::Result<u64> {
        let path = CString::new(dir.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
        // SAFETY: `statvfs` only writes into the zeroed struct it is given
        // and reads the NUL terminated path.
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(path.as_ptr(), &mut stat) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // Blocks available to an unprivileged user, in fragment units.
        Ok((stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64))
    }
}

#[cfg(not(any(windows, unix)))]
mod imp {
    pub fn free_space(_dir: &std::path::Path) -> std::io::Result<u64> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "free space is not reported on this platform",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_volume_of_a_folder_that_does_not_exist_yet_is_its_ancestors() {
        let dir = std::env::temp_dir();
        let deep = dir.join("segcap-not-there").join("deeper");
        assert_eq!(nearest_existing(&deep).as_deref(), Some(dir.as_path()));
        assert_eq!(nearest_existing(&dir).as_deref(), Some(dir.as_path()));
        assert_eq!(nearest_existing(Path::new("")), None);
    }

    #[cfg(any(windows, unix))]
    #[test]
    fn free_space_is_reported_for_a_folder_that_is_about_to_be_created() {
        let deep = std::env::temp_dir().join("segcap-not-there").join("deeper");
        let free = free_space(&deep).expect("the temp volume reports free space");
        let at_root = free_space(&std::env::temp_dir()).unwrap();
        // The same volume: both readings are of one number that only
        // other processes move.
        assert!(free > 0 && at_root > 0);
    }
}
