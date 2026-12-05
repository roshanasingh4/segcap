//! Which server a data folder belongs to.
//!
//! Everything recorded into a data folder is uploaded to one server, and a
//! device token is for one server. So that recordings made for one server
//! can never be uploaded to another, each data folder carries a small marker
//! file naming the server origin it is bound to. The marker is written the
//! first time an uploader starts on the folder (an unbound folder binds on
//! the first enrollment) and never names a different server afterwards (it is
//! only taken back when the enrollment that wrote it could not be saved). The
//! engine reads the marker, not the settings file, to decide whether a folder
//! may be used with a server: the settings file can be lost, repaired or
//! edited by hand.

use crate::store::write_atomic;
use std::path::Path;

/// The marker's name inside a data folder.
pub const BINDING_FILE: &str = "server-binding.json";

#[derive(serde::Serialize, serde::Deserialize)]
struct BindingFile {
    /// Server origin, as `normalize_server_url` writes it.
    server: String,
}

/// The server origin `data_dir` is bound to; `Ok(None)` for a folder that is
/// not bound yet (or does not exist yet). An unreadable marker is an error:
/// the folder belongs to a server that cannot be told, so it must not be
/// used with any.
pub fn read(data_dir: &Path) -> Result<Option<String>, String> {
    let path = data_dir.join(BINDING_FILE);
    let unreadable = |why: String| {
        format!(
            "The server marker {} cannot be read ({why}), so segcap cannot tell which server the recordings in that folder belong to.",
            path.display()
        )
    };
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        // The folder name is taken by a file, or a parent is one: nothing
        // is bound there.
        Err(e) if e.kind() == std::io::ErrorKind::NotADirectory => return Ok(None),
        Err(e) => return Err(unreadable(e.to_string())),
    };
    let file: BindingFile =
        serde_json::from_slice(&bytes).map_err(|e| unreadable(e.to_string()))?;
    let server = file.server.trim();
    if server.is_empty() {
        return Err(unreadable("it names no server".into()));
    }
    Ok(Some(server.to_string()))
}

/// Binds `data_dir` to `server`. A folder already bound to `server` is left
/// as it is; one bound to a different server is refused, never rebound.
pub fn bind(data_dir: &Path, server: &str) -> Result<(), String> {
    match read(data_dir)? {
        Some(bound) if bound == server => Ok(()),
        Some(bound) => Err(format!(
            "The data folder {} holds recordings for {bound} and cannot be used for {server}.",
            data_dir.display()
        )),
        None => {
            let json = serde_json::to_vec_pretty(&BindingFile {
                server: server.to_string(),
            })
            .map_err(|e| e.to_string())?;
            write_atomic(&data_dir.join(BINDING_FILE), &json, false).map_err(|e| {
                format!(
                    "The data folder {} could not be marked as belonging to {server}: {e:#}.",
                    data_dir.display()
                )
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_binds_once_and_is_never_rebound() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("data");
        // Not there yet: not bound.
        assert_eq!(read(&folder), Ok(None));
        bind(&folder, "https://a.example").unwrap();
        assert_eq!(read(&folder), Ok(Some("https://a.example".into())));
        // The same server again is fine; another one is refused.
        bind(&folder, "https://a.example").unwrap();
        let refused = bind(&folder, "https://b.example").unwrap_err();
        assert!(refused.contains("holds recordings for https://a.example"));
        assert_eq!(read(&folder), Ok(Some("https://a.example".into())));
    }

    #[test]
    fn an_unreadable_marker_is_not_an_unbound_folder() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(BINDING_FILE), b"{ not json").unwrap();
        assert!(read(dir.path()).unwrap_err().contains("cannot be read"));
        assert!(bind(dir.path(), "https://a.example").is_err());
        std::fs::write(dir.path().join(BINDING_FILE), br#"{"server":" "}"#).unwrap();
        assert!(read(dir.path()).is_err());
    }
}
