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
    /// Token for the admin routes (`SEGCAP_ADMIN_TOKEN`): remote
    /// configuration and the kill switch, ledger adjustments, deletion.
    /// `None`: those routes refuse every request.
    pub admin_token: Option<String>,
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
    pub storage: StorageConfig,
    pub ledger: crate::ledger::LedgerConfig,
    /// Run the deletion worker in this process (`SEGCAP_DELETION_WORKER`).
    pub deletion_worker: bool,
    /// How long a deletion worker's lease lasts between renewals.
    pub deletion_lease: Duration,
    /// The longest one step of a deletion may run
    /// ([`crate::deletion::STEP_LIMIT`]).
    pub deletion_step_limit: Duration,
    /// How long one statement of a deletion step waits for a lock
    /// ([`crate::deletion::LOCK_WAIT`]).
    pub deletion_lock_wait: Duration,
    /// How long one statement of a deletion step may run
    /// ([`crate::deletion::STATEMENT_TIMEOUT`]).
    pub deletion_statement_timeout: Duration,
    /// How often in a row a deletion's final assessment may give up
    /// waiting before the session is deleted without it
    /// ([`crate::deletion::ASSESSMENT_GIVE_UPS`]). 0 counts as 1.
    pub deletion_assessment_give_ups: u32,
}

/// What the storage job may do (`SEGCAP_STORAGE_JOB`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageJobMode {
    /// The job never runs.
    Off,
    /// The job scans and reports what it would delete. Nothing is deleted
    /// or aborted and no segment is expired. The default.
    DryRun,
    /// The job deletes garbage and, if retention is configured, expires
    /// data.
    Enforce,
}

impl StorageJobMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::DryRun => "dry_run",
            Self::Enforce => "enforce",
        }
    }
}

/// The storage job and the cost estimate. See `docs/storage.md`.
#[derive(Debug, Clone, PartialEq)]
pub struct StorageConfig {
    pub mode: StorageJobMode,
    /// A run starts at most this often, across all server instances
    /// (`SEGCAP_STORAGE_JOB_INTERVAL_SECS`).
    pub interval: Duration,
    /// Garbage younger than this is left alone: an object nothing refers
    /// to, a superseded copy, the original of a verified segment, an
    /// unreferenced multipart upload
    /// (`SEGCAP_STORAGE_ORPHAN_MIN_AGE_SECS`). It covers every window in
    /// which a request or a verifier has written to storage but not yet
    /// to the database, and it is never shorter than the presigned URL
    /// lifetime, so no URL that could still write the key is alive.
    pub orphan_min_age: Duration,
    /// The age threshold for an object under `verified/` that no row
    /// explains: no session or segment row, or a copy of an upload the
    /// row does not hold (`SEGCAP_STORAGE_ORPHAN_COPY_MIN_AGE_SECS`).
    /// Much longer than `orphan_min_age`, never shorter: such an object
    /// was a verified recording once, and if rows are missing by mistake
    /// (a restored or wrong database) this is the time there is to
    /// notice.
    pub orphan_copy_min_age: Duration,
    /// Most objects under `verified/` that no row explains before a run
    /// refuses to delete any of them (`SEGCAP_STORAGE_MAX_ORPHAN_COPIES`).
    /// Verified copies without rows are rare when things are right (a
    /// verifier that died between its copy and its verdict) and many
    /// when the database is not the one the bucket belongs to.
    pub max_orphan_copies: u64,
    /// The same limit as a share of all objects under `verified/`, in
    /// percent (`SEGCAP_STORAGE_MAX_ORPHAN_COPY_PERCENT`). Either limit
    /// refuses.
    pub max_orphan_copy_percent: u64,
    /// One-time confirmation that a bucket which is not bound to this
    /// database belongs to it (`SEGCAP_STORAGE_ADOPT_BUCKET`): the
    /// database's deployment id and the marker state the adoption
    /// replaces. The job then writes the marker. Because the value names
    /// what it replaces, it works once: after the adoption the bucket's
    /// marker is no longer in that state, so a setting left in place
    /// cannot bind the bucket a second time (after a later restore, for
    /// example). `None`: a bucket that is not bound is never deleted
    /// from.
    pub adopt_bucket: Option<AdoptBucket>,
    /// A multipart upload that a `pending` segment still refers to is
    /// aborted once both the upload and the segment's last upload start
    /// are older than this (`SEGCAP_STORAGE_MULTIPART_MAX_AGE_SECS`). The
    /// client then starts the upload over.
    pub multipart_max_age: Duration,
    /// How long the uploaded files of a segment that failed verification
    /// are kept for inspection (`SEGCAP_STORAGE_FAILED_GRACE_SECS`).
    pub failed_grace: Duration,
    /// Verified segment files are deleted this long after verification
    /// (`SEGCAP_RETENTION_VIDEO_DAYS`). `None`: kept forever, the default.
    pub retention_video: Option<Duration>,
    /// The same for verified events files (`SEGCAP_RETENTION_EVENTS_DAYS`).
    pub retention_events: Option<Duration>,
    /// Most deletes, aborts and expiries in one run
    /// (`SEGCAP_STORAGE_MAX_DELETES_PER_RUN`): a mistake in a setting
    /// cannot empty the bucket in one pass.
    pub max_deletes_per_run: u64,
    /// Price of storing one GB (10^9 bytes) for one month, in whatever
    /// currency the operator thinks in (`SEGCAP_STORAGE_PRICE_PER_GB_MONTH`).
    /// `None`: no cost estimate is reported. There is no built-in price.
    pub price_per_gb_month: Option<f64>,
}

