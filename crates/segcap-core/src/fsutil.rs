//! Small filesystem helpers shared by the segmenter, recovery and uploader.

use anyhow::Context;
use sha2::{Digest, Sha256};
use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::path::Path;

/// Lowercase hex SHA-256 of a whole file, streamed in 64 KiB chunks.
pub fn sha256_file(path: &Path) -> anyhow::Result<String> {
    let mut f = File::open(path).with_context(|| format!("open {}", path.display()))?;
    sha256_reader(&mut f).with_context(|| format!("read {}", path.display()))
}

/// Lowercase hex SHA-256 of everything `r` yields from its current
/// position to the end, streamed in 64 KiB chunks. For callers that must
/// hash through a handle they already hold instead of reopening a path.
pub fn sha256_reader(r: &mut impl Read) -> std::io::Result<String> {
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = match r.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Make a directory entry change (create, rename, delete) durable.
///
/// On Unix a new file's name lives in its parent directory, which must be
/// fsynced separately from the file: this opens the directory and calls
/// `fsync`, and errors are returned.
///
/// On Windows the directory is opened with `FILE_FLAG_BACKUP_SEMANTICS`
/// (required to get a directory handle) and flushed with
/// `FlushFileBuffers`, which on NTFS commits the metadata log covering the
/// entry. This is best effort: some file systems and filters refuse a
/// write handle on a directory or the flush itself, and then the call
/// returns `Ok` without a guarantee beyond what NTFS metadata journaling
/// gives on its own (entries become durable at the next log flush, which
/// a later `sync_data` on any file of the volume also forces).
pub fn sync_dir(dir: &Path) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        let d = File::open(dir).with_context(|| format!("open dir {}", dir.display()))?;
        d.sync_all()
            .with_context(|| format!("fsync dir {}", dir.display()))?;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        let opened = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(dir);
        match opened {
            Ok(d) => {
                if let Err(e) = d.sync_all() {
                    tracing::debug!(dir = %dir.display(), error = %e, "directory flush refused");
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                return Err(e).with_context(|| format!("open dir {}", dir.display()));
            }
            Err(e) => {
                tracing::debug!(dir = %dir.display(), error = %e, "directory open for flush refused");
            }
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = dir;
    }
    Ok(())
}

/// `create_dir_all`, then make every directory entry it created durable
/// (each new directory and the parent that names it) with [`sync_dir`].
pub fn create_dir_all_durable(dir: &Path) -> anyhow::Result<()> {
    let missing: Vec<&Path> = dir.ancestors().take_while(|a| !a.exists()).collect();
    std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    sync_dir(dir)?;
    for d in missing {
        if let Some(parent) = d.parent().filter(|p| !p.as_os_str().is_empty()) {
            sync_dir(parent)?;
        }
    }
    Ok(())
}

/// Delete a file, treating "already gone" as success (keeps recovery idempotent).
pub fn remove_file_if_exists(path: &Path) -> anyhow::Result<bool> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).with_context(|| format!("remove {}", path.display())),
    }
}

/// What a "not found" on a recorded file means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Absence {
    /// The file is gone for good: its directory is there without it, or
    /// the directory itself was deleted from a recordings root that is
    /// there.
    Gone,
    /// The storage may only be away for now, or the file is back.
    Unsure,
}

/// `Some(true)`: there. `Some(false)`: certainly not. `None`: cannot tell.
fn present(path: &Path) -> Option<bool> {
    path.try_exists().ok()
}

