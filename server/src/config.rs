//! Server configuration, read from the environment (see `.env.example`).

use anyhow::{bail, Context};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

#[derive(Clone)]
pub struct Config {
    pub database_url: String,
    pub s3: S3Config,
    pub enroll_key: String,
    pub viewer_token: String,
    pub bind: SocketAddr,
    /// Base URL clients use to reach this server, e.g. `https://segcap.example.com`.
    /// Used for links in API responses. Optional.
    pub public_url: Option<String>,
    pub verify_workers: usize,
    pub presign_ttl: Duration,
    pub dashboard_dir: Option<PathBuf>,
}

#[derive(Clone)]
pub struct S3Config {
    /// Custom endpoint, e.g. `https://<account>.r2.cloudflarestorage.com`.
    /// `None` means AWS S3 proper.
    pub endpoint: Option<String>,
    pub bucket: String,
    pub access_key_id: String,
    pub secret_access_key: String,
    pub region: String,
    pub force_path_style: bool,
}

// Hand-written so secrets never end up in logs.
impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("database_url", &"<redacted>")
            .field("s3", &self.s3)
            .field("bind", &self.bind)
            .field("public_url", &self.public_url)
            .field("verify_workers", &self.verify_workers)
            .field("presign_ttl", &self.presign_ttl)
            .field("dashboard_dir", &self.dashboard_dir)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for S3Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("S3Config")
            .field("endpoint", &self.endpoint)
            .field("bucket", &self.bucket)
            .field("region", &self.region)
            .field("force_path_style", &self.force_path_style)
            .finish_non_exhaustive()
    }
}

/// Shortest token we accept for the enrollment key and viewer token.
const MIN_SECRET_LEN: usize = 16;

impl Config {
    pub fn from_env() -> anyhow::Result<Self> {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    /// Testable core of [`Config::from_env`].
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> anyhow::Result<Self> {
        let req = |k: &str| -> anyhow::Result<String> {
            match get(k) {
                Some(v) if !v.trim().is_empty() => Ok(v.trim().to_owned()),
                _ => bail!("missing required environment variable {k}"),
            }
        };
        let opt = |k: &str| {
            get(k)
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
        };

        let enroll_key = req("SEGCAP_ENROLL_KEY")?;
        let viewer_token = req("SEGCAP_VIEWER_TOKEN")?;
        for (name, v) in [
            ("SEGCAP_ENROLL_KEY", &enroll_key),
            ("SEGCAP_VIEWER_TOKEN", &viewer_token),
        ] {
            if v.len() < MIN_SECRET_LEN {
                bail!("{name} must be at least {MIN_SECRET_LEN} characters");
            }
        }
        if enroll_key == viewer_token {
            bail!("SEGCAP_ENROLL_KEY and SEGCAP_VIEWER_TOKEN must differ");
        }

        let bind = opt("SEGCAP_BIND")
            .unwrap_or_else(|| "0.0.0.0:8080".into())
            .parse()
            .context("SEGCAP_BIND must be host:port")?;
        let verify_workers = match opt("SEGCAP_VERIFY_WORKERS") {
            Some(v) => v
                .parse()
                .context("SEGCAP_VERIFY_WORKERS must be an integer")?,
            None => 2,
        };
        let presign_secs: u64 = match opt("SEGCAP_PRESIGN_SECS") {
            Some(v) => v
                .parse()
                .context("SEGCAP_PRESIGN_SECS must be an integer")?,
            None => 900,
        };
        // SigV4 presigned URLs are valid for at most 7 days.
        if !(1..=604_800).contains(&presign_secs) {
            bail!("SEGCAP_PRESIGN_SECS must be between 1 and 604800");
        }
        let force_path_style = match opt("S3_FORCE_PATH_STYLE").as_deref() {
            None => false,
            Some("1" | "true" | "TRUE" | "yes") => true,
            Some("0" | "false" | "FALSE" | "no") => false,
            Some(other) => bail!("S3_FORCE_PATH_STYLE must be true or false, got {other:?}"),
        };

        Ok(Self {
            database_url: req("DATABASE_URL")?,
            s3: S3Config {
                endpoint: opt("S3_ENDPOINT"),
                bucket: req("S3_BUCKET")?,
                access_key_id: req("S3_ACCESS_KEY_ID")?,
                secret_access_key: req("S3_SECRET_ACCESS_KEY")?,
                region: opt("S3_REGION").unwrap_or_else(|| "auto".into()),
                force_path_style,
            },
            enroll_key,
            viewer_token,
            bind,
            public_url: opt("SEGCAP_PUBLIC_URL").map(|u| u.trim_end_matches('/').to_owned()),
            verify_workers,
            presign_ttl: Duration::from_secs(presign_secs),
            dashboard_dir: opt("SEGCAP_DASHBOARD_DIR").map(PathBuf::from),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn base() -> HashMap<&'static str, &'static str> {
        HashMap::from([
            ("DATABASE_URL", "postgres://localhost/segcap"),
            ("S3_BUCKET", "segcap"),
            ("S3_ACCESS_KEY_ID", "ak"),
            ("S3_SECRET_ACCESS_KEY", "sk"),
            ("SEGCAP_ENROLL_KEY", "enroll-key-0123456789"),
            ("SEGCAP_VIEWER_TOKEN", "viewer-token-0123456789"),
        ])
    }

    fn load(m: &HashMap<&str, &str>) -> anyhow::Result<Config> {
        Config::from_lookup(|k| m.get(k).map(|v| v.to_string()))
    }

    #[test]
    fn defaults() {
        let c = load(&base()).unwrap();
        assert_eq!(c.bind.to_string(), "0.0.0.0:8080");
        assert_eq!(c.s3.region, "auto");
        assert!(!c.s3.force_path_style);
        assert_eq!(c.verify_workers, 2);
        assert_eq!(c.presign_ttl, Duration::from_secs(900));
        assert!(c.s3.endpoint.is_none());
    }

    #[test]
    fn rejects_bad_values() {
        let mut m = base();
        m.remove("S3_BUCKET");
        assert!(load(&m).is_err());

        let mut m = base();
        m.insert("SEGCAP_ENROLL_KEY", "short");
        assert!(load(&m).is_err());

        let mut m = base();
        m.insert("S3_FORCE_PATH_STYLE", "maybe");
        assert!(load(&m).is_err());

        let mut m = base();
        m.insert("SEGCAP_PRESIGN_SECS", "0");
        assert!(load(&m).is_err());
    }

    #[test]
    fn debug_redacts_secrets() {
        let c = load(&base()).unwrap();
        let s = format!("{c:?}");
        assert!(!s.contains("enroll-key"));
        assert!(!s.contains("viewer-token"));
        assert!(!s.contains("\"sk\""));
    }
}
