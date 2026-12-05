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
    /// Behind a reverse proxy: take the client address for rate limiting
    /// from the last `X-Forwarded-For` entry (the one the proxy appended).
    pub trusted_proxy: bool,
    /// Where the verifier downloads segments. `None`: the system temp dir.
    pub tmp_dir: Option<PathBuf>,
    /// A recording session with no heartbeat and no segment activity for
    /// this long is flagged `stale` in read responses
    /// (`SEGCAP_STALE_AFTER_SECS`). Nothing is closed automatically.
    pub stale_after: Duration,
    /// Extra bearer token accepted by `/metrics` only
    /// (`SEGCAP_METRICS_TOKEN`). The viewer token always works.
    pub metrics_token: Option<String>,
    pub limits: Limits,
}

/// Resource caps. Every one is enforced before any work proportional to
/// the value is done.
#[derive(Debug, Clone)]
pub struct Limits {
    /// Largest accepted segment file (`SEGCAP_MAX_SEGMENT_BYTES`).
    pub max_segment_bytes: u64,
    /// Largest accepted events file (`SEGCAP_MAX_EVENTS_BYTES`).
    pub max_events_bytes: u64,
    /// Sessions a device may register per rolling 24 hours.
    pub max_sessions_per_day: u32,
    /// Segment indexes a session may use: `0..max_segments_per_session`.
    pub max_segments_per_session: u32,
    /// Client events (`POST .../events`) stored per session.
    pub max_events_per_session: u32,
    /// Requests running at once; more are refused with 503.
    pub max_concurrent_requests: usize,
    /// Per-request deadline; slower requests are cut off with 503.
    pub request_timeout: Duration,
    /// Watermark long polls waiting at once in this process. A waiting
    /// long poll holds no request slot; this is its own cap. Over it, a
    /// long poll is answered at once with the current state.
    pub max_long_polls: usize,
    /// Of those, how many one device may hold.
    pub max_long_polls_per_device: usize,
    /// Of those, how many the viewer token may hold.
    pub max_long_polls_per_viewer: usize,
}

