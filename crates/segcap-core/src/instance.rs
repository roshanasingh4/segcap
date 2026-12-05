//! Single-instance guard for a data directory.
//!
//! Two processes recording into (or recovering) the same data directory
//! would corrupt each other's view of the journal: recovery run by one
//! would salvage and tombstone segments the other is still writing. The
//! recorder and recovery take an [`InstanceLock`] first and refuse to run
//! when another process holds it.
//!
//! The lock is an exclusive OS file lock (`flock` on Unix, `LockFileEx`
//! on Windows) on `segcap.lock` in the data directory. The OS drops it
//! when the process exits for any reason, including a kill or crash, so a
//! stale lock file never blocks the next start. The file holds the owner's
//! process id for diagnostics only.

use anyhow::Context;
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// Name of the lock file inside the data directory.
pub const LOCK_FILE_NAME: &str = "segcap.lock";

/// Errors from [`InstanceLock::acquire`].
#[derive(Debug, thiserror::Error)]
pub enum InstanceLockError {
    /// Another process holds the lock. `owner` is the pid it recorded, if
    /// readable.
    #[error("another segcap process is using {dir} (pid {owner:?})")]
    Busy { dir: PathBuf, owner: Option<u32> },
    #[error(transparent)]
    Io(#[from] anyhow::Error),
}

/// Held for as long as this process owns the data directory; released on
/// drop or process exit.
#[derive(Debug)]
pub struct InstanceLock {
    _file: File,
    path: PathBuf,
}

impl InstanceLock {
    /// Take the lock for `data_dir`, creating the directory if needed.
    /// Never blocks: returns [`InstanceLockError::Busy`] when held.
    pub fn acquire(data_dir: &Path) -> Result<Self, InstanceLockError> {
        std::fs::create_dir_all(data_dir)
            .with_context(|| format!("create {}", data_dir.display()))?;
        let path = data_dir.join(LOCK_FILE_NAME);
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .with_context(|| format!("open {}", path.display()))?;
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                let mut s = String::new();
                let owner = file
                    .read_to_string(&mut s)
                    .ok()
                    .and_then(|_| s.trim().parse().ok());
                return Err(InstanceLockError::Busy {
                    dir: data_dir.to_path_buf(),
                    owner,
                });
            }
            Err(TryLockError::Error(e)) => {
                return Err(anyhow::Error::new(e)
                    .context(format!("lock {}", path.display()))
                    .into());
            }
        }
        // Diagnostics only: failures here do not give up the lock.
        let _ = file
            .set_len(0)
            .and_then(|()| file.seek(SeekFrom::Start(0)))
            .and_then(|_| writeln!(file, "{}", std::process::id()));
        Ok(Self { _file: file, path })
    }

    /// Path of the lock file.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn second_holder_is_refused_until_the_first_drops() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let first = InstanceLock::acquire(&data).unwrap();
        assert!(first.path().exists());
        match InstanceLock::acquire(&data) {
            Err(InstanceLockError::Busy { owner, .. }) => {
                // Windows locks the bytes too, so the pid is unreadable there.
                if cfg!(unix) {
                    assert_eq!(owner, Some(std::process::id()));
                }
            }
            other => panic!("expected Busy, got {other:?}"),
        }
        drop(first);
        let again = InstanceLock::acquire(&data).unwrap();
        drop(again);
        // A leftover lock file does not block.
        assert!(data.join(LOCK_FILE_NAME).exists());
        InstanceLock::acquire(&data).unwrap();
    }
}
