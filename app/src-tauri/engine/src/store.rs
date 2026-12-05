//! What the real engine keeps on disk outside the data directory: the
//! settings file, the (non-secret) enrollment record, and the device token.
//!
//! The settings and enrollment files live in the config directory and are
//! replaced atomically (temp file, fsync, rename), so a crash mid-save leaves
//! the previous file. The device token never goes into either file: it is
//! kept by a [`TokenStore`].

use crate::engine::{default_data_dir, Enrollment, Settings};
use anyhow::Context;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub const SETTINGS_FILE: &str = "settings.json";
pub const ENROLLMENT_FILE: &str = "enrollment.json";

/// Where settings live: `%APPDATA%\segcap` on Windows, the XDG config
/// directory elsewhere. It is not inside the data directory because the data
/// directory is itself a setting.
pub fn default_config_dir() -> PathBuf {
    let var = |k: &str| {
        std::env::var_os(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    if let Some(p) = var("APPDATA").or_else(|| var("XDG_CONFIG_HOME")) {
        return p.join("segcap");
    }
    if let Some(home) = var("HOME") {
        return home.join(".config").join("segcap");
    }
    default_data_dir().join("config")
}

/// Replace `path` with `bytes`: write a temp file next to it, fsync, rename.
/// With `private`, the file is created readable by its owner only (0600 on
/// Unix; on Windows the user profile's ACL already limits it).
pub fn write_atomic(path: &Path, bytes: &[u8], private: bool) -> anyhow::Result<()> {
    let dir = path.parent().context("path has no parent directory")?;
    std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    let name = path
        .file_name()
        .context("path has no file name")?
        .to_string_lossy();
    // Unique per call: two saves of the same file never share a temp file.
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let tmp = dir.join(format!(
        ".{name}.{}.{}.tmp",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    if private {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    #[cfg(not(unix))]
    let _ = private;
    let result = (|| {
        let mut f = opts
            .open(&tmp)
            .with_context(|| format!("create {}", tmp.display()))?;
        #[cfg(unix)]
        if private {
            // `mode` only applies when the file is created; a leftover temp
            // file from a crashed save keeps its old mode otherwise.
            use std::os::unix::fs::PermissionsExt;
            f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, path).with_context(|| format!("replace {}", path.display()))
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Settings from `<config_dir>/settings.json`. A missing file gives the
/// defaults; so does an unreadable one, with the reason returned so the
/// caller can show it (the broken file is left in place until the next save).
pub fn load_settings(config_dir: &Path) -> (Settings, Option<String>) {
    let path = config_dir.join(SETTINGS_FILE);
    match std::fs::read(&path) {
        Ok(bytes) => match serde_json::from_slice::<Settings>(&bytes) {
            Ok(s) => (s, None),
            Err(e) => (
                Settings::default(),
                Some(format!(
                    "The settings file {} could not be read ({e}); using defaults.",
                    path.display()
                )),
            ),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (Settings::default(), None),
        Err(e) => (
            Settings::default(),
            Some(format!(
                "The settings file {} could not be opened ({e}); using defaults.",
                path.display()
            )),
        ),
    }
}

pub fn save_settings(config_dir: &Path, settings: &Settings) -> anyhow::Result<()> {
    let json = serde_json::to_vec_pretty(settings)?;
    write_atomic(&config_dir.join(SETTINGS_FILE), &json, false)
}

/// Who this device is on the server. No secret in here.
pub fn load_enrollment(config_dir: &Path) -> Option<Enrollment> {
    let bytes = std::fs::read(config_dir.join(ENROLLMENT_FILE)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

pub fn save_enrollment(config_dir: &Path, enrollment: &Enrollment) -> anyhow::Result<()> {
    let json = serde_json::to_vec_pretty(enrollment)?;
    write_atomic(&config_dir.join(ENROLLMENT_FILE), &json, false)
}

/// Keeps the device token, keyed by the server origin it belongs to.
pub trait TokenStore: Send + Sync + 'static {
    fn get(&self, server_url: &str) -> anyhow::Result<Option<String>>;
    fn set(&self, server_url: &str, token: &str) -> anyhow::Result<()>;
    /// Forgets the token for `server_url`. Not having one is not an error.
    fn remove(&self, server_url: &str) -> anyhow::Result<()>;
}

/// Windows Credential Manager, through the `keyring` crate. The credential
/// is a generic one, visible to the signed-in Windows user only. `keyring`
/// builds its target name as `<user>.<service>`, so Credential Manager
/// lists it as `<server origin>.segcap device token`.
#[cfg(windows)]
pub struct KeyringTokenStore;

#[cfg(windows)]
impl KeyringTokenStore {
    const SERVICE: &'static str = "segcap device token";

    fn entry(server_url: &str) -> anyhow::Result<keyring::Entry> {
        keyring::Entry::new(Self::SERVICE, server_url)
            .map_err(|e| anyhow::anyhow!("open the Windows credential store: {e}"))
    }
}

#[cfg(windows)]
impl TokenStore for KeyringTokenStore {
    fn get(&self, server_url: &str) -> anyhow::Result<Option<String>> {
        match Self::entry(server_url)?.get_password() {
            Ok(token) => Ok(Some(token)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(anyhow::anyhow!(
                "read the device token from the Windows credential store: {e}"
            )),
        }
    }

    fn set(&self, server_url: &str, token: &str) -> anyhow::Result<()> {
        Self::entry(server_url)?.set_password(token).map_err(|e| {
            anyhow::anyhow!("save the device token in the Windows credential store: {e}")
        })
    }

    fn remove(&self, server_url: &str) -> anyhow::Result<()> {
        match Self::entry(server_url)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(anyhow::anyhow!(
                "remove the device token from the Windows credential store: {e}"
            )),
        }
    }
}

/// Token in a file readable by its owner only (0600). This is the fallback
/// for platforms other than Windows, where segcap only runs for development
/// and CI; release builds on Windows use [`KeyringTokenStore`]. The file
/// holds one JSON object: `{ "server_url": ..., "token": ... }`.
pub struct FileTokenStore {
    path: PathBuf,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct TokenFile {
    server_url: String,
    token: String,
}

impl FileTokenStore {
    pub const FILE: &'static str = "device-token.json";

    pub fn new(config_dir: &Path) -> Self {
        Self {
            path: config_dir.join(Self::FILE),
        }
    }
}

impl TokenStore for FileTokenStore {
    fn get(&self, server_url: &str) -> anyhow::Result<Option<String>> {
        let bytes = match std::fs::read(&self.path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).with_context(|| format!("read {}", self.path.display())),
        };
        let file: TokenFile = serde_json::from_slice(&bytes)
            .with_context(|| format!("parse {}", self.path.display()))?;
        Ok((file.server_url == server_url).then_some(file.token))
    }

    fn set(&self, server_url: &str, token: &str) -> anyhow::Result<()> {
        let json = serde_json::to_vec(&TokenFile {
            server_url: server_url.into(),
            token: token.into(),
        })?;
        write_atomic(&self.path, &json, true)
    }

    fn remove(&self, server_url: &str) -> anyhow::Result<()> {
        // The file holds one token: only the named server's is removed.
        if self.get(server_url)?.is_none() {
            return Ok(());
        }
        match std::fs::remove_file(&self.path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e).with_context(|| format!("remove {}", self.path.display())),
        }
    }
}

/// The token store for this platform.
pub fn default_token_store(config_dir: &Path) -> Box<dyn TokenStore> {
    #[cfg(windows)]
    {
        let _ = config_dir;
        Box::new(KeyringTokenStore)
    }
    #[cfg(not(windows))]
    {
        Box::new(FileTokenStore::new(config_dir))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_round_trip_and_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let (loaded, warn) = load_settings(dir.path());
        assert!(warn.is_none());
        assert_eq!(loaded.segment_seconds, 4);

        let s = Settings {
            fps: 60,
            audio: false,
            bitrate_kbps: Some(8000),
            segment_seconds: 6,
            pause_hotkey: "Ctrl+Alt+P".into(),
            ..Settings::default()
        };
        save_settings(dir.path(), &s).unwrap();
        let (loaded, warn) = load_settings(dir.path());
        assert!(warn.is_none());
        assert_eq!(
            serde_json::to_value(&loaded).unwrap(),
            serde_json::to_value(&s).unwrap()
        );
        // No temp file is left behind.
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(names, [SETTINGS_FILE]);
    }

    #[test]
    fn older_settings_files_get_defaults_for_new_fields() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(SETTINGS_FILE),
            br#"{"fps":24,"audio":false}"#,
        )
        .unwrap();
        let (s, warn) = load_settings(dir.path());
        assert!(warn.is_none());
        assert_eq!((s.fps, s.audio, s.segment_seconds), (24, false, 4));
        assert_eq!(s.bitrate_kbps, None);
    }

    #[test]
    fn broken_settings_file_falls_back_with_a_reason() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(SETTINGS_FILE), b"{ not json").unwrap();
        let (s, warn) = load_settings(dir.path());
        assert_eq!(s.fps, Settings::default().fps);
        assert!(warn.unwrap().contains("could not be read"));
    }

    #[test]
    fn file_token_store_is_private_and_keyed_by_server() {
        let dir = tempfile::tempdir().unwrap();
        let store = FileTokenStore::new(dir.path());
        assert_eq!(store.get("https://a.example").unwrap(), None);
        store.set("https://a.example", "sct_secret").unwrap();
        assert_eq!(
            store.get("https://a.example").unwrap().as_deref(),
            Some("sct_secret")
        );
        // A token issued by one server is never offered to another.
        assert_eq!(store.get("https://b.example").unwrap(), None);
        // Removing another server's token leaves this one alone.
        store.remove("https://b.example").unwrap();
        assert!(store.get("https://a.example").unwrap().is_some());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.path().join(FileTokenStore::FILE))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        store.remove("https://a.example").unwrap();
        assert_eq!(store.get("https://a.example").unwrap(), None);
        store.remove("https://a.example").unwrap();
    }
}