/// What the bucket's deployment marker (`segcap-deployment.json`) says,
/// as the storage job reports it and as `SEGCAP_STORAGE_ADOPT_BUCKET`
/// names it: `none`, `unreadable`, or `<deployment id>:<enforce_seq>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkerState {
    /// The bucket has no marker object.
    Absent,
    /// There is a marker object and it does not parse.
    Unreadable,
    /// The marker names this database and this count of enforcing runs.
    Marker {
        deployment_id: uuid::Uuid,
        enforce_seq: i64,
    },
}

impl std::fmt::Display for MarkerState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Absent => f.write_str("none"),
            Self::Unreadable => f.write_str("unreadable"),
            Self::Marker {
                deployment_id,
                enforce_seq,
            } => write!(f, "{deployment_id}:{enforce_seq}"),
        }
    }
}

impl std::str::FromStr for MarkerState {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> anyhow::Result<Self> {
        match s {
            "none" => Ok(Self::Absent),
            "unreadable" => Ok(Self::Unreadable),
            other => {
                let (id, seq) = other
                    .split_once(':')
                    .context("expected none, unreadable or <deployment id>:<enforce_seq>")?;
                Ok(Self::Marker {
                    deployment_id: id.parse().context("the marker's deployment id")?,
                    enforce_seq: seq.parse().context("the marker's enforce_seq")?,
                })
            }
        }
    }
}

/// `SEGCAP_STORAGE_ADOPT_BUCKET`, parsed:
/// `<deployment id of this database>/<marker state to replace>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdoptBucket {
    /// Must be this database's deployment id.
    pub deployment_id: uuid::Uuid,
    /// Must be what the bucket's marker says when the adoption happens.
    pub replacing: MarkerState,
}

impl std::str::FromStr for AdoptBucket {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> anyhow::Result<Self> {
        let (id, replacing) = s.split_once('/').context(
            "expected <deployment id>/<marker state>: the marker state the adoption \
             replaces is part of the value (none, unreadable, or \
             <deployment id>:<enforce_seq> as the refused run reported it)",
        )?;
        Ok(Self {
            deployment_id: id
                .parse()
                .context("the deployment id of this database (a UUID)")?,
            replacing: replacing.parse()?,
        })
    }
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            mode: StorageJobMode::DryRun,
            interval: Duration::from_secs(3600),
            orphan_min_age: Duration::from_secs(24 * 3600),
            orphan_copy_min_age: Duration::from_secs(30 * 24 * 3600),
            max_orphan_copies: 100,
            max_orphan_copy_percent: 10,
            adopt_bucket: None,
            multipart_max_age: Duration::from_secs(7 * 24 * 3600),
            failed_grace: Duration::from_secs(7 * 24 * 3600),
            retention_video: None,
            retention_events: None,
            max_deletes_per_run: 10_000,
            price_per_gb_month: None,
        }
    }
}