/// Segment indexes are formatted with six digits in object keys.
pub const MAX_SEGMENT_INDEX: u32 = 999_999;
/// Hard ceiling for `SEGCAP_MAX_SEGMENT_BYTES`: one `CopyObject` call.
pub const SEGMENT_BYTES_CEILING: u64 = 5 * 1024 * 1024 * 1024;

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_segment_bytes: 2 * 1024 * 1024 * 1024,
            max_events_bytes: 64 * 1024 * 1024,
            max_sessions_per_day: 500,
            max_segments_per_session: 100_000,
            max_events_per_session: 100_000,
            max_concurrent_requests: 512,
            request_timeout: Duration::from_secs(30),
            max_long_polls: 4096,
            max_long_polls_per_device: 8,
            max_long_polls_per_viewer: 256,
        }
    }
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
            .field("trusted_proxy", &self.trusted_proxy)
            .field("tmp_dir", &self.tmp_dir)
            .field("stale_after", &self.stale_after)
            .field("limits", &self.limits)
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
        let flag = |k: &str| -> anyhow::Result<bool> {
            match opt(k).as_deref() {
                None => Ok(false),
                Some("1" | "true" | "TRUE" | "yes") => Ok(true),
                Some("0" | "false" | "FALSE" | "no") => Ok(false),
                Some(other) => bail!("{k} must be true or false, got {other:?}"),
            }
        };
        let force_path_style = flag("S3_FORCE_PATH_STYLE")?;
        let trusted_proxy = flag("SEGCAP_TRUSTED_PROXY")?;
        let num = |k: &str, default: u64, range: std::ops::RangeInclusive<u64>| {
            let v = match opt(k) {
                Some(v) => v
                    .parse::<u64>()
                    .with_context(|| format!("{k} must be a non-negative integer"))?,
                None => default,
            };
            if !range.contains(&v) {
                bail!("{k} must be between {} and {}", range.start(), range.end());
            }
            Ok(v)
        };
        let d = Limits::default();
        let limits = Limits {
            max_segment_bytes: num(
                "SEGCAP_MAX_SEGMENT_BYTES",
                d.max_segment_bytes,
                1..=SEGMENT_BYTES_CEILING,
            )?,
            max_events_bytes: num(
                "SEGCAP_MAX_EVENTS_BYTES",
                d.max_events_bytes,
                1..=SEGMENT_BYTES_CEILING,
            )?,
            max_sessions_per_day: num(
                "SEGCAP_MAX_SESSIONS_PER_DAY",
                d.max_sessions_per_day.into(),
                1..=1_000_000,
            )? as u32,
            max_segments_per_session: num(
                "SEGCAP_MAX_SEGMENTS_PER_SESSION",
                d.max_segments_per_session.into(),
                1..=u64::from(MAX_SEGMENT_INDEX) + 1,
            )? as u32,
            max_events_per_session: num(
                "SEGCAP_MAX_EVENTS_PER_SESSION",
                d.max_events_per_session.into(),
                1..=100_000_000,
            )? as u32,
            max_concurrent_requests: num(
                "SEGCAP_MAX_CONCURRENT_REQUESTS",
                d.max_concurrent_requests as u64,
                1..=1_000_000,
            )? as usize,
            request_timeout: Duration::from_secs(num(
                "SEGCAP_REQUEST_TIMEOUT_SECS",
                d.request_timeout.as_secs(),
                1..=3600,
            )?),
            max_long_polls: num(
                "SEGCAP_MAX_LONG_POLLS",
                d.max_long_polls as u64,
                0..=1_000_000,
            )? as usize,
            max_long_polls_per_device: num(
                "SEGCAP_MAX_LONG_POLLS_PER_DEVICE",
                d.max_long_polls_per_device as u64,
                0..=1_000_000,
            )? as usize,
            max_long_polls_per_viewer: num(
                "SEGCAP_MAX_LONG_POLLS_PER_VIEWER",
                d.max_long_polls_per_viewer as u64,
                0..=1_000_000,
            )? as usize,
        };

        let stale_after =
            Duration::from_secs(num("SEGCAP_STALE_AFTER_SECS", 600, 10..=31_536_000)?);
        let metrics_token = opt("SEGCAP_METRICS_TOKEN");
        if let Some(t) = &metrics_token {
            if t.len() < MIN_SECRET_LEN {
                bail!("SEGCAP_METRICS_TOKEN must be at least {MIN_SECRET_LEN} characters");
            }
            if *t == enroll_key {
                bail!("SEGCAP_METRICS_TOKEN and SEGCAP_ENROLL_KEY must differ");
            }
        }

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
            trusted_proxy,
            tmp_dir: opt("SEGCAP_TMP_DIR").map(PathBuf::from),
            stale_after,
            metrics_token,
            limits,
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
        assert!(!c.trusted_proxy);
        assert_eq!(c.limits.max_segment_bytes, 2 << 30);
        assert_eq!(c.limits.max_events_bytes, 64 << 20);
        assert_eq!(c.stale_after, Duration::from_secs(600));
        assert!(c.metrics_token.is_none());
    }

    #[test]
    fn metrics_token_and_stale_window() {
        let mut m = base();
        m.insert("SEGCAP_METRICS_TOKEN", "metrics-token-0123456789");
        m.insert("SEGCAP_STALE_AFTER_SECS", "120");
        let c = load(&m).unwrap();
        assert_eq!(c.metrics_token.as_deref(), Some("metrics-token-0123456789"));
        assert_eq!(c.stale_after, Duration::from_secs(120));
        assert!(!format!("{c:?}").contains("metrics-token"));

        for (k, v) in [
            ("SEGCAP_METRICS_TOKEN", "short"),
            ("SEGCAP_METRICS_TOKEN", "enroll-key-0123456789"),
            ("SEGCAP_STALE_AFTER_SECS", "1"),
        ] {
            let mut m = base();
            m.insert(k, v);
            assert!(load(&m).is_err(), "{k}={v} should be rejected");
        }
    }

    #[test]
    fn limits_parse_and_validate() {
        let mut m = base();
        m.insert("SEGCAP_MAX_SEGMENT_BYTES", "1048576");
        m.insert("SEGCAP_TRUSTED_PROXY", "true");
        let c = load(&m).unwrap();
        assert_eq!(c.limits.max_segment_bytes, 1 << 20);
        assert!(c.trusted_proxy);

        for (k, v) in [
            ("SEGCAP_MAX_SEGMENT_BYTES", "0"),
            ("SEGCAP_MAX_SEGMENT_BYTES", "6000000000"),
            ("SEGCAP_MAX_SEGMENTS_PER_SESSION", "1000001"),
            ("SEGCAP_REQUEST_TIMEOUT_SECS", "-1"),
            ("SEGCAP_TRUSTED_PROXY", "sometimes"),
        ] {
            let mut m = base();
            m.insert(k, v);
            assert!(load(&m).is_err(), "{k}={v} should be rejected");
        }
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