/// Decide what a missing recorded file means. `root` is the recordings
/// root (every recorded path is below it) and `marker` a file known to
/// live in it (the journal): while the marker can be seen, the root's
/// volume is there.
///
/// The order matters, because a volume can go away or come back between
/// two looks: the file is looked at first and the directory last, and
/// each is looked at again after the other, so no single change in
/// between can produce [`Absence::Gone`].
pub fn classify_absence(path: &Path, root: &Path, marker: &Path) -> Absence {
    if present(path) != Some(false) {
        return Absence::Unsure; // back, or cannot tell
    }
    let Some(dir) = path.parent() else {
        return Absence::Unsure;
    };
    match present(dir) {
        Some(true) => {
            if present(path) == Some(false) && present(dir) == Some(true) {
                Absence::Gone
            } else {
                Absence::Unsure
            }
        }
        // The session directory is not there. That is a verdict only if
        // it was deleted from a recordings root that is there, as
        // opposed to being on storage that is away.
        Some(false) => {
            if dir == root || !dir.starts_with(root) || present(marker) != Some(true) {
                return Absence::Unsure;
            }
            // Walk up to the nearest path that still has a directory
            // entry. If that entry resolves, everything below it was
            // deleted. If it does not (a link, junction or mount point
            // whose target cannot be reached), the storage is away.
            let mut at = dir;
            loop {
                match std::fs::symlink_metadata(at) {
                    Ok(_) if present(at) == Some(true) => break,
                    Ok(_) => return Absence::Unsure,
                    Err(e) if e.kind() == ErrorKind::NotFound => {}
                    Err(_) => return Absence::Unsure,
                }
                match at.parent() {
                    Some(up) if at != root && up.starts_with(root) => at = up,
                    _ => return Absence::Unsure,
                }
            }
            if present(dir) == Some(false) && present(marker) == Some(true) {
                Absence::Gone
            } else {
                Absence::Unsure
            }
        }
        None => Absence::Unsure,
    }
}

/// Truncate a JSON Lines file after its last newline, dropping a partial
/// final line left by a crash, and fsync it (always, even if nothing
/// was cut). Returns the bytes dropped.
/// A missing file is left missing and reports 0.
pub fn truncate_to_last_line(path: &Path) -> anyhow::Result<u64> {
    let mut f = match OpenOptions::new().read(true).write(true).open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e).with_context(|| format!("open {}", path.display())),
    };
    let len = f.metadata()?.len();
    // Scan backwards in chunks for the last '\n'.
    let mut end = len;
    let mut keep = 0u64;
    let mut buf = vec![0u8; 8192];
    'outer: while end > 0 {
        let start = end.saturating_sub(buf.len() as u64);
        let chunk = &mut buf[..(end - start) as usize];
        f.seek(SeekFrom::Start(start))?;
        f.read_exact(chunk)?;
        for (i, &b) in chunk.iter().enumerate().rev() {
            if b == b'\n' {
                keep = start + i as u64 + 1;
                break 'outer;
            }
        }
        end = start;
    }
    if keep < len {
        f.set_len(keep)
            .with_context(|| format!("truncate {}", path.display()))?;
    }
    // Always fsync: the caller is about to declare this file sealed, and
    // its bytes may so far only be in the page cache.
    f.sync_all()
        .with_context(|| format!("fsync {}", path.display()))?;
    Ok(len - keep)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncates_partial_line() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("e.jsonl");
        std::fs::write(&p, b"{\"a\":1}\n{\"b\":2}\n{\"c\"").unwrap();
        assert_eq!(truncate_to_last_line(&p).unwrap(), 4);
        assert_eq!(std::fs::read(&p).unwrap(), b"{\"a\":1}\n{\"b\":2}\n");
        assert_eq!(truncate_to_last_line(&p).unwrap(), 0);
        std::fs::write(&p, b"partial").unwrap();
        assert_eq!(truncate_to_last_line(&p).unwrap(), 7);
        assert_eq!(std::fs::read(&p).unwrap(), b"");
        assert_eq!(
            truncate_to_last_line(&dir.path().join("missing")).unwrap(),
            0
        );
    }

    #[test]
    fn sha256_known_value() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("x");
        std::fs::write(&p, b"abc").unwrap();
        assert_eq!(
            sha256_file(&p).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn create_dir_all_durable_creates_nested_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let deep = dir.path().join("a").join("b").join("c");
        create_dir_all_durable(&deep).unwrap();
        assert!(deep.is_dir());
        // Existing directories are fine too.
        create_dir_all_durable(&deep).unwrap();
    }
}