/// Floor for the age thresholds of the storage job when they come from
/// the environment.
pub const MIN_STORAGE_AGE_SECS: u64 = 3600;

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
            .field("storage", &self.storage)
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

        let admin_token = opt("SEGCAP_ADMIN_TOKEN");
        if let Some(t) = &admin_token {
            if t.len() < MIN_SECRET_LEN {
                bail!("SEGCAP_ADMIN_TOKEN must be at least {MIN_SECRET_LEN} characters");
            }
            // The admin token must not be a token that something with
            // fewer rights already holds.
            if *t == enroll_key || *t == viewer_token {
                bail!(
                    "SEGCAP_ADMIN_TOKEN must differ from the enrollment key and the viewer token"
                );
            }
        }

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
            if admin_token.as_ref() == Some(t) {
                bail!("SEGCAP_METRICS_TOKEN and SEGCAP_ADMIN_TOKEN must differ");
            }
        }

        let ds = StorageConfig::default();
        let mode = match opt("SEGCAP_STORAGE_JOB").as_deref() {
            None => ds.mode,
            Some("off") => StorageJobMode::Off,
            Some("dry-run" | "dry_run") => StorageJobMode::DryRun,
            Some("enforce") => StorageJobMode::Enforce,
            Some(other) => {
                bail!("SEGCAP_STORAGE_JOB must be off, dry-run or enforce, got {other:?}")
            }
        };
        const YEAR_SECS: u64 = 31_536_000;
        // Never below the presigned URL lifetime: while a URL lives, a
        // client can still write the key it names.
        let age_floor = MIN_STORAGE_AGE_SECS.max(presign_secs);
        let orphan_min_age = num(
            "SEGCAP_STORAGE_ORPHAN_MIN_AGE_SECS",
            ds.orphan_min_age.as_secs().max(age_floor),
            age_floor..=YEAR_SECS,
        )?;
        let orphan_copy_min_age = num(
            "SEGCAP_STORAGE_ORPHAN_COPY_MIN_AGE_SECS",
            ds.orphan_copy_min_age.as_secs().max(orphan_min_age),
            orphan_min_age..=YEAR_SECS,
        )?;
        let adopt_bucket = match opt("SEGCAP_STORAGE_ADOPT_BUCKET") {
            None => None,
            Some(v) => Some(
                v.parse::<AdoptBucket>()
                    .context("SEGCAP_STORAGE_ADOPT_BUCKET")?,
            ),
        };
        let multipart_max_age = num(
            "SEGCAP_STORAGE_MULTIPART_MAX_AGE_SECS",
            ds.multipart_max_age.as_secs().max(orphan_min_age),
            orphan_min_age..=YEAR_SECS,
        )?;
        let failed_grace = num(
            "SEGCAP_STORAGE_FAILED_GRACE_SECS",
            ds.failed_grace.as_secs().max(age_floor),
            age_floor..=YEAR_SECS,
        )?;
        let days = |k: &str| -> anyhow::Result<Option<Duration>> {
            match opt(k) {
                None => Ok(None),
                Some(v) => {
                    let n = v
                        .parse::<u64>()
                        .with_context(|| format!("{k} must be a whole number of days"))?;
                    if !(1..=36_500).contains(&n) {
                        bail!("{k} must be between 1 and 36500 days");
                    }
                    Ok(Some(Duration::from_secs(n * 86_400)))
                }
            }
        };
        let price_per_gb_month = match opt("SEGCAP_STORAGE_PRICE_PER_GB_MONTH") {
            None => None,
            Some(v) => {
                let p = v
                    .parse::<f64>()
                    .context("SEGCAP_STORAGE_PRICE_PER_GB_MONTH must be a number")?;
                if !p.is_finite() || !(0.0..=1_000_000.0).contains(&p) {
                    bail!("SEGCAP_STORAGE_PRICE_PER_GB_MONTH must be between 0 and 1000000");
                }
                Some(p)
            }
        };
        let storage = StorageConfig {
            mode,
            interval: Duration::from_secs(num(
                "SEGCAP_STORAGE_JOB_INTERVAL_SECS",
                ds.interval.as_secs(),
                60..=YEAR_SECS,
            )?),
            orphan_min_age: Duration::from_secs(orphan_min_age),
            orphan_copy_min_age: Duration::from_secs(orphan_copy_min_age),
            max_orphan_copies: num(
                "SEGCAP_STORAGE_MAX_ORPHAN_COPIES",
                ds.max_orphan_copies,
                0..=100_000_000,
            )?,
            max_orphan_copy_percent: num(
                "SEGCAP_STORAGE_MAX_ORPHAN_COPY_PERCENT",
                ds.max_orphan_copy_percent,
                0..=100,
            )?,
            adopt_bucket,
            multipart_max_age: Duration::from_secs(multipart_max_age),
            failed_grace: Duration::from_secs(failed_grace),
            retention_video: days("SEGCAP_RETENTION_VIDEO_DAYS")?,
            retention_events: days("SEGCAP_RETENTION_EVENTS_DAYS")?,
            max_deletes_per_run: num(
                "SEGCAP_STORAGE_MAX_DELETES_PER_RUN",
                ds.max_deletes_per_run,
                1..=100_000_000,
            )?,
            price_per_gb_month,
        };

        let frac = |k: &str, default: f64| -> anyhow::Result<f64> {
            let v = match opt(k) {
                Some(v) => v
                    .parse::<f64>()
                    .with_context(|| format!("{k} must be a number"))?,
                None => default,
            };
            if !v.is_finite() || !(0.0..=1.0).contains(&v) {
                bail!("{k} must be between 0 and 1");
            }
            Ok(v)
        };
        let dl = crate::ledger::LedgerConfig::default();
        let dr = &dl.rules;
        let ledger = crate::ledger::LedgerConfig {
            worker: match opt("SEGCAP_LEDGER_WORKER").as_deref() {
                None | Some("on") => true,
                Some("off") => false,
                Some(other) => bail!("SEGCAP_LEDGER_WORKER must be on or off, got {other:?}"),
            },
            assess_interval: Duration::from_secs(num(
                "SEGCAP_LEDGER_ASSESS_INTERVAL_SECS",
                dl.assess_interval.as_secs(),
                0..=86_400,
            )?),
            rules: crate::ledger::rules::Rules {
                idle_secs: num("SEGCAP_LEDGER_IDLE_SECS", dr.idle_secs, 1..=86_400)?,
                window_secs: num("SEGCAP_LEDGER_WINDOW_SECS", dr.window_secs, 5..=3600)?,
                injected_min_events: num(
                    "SEGCAP_LEDGER_INJECTED_MIN_EVENTS",
                    dr.injected_min_events,
                    1..=1_000_000,
                )?,
                injected_share: frac("SEGCAP_LEDGER_INJECTED_SHARE", dr.injected_share)?,
                scripted_min_gaps: num(
                    "SEGCAP_LEDGER_SCRIPTED_MIN_GAPS",
                    dr.scripted_min_gaps,
                    2..=1_000_000,
                )?,
                scripted_cv: frac("SEGCAP_LEDGER_SCRIPTED_VARIATION", dr.scripted_cv)?,
                pointer_only_secs: num(
                    "SEGCAP_LEDGER_POINTER_ONLY_SECS",
                    dr.pointer_only_secs,
                    1..=86_400,
                )?,
                wall_clock_slack_secs: num(
                    "SEGCAP_LEDGER_WALL_CLOCK_SLACK_SECS",
                    dr.wall_clock_slack_secs,
                    0..=86_400,
                )?,
                overlap_slack_secs: num(
                    "SEGCAP_LEDGER_OVERLAP_SLACK_SECS",
                    dr.overlap_slack_secs,
                    0..=3600,
                )?,
                accept_without_input: flag("SEGCAP_LEDGER_ACCEPT_WITHOUT_INPUT")?,
            },
        };

        Ok(Self {
            storage,
            ledger,
            deletion_worker: match opt("SEGCAP_DELETION_WORKER").as_deref() {
                None | Some("on") => true,
                Some("off") => false,
                Some(other) => bail!("SEGCAP_DELETION_WORKER must be on or off, got {other:?}"),
            },
            deletion_lease: crate::deletion::LEASE,
            deletion_step_limit: crate::deletion::STEP_LIMIT,
            deletion_lock_wait: crate::deletion::LOCK_WAIT,
            deletion_statement_timeout: crate::deletion::STATEMENT_TIMEOUT,
            deletion_assessment_give_ups: crate::deletion::ASSESSMENT_GIVE_UPS,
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
            admin_token,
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
    fn ledger_thresholds() {
        let c = load(&base()).unwrap();
        assert_eq!(c.ledger, crate::ledger::LedgerConfig::default());
        let mut m = base();
        m.insert("SEGCAP_LEDGER_IDLE_SECS", "300");
        m.insert("SEGCAP_LEDGER_INJECTED_SHARE", "0.8");
        m.insert("SEGCAP_LEDGER_ACCEPT_WITHOUT_INPUT", "true");
        m.insert("SEGCAP_LEDGER_WORKER", "off");
        let c = load(&m).unwrap();
        assert_eq!(c.ledger.rules.idle_secs, 300);
        assert_eq!(c.ledger.rules.injected_share, 0.8);
        assert!(c.ledger.rules.accept_without_input && !c.ledger.worker);
        // Other thresholds, another rule key.
        assert_ne!(
            c.ledger.rules.key(),
            crate::ledger::rules::Rules::default().key()
        );
        m.insert("SEGCAP_LEDGER_INJECTED_SHARE", "1.5");
        assert!(load(&m).is_err());
        m.insert("SEGCAP_LEDGER_INJECTED_SHARE", "0.5");
        m.insert("SEGCAP_LEDGER_WORKER", "maybe");
        assert!(load(&m).is_err());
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
    fn the_admin_token_is_optional_and_its_own_secret() {
        assert!(load(&base()).unwrap().admin_token.is_none());
        let mut m = base();
        m.insert("SEGCAP_ADMIN_TOKEN", "admin-token-0123456789");
        let c = load(&m).unwrap();
        assert_eq!(c.admin_token.as_deref(), Some("admin-token-0123456789"));
        assert!(!format!("{c:?}").contains("admin-token"));
        for v in ["short", "viewer-token-0123456789", "enroll-key-0123456789"] {
            let mut m = base();
            m.insert("SEGCAP_ADMIN_TOKEN", v);
            assert!(
                load(&m).is_err(),
                "SEGCAP_ADMIN_TOKEN={v} should be rejected"
            );
        }
        let mut m = base();
        m.insert("SEGCAP_ADMIN_TOKEN", "admin-token-0123456789");
        m.insert("SEGCAP_METRICS_TOKEN", "admin-token-0123456789");
        assert!(load(&m).is_err());
    }

    #[test]
    fn storage_job_defaults_delete_nothing() {
        let c = load(&base()).unwrap();
        assert_eq!(c.storage, StorageConfig::default());
        assert_eq!(c.storage.mode, StorageJobMode::DryRun);
        assert_eq!(c.storage.retention_video, None);
        assert_eq!(c.storage.retention_events, None);
        assert_eq!(c.storage.price_per_gb_month, None);
    }

    #[test]
    fn storage_settings_parse_and_validate() {
        let mut m = base();
        m.insert("SEGCAP_STORAGE_JOB", "enforce");
        m.insert("SEGCAP_STORAGE_JOB_INTERVAL_SECS", "600");
        m.insert("SEGCAP_STORAGE_ORPHAN_MIN_AGE_SECS", "7200");
        m.insert("SEGCAP_STORAGE_MULTIPART_MAX_AGE_SECS", "86400");
        m.insert("SEGCAP_STORAGE_FAILED_GRACE_SECS", "3600");
        m.insert("SEGCAP_RETENTION_VIDEO_DAYS", "30");
        m.insert("SEGCAP_RETENTION_EVENTS_DAYS", "365");
        m.insert("SEGCAP_STORAGE_MAX_DELETES_PER_RUN", "50");
        m.insert("SEGCAP_STORAGE_PRICE_PER_GB_MONTH", "0.015");
        m.insert("SEGCAP_STORAGE_ORPHAN_COPY_MIN_AGE_SECS", "604800");
        m.insert("SEGCAP_STORAGE_MAX_ORPHAN_COPIES", "5");
        m.insert("SEGCAP_STORAGE_MAX_ORPHAN_COPY_PERCENT", "2");
        m.insert(
            "SEGCAP_STORAGE_ADOPT_BUCKET",
            "6f2b1c1e-58a4-4a52-9d0e-0c8a3a3f7b11/none",
        );
        let s = load(&m).unwrap().storage;
        assert_eq!(s.orphan_copy_min_age, Duration::from_secs(604_800));
        assert_eq!(s.max_orphan_copies, 5);
        assert_eq!(s.max_orphan_copy_percent, 2);
        assert_eq!(
            s.adopt_bucket,
            Some(AdoptBucket {
                deployment_id: "6f2b1c1e-58a4-4a52-9d0e-0c8a3a3f7b11".parse().unwrap(),
                replacing: MarkerState::Absent,
            })
        );
        assert_eq!(s.mode, StorageJobMode::Enforce);
        assert_eq!(s.interval, Duration::from_secs(600));
        assert_eq!(s.orphan_min_age, Duration::from_secs(7200));
        assert_eq!(s.multipart_max_age, Duration::from_secs(86_400));
        assert_eq!(s.failed_grace, Duration::from_secs(3600));
        assert_eq!(s.retention_video, Some(Duration::from_secs(30 * 86_400)));
        assert_eq!(s.retention_events, Some(Duration::from_secs(365 * 86_400)));
        assert_eq!(s.max_deletes_per_run, 50);
        assert_eq!(s.price_per_gb_month, Some(0.015));

        let mut m = base();
        m.insert("SEGCAP_STORAGE_JOB", "off");
        assert_eq!(load(&m).unwrap().storage.mode, StorageJobMode::Off);

        for (k, v) in [
            ("SEGCAP_STORAGE_JOB", "yes"),
            ("SEGCAP_STORAGE_JOB_INTERVAL_SECS", "5"),
            // Below the one hour floor.
            ("SEGCAP_STORAGE_ORPHAN_MIN_AGE_SECS", "60"),
            ("SEGCAP_STORAGE_FAILED_GRACE_SECS", "0"),
            // Shorter than the (default) orphan age.
            ("SEGCAP_STORAGE_MULTIPART_MAX_AGE_SECS", "3600"),
            ("SEGCAP_RETENTION_VIDEO_DAYS", "0"),
            ("SEGCAP_RETENTION_VIDEO_DAYS", "1.5"),
            ("SEGCAP_RETENTION_EVENTS_DAYS", "forever"),
            ("SEGCAP_STORAGE_MAX_DELETES_PER_RUN", "0"),
            // Shorter than the (default) orphan age.
            ("SEGCAP_STORAGE_ORPHAN_COPY_MIN_AGE_SECS", "3600"),
            ("SEGCAP_STORAGE_MAX_ORPHAN_COPY_PERCENT", "101"),
            ("SEGCAP_STORAGE_ADOPT_BUCKET", "yes"),
            // The deployment id alone names no marker state to replace.
            (
                "SEGCAP_STORAGE_ADOPT_BUCKET",
                "6f2b1c1e-58a4-4a52-9d0e-0c8a3a3f7b11",
            ),
            (
                "SEGCAP_STORAGE_ADOPT_BUCKET",
                "6f2b1c1e-58a4-4a52-9d0e-0c8a3a3f7b11/gone",
            ),
            ("SEGCAP_STORAGE_PRICE_PER_GB_MONTH", "-1"),
            ("SEGCAP_STORAGE_PRICE_PER_GB_MONTH", "NaN"),
        ] {
            let mut m = base();
            m.insert(k, v);
            assert!(load(&m).is_err(), "{k}={v} should be rejected");
        }
    }

    #[test]
    fn the_adopt_setting_names_the_marker_state_it_replaces() {
        let id = "6f2b1c1e-58a4-4a52-9d0e-0c8a3a3f7b11";
        let other = "0c8a3a3f-58a4-4a52-9d0e-6f2b1c1e7b11";
        for (text, replacing) in [
            ("none", MarkerState::Absent),
            ("unreadable", MarkerState::Unreadable),
            (
                "0c8a3a3f-58a4-4a52-9d0e-6f2b1c1e7b11:41",
                MarkerState::Marker {
                    deployment_id: other.parse().unwrap(),
                    enforce_seq: 41,
                },
            ),
        ] {
            let parsed: AdoptBucket = format!("{id}/{text}").parse().unwrap();
            assert_eq!(parsed.deployment_id, id.parse::<uuid::Uuid>().unwrap());
            assert_eq!(parsed.replacing, replacing);
            // What a refused run reports is what the setting takes.
            assert_eq!(replacing.to_string(), text);
        }
        for bad in [
            id,
            "none",
            "/none",
            &format!("{id}/{other}"),
            &format!("{id}/{other}:x"),
        ] {
            assert!(bad.parse::<AdoptBucket>().is_err(), "{bad}");
        }
    }

    #[test]
    fn storage_ages_never_undercut_the_presigned_url_lifetime() {
        // A URL that lives two days: the age thresholds may not be shorter.
        let mut m = base();
        m.insert("SEGCAP_PRESIGN_SECS", "172800");
        let s = load(&m).unwrap().storage;
        assert_eq!(s.orphan_min_age, Duration::from_secs(172_800));
        assert!(s.multipart_max_age >= s.orphan_min_age);
        assert!(s.orphan_copy_min_age >= s.orphan_min_age);
        assert!(s.failed_grace >= Duration::from_secs(172_800));
        m.insert("SEGCAP_STORAGE_ORPHAN_MIN_AGE_SECS", "86400");
        assert!(load(&m).is_err());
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
