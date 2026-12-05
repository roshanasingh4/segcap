//! The storage job: reconciles the bucket with the database, removes what
//! nothing needs any more, and enforces retention. `docs/storage.md` is
//! the operator's view of it.
//!
//! One run, in this order:
//!
//! 1. Multipart uploads in progress under `uploads/`. An upload no row
//!    refers to is aborted once it is older than `orphan_min_age`. An
//!    upload a `pending` segment refers to is aborted only once both the
//!    upload and the segment's last upload start are older than
//!    `multipart_max_age`; the client then starts over, which the upload
//!    protocol already handles.
//! 2. Objects under `uploads/` (what clients wrote). Kept, whatever their
//!    age, while the segment is `pending` or `uploaded`. Deleted when the
//!    segment is `verified` (the verified copy is what is served; it is
//!    checked to exist first), `failed` (after `failed_grace`), `lost`, or
//!    when no session or segment row exists.
//! 3. Objects under `verified/` (the server's copies). Kept while they
//!    are the copies of the segment's current upload and the segment is
//!    not `failed`. Deleted when no row exists, when they belong to an
//!    upload the segment no longer holds, when the segment failed, or
//!    when retention already expired them. The same pass notes verified
//!    segments whose object is not in the bucket (`missing`); nothing is
//!    deleted for those.
//! 4. Retention, only if a window is configured: verified segments inside
//!    the session's processed watermark whose verdict is older than the
//!    window are marked expired, then their object is deleted.
//!
//! Safety rules, each one covered by a test in `server/tests/storage.rs`:
//!
//! - Nothing is deleted on the listing alone. Every delete re-reads the
//!   segment row under a lock on the session row and the segment row
//!   (the lock order everywhere), re-reads the object's modification
//!   time, and decides again. Upload start, the verifier's verdict and
//!   retention take the same locks, so the row cannot change between the
//!   decision and the delete.
//! - Every kind of garbage has an age threshold, applied to the object's
//!   modification time and to the row's. The thresholds are never shorter
//!   than the presigned URL lifetime (enforced when the configuration is
//!   read), so no URL that could still write a key is alive when the key
//!   is judged.
//! - Keys this server would not have written are never touched: a key
//!   must parse and format back to itself (`storage::parse_key`).
//! - A run does at most `max_deletes` deletes, aborts and expiries.
//! - Dry run does everything except the delete, the abort and the expiry
//!   mark, and records what it would have done.
//! - One run at a time across all server instances: a session-level
//!   Postgres advisory lock on a dedicated connection, released by
//!   Postgres itself if the process dies. The newest `storage_runs` row
//!   keeps the interval across instances.
//! - Every delete, abort and expiry writes a `storage_audit` row before
//!   it happens; the row is completed when storage confirmed it.

use crate::config::{StorageConfig, StorageJobMode};
use crate::storage::{
    parse_key, upload_tag, verified_events_key, verified_segment_key, FileKind, ListedObject,
    ParsedKey, UPLOADS_PREFIX, VERIFIED_PREFIX,
};
use crate::AppState;
use anyhow::Context;
use chrono::{DateTime, Utc};
use segcap_core::model::SessionId;
use serde::{Deserialize, Serialize};
use sqlx::{Connection, PgConnection};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Duration;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// Advisory lock key of the storage job ("segcap" and a number). Advisory
/// locks are per database.
pub const LOCK_KEY: i64 = 0x7365_6763_6170_0001;

/// Longest one guarded delete or abort may hold its row locks. Past it
/// the run ends with an error (the locks are released) and a later run
/// starts over: requests for that session must not wait on storage.
const GUARD_TIMEOUT: Duration = Duration::from_secs(20);

/// How often an instance looks whether a run is due.
const POLL: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    DryRun,
    Enforce,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::DryRun => "dry_run",
            Self::Enforce => "enforce",
        }
    }
}

/// The thresholds of one run. See [`StorageConfig`] for what each means.
#[derive(Debug, Clone, PartialEq)]
pub struct Policy {
    pub orphan_min_age: Duration,
    pub multipart_max_age: Duration,
    pub failed_grace: Duration,
    pub retention_video: Option<Duration>,
    pub retention_events: Option<Duration>,
    pub max_deletes: u64,
}

impl From<&StorageConfig> for Policy {
    fn from(c: &StorageConfig) -> Self {
        Self {
            orphan_min_age: c.orphan_min_age,
            multipart_max_age: c.multipart_max_age,
            failed_grace: c.failed_grace,
            retention_video: c.retention_video,
            retention_events: c.retention_events,
            max_deletes: c.max_deletes_per_run,
        }
    }
}

/// Why something is removed. A closed set: it is a metric label and the
/// `reason` of an audit row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Reason {
    /// Multipart upload of a `pending` segment that nobody continued.
    StaleMultipart,
    /// Multipart upload no segment refers to.
    UnreferencedMultipart,
    /// Object under `uploads/` without a session or segment row.
    OrphanUpload,
    /// Uploaded file of a segment that is verified and served from its copy.
    VerifiedOriginal,
    /// Uploaded file of a segment that failed verification.
    FailedOriginal,
    /// Uploaded file of a segment reported lost.
    LostOriginal,
    /// Object under `verified/` without a session or segment row.
    OrphanCopy,
    /// Verified copy of an upload the segment no longer holds.
    SupersededCopy,
    /// Verified copy of an upload that failed verification.
    FailedCopy,
    /// Verified segment file past the video retention window.
    ExpiredVideo,
    /// Verified events file past the events retention window.
    ExpiredEvents,
    /// A verified segment's file is not in the bucket (nothing deleted).
    MissingVideo,
    /// A verified segment's events file is not in the bucket.
    MissingEvents,
}

impl Reason {
    pub const ALL: [Reason; 13] = [
        Self::StaleMultipart,
        Self::UnreferencedMultipart,
        Self::OrphanUpload,
        Self::VerifiedOriginal,
        Self::FailedOriginal,
        Self::LostOriginal,
        Self::OrphanCopy,
        Self::SupersededCopy,
        Self::FailedCopy,
        Self::ExpiredVideo,
        Self::ExpiredEvents,
        Self::MissingVideo,
        Self::MissingEvents,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::StaleMultipart => "stale_multipart",
            Self::UnreferencedMultipart => "unreferenced_multipart",
            Self::OrphanUpload => "orphan_upload",
            Self::VerifiedOriginal => "verified_original",
            Self::FailedOriginal => "failed_original",
            Self::LostOriginal => "lost_original",
            Self::OrphanCopy => "orphan_copy",
            Self::SupersededCopy => "superseded_copy",
            Self::FailedCopy => "failed_copy",
            Self::ExpiredVideo => "expired_video",
            Self::ExpiredEvents => "expired_events",
            Self::MissingVideo => "missing_video",
            Self::MissingEvents => "missing_events",
        }
    }
}

/// What the job knows about a segment row when it judges an object.
#[derive(Debug, Clone, PartialEq)]
pub struct SegFacts {
    pub state: String,
    pub upload_id: Option<String>,
    /// Time since the row last changed.
    pub row_age: Duration,
    /// Time since the verdict, for a verified segment.
    pub verified_age: Option<Duration>,
    pub video_expired: bool,
    pub events_expired: bool,
    pub size_bytes: Option<u64>,
    pub events_size: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// Needed, or not this job's to judge. The text says why.
    Keep(&'static str),
    /// Garbage, but not old enough yet.
    Young(Reason),
    /// Garbage and old enough: delete (or abort).
    Remove(Reason),
}

fn aged(reason: Reason, ages: &[Option<Duration>], threshold: Duration) -> Decision {
    // An unknown age is never old enough.
    if ages.iter().all(|a| a.is_some_and(|a| a >= threshold)) {
        Decision::Remove(reason)
    } else {
        Decision::Young(reason)
    }
}

/// Judge an object under `uploads/`. `age` is the time since the object
/// was last written, `None` if storage did not say.
pub fn decide_upload_object(
    session_exists: bool,
    seg: Option<&SegFacts>,
    age: Option<Duration>,
    p: &Policy,
) -> Decision {
    let Some(seg) = seg.filter(|_| session_exists) else {
        return aged(Reason::OrphanUpload, &[age], p.orphan_min_age);
    };
    match seg.state.as_str() {
        // The client may still complete this upload: `complete` needs the
        // events file, and takes the segment file as proof of an earlier
        // complete whose answer was lost.
        "pending" => Decision::Keep("upload in flight"),
        // The verifier has not looked at it yet.
        "uploaded" => Decision::Keep("awaiting verification"),
        "verified" => aged(
            Reason::VerifiedOriginal,
            &[age, seg.verified_age],
            p.orphan_min_age,
        ),
        "failed" => aged(
            Reason::FailedOriginal,
            &[age, Some(seg.row_age)],
            p.failed_grace,
        ),
        "lost" => aged(
            Reason::LostOriginal,
            &[age, Some(seg.row_age)],
            p.orphan_min_age,
        ),
        _ => Decision::Keep("unknown segment state"),
    }
}

/// Judge an object under `verified/` whose key carries the upload tag
/// `tag`.
pub fn decide_verified_object(
    session_exists: bool,
    seg: Option<&SegFacts>,
    kind: FileKind,
    tag: &str,
    age: Option<Duration>,
    p: &Policy,
) -> Decision {
    let Some(seg) = seg.filter(|_| session_exists) else {
        return aged(Reason::OrphanCopy, &[age], p.orphan_min_age);
    };
    let current = seg.upload_id.as_deref().map(upload_tag).as_deref() == Some(tag);
    if !current {
        // Upload ids are never reused, so a copy of another upload can
        // never become the served one.
        return aged(Reason::SupersededCopy, &[age], p.orphan_min_age);
    }
    match seg.state.as_str() {
        "verified" => {
            let (expired, reason) = match kind {
                FileKind::Video => (seg.video_expired, Reason::ExpiredVideo),
                FileKind::Events => (seg.events_expired, Reason::ExpiredEvents),
            };
            if expired {
                // Retention marked it and the delete did not go through.
                aged(reason, &[age], p.orphan_min_age)
            } else {
                Decision::Keep("served")
            }
        }
        "failed" => aged(
            Reason::FailedCopy,
            &[age, Some(seg.row_age)],
            p.orphan_min_age,
        ),
        // A verifier is reading it, or is about to.
        "uploaded" => Decision::Keep("being verified"),
        "pending" => Decision::Keep("upload in flight"),
        _ => Decision::Keep("unknown segment state"),
    }
}

/// Judge a multipart upload in progress. `age` is the time since it was
/// created.
pub fn decide_multipart(
    session_exists: bool,
    seg: Option<&SegFacts>,
    upload_id: &str,
    age: Option<Duration>,
    p: &Policy,
) -> Decision {
    let referenced = seg
        .filter(|_| session_exists)
        .filter(|s| s.upload_id.as_deref() == Some(upload_id));
    match referenced {
        None => aged(Reason::UnreferencedMultipart, &[age], p.orphan_min_age),
        Some(seg) if seg.state == "pending" => {
            match aged(
                Reason::StaleMultipart,
                &[age, Some(seg.row_age)],
                p.multipart_max_age,
            ) {
                // Not garbage until then: the client may still finish it.
                Decision::Young(_) => Decision::Keep("upload in flight"),
                d => d,
            }
        }
        Some(_) => Decision::Keep("referenced by its segment"),
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tally {
    pub objects: u64,
    pub bytes: u64,
}

impl Tally {
    fn add(&mut self, bytes: u64) {
        self.objects += 1;
        self.bytes += bytes;
    }
}

/// Counters of one run, stored in `storage_runs.stats`. The maps are
/// keyed by [`Reason::as_str`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RunStats {
    /// Everything listed under `uploads/`.
    pub uploads: Tally,
    /// Segment files listed under `verified/`.
    pub verified_video: Tally,
    /// Events files listed under `verified/`.
    pub verified_events: Tally,
    /// Listed under either prefix with a key this server does not write.
    /// Never touched.
    pub unknown: Tally,
    /// Multipart uploads in progress under `uploads/`.
    pub multipart_uploads: u64,
    /// Found removable in this run (in a dry run: what would be removed).
    /// For aborted uploads the bytes are those of their parts.
    pub eligible: BTreeMap<String, Tally>,
    /// Removed in this run and confirmed by storage. Empty in a dry run.
    pub removed: BTreeMap<String, Tally>,
    /// Garbage that is not old enough yet.
    pub young: BTreeMap<String, Tally>,
    /// Verified segments with an object that is not in the bucket.
    pub missing: u64,
    /// Removable by the listing, but not any more when looked at again
    /// under the row lock.
    pub rechecked_kept: u64,
    /// Deletes or aborts that storage refused. A later run retries.
    pub errors: u64,
    /// The run stopped removing things at `max_deletes`; the counts above
    /// are then lower bounds.
    pub limit_reached: bool,
}

impl RunStats {
    fn tally(map: &mut BTreeMap<String, Tally>, reason: Reason, bytes: u64) {
        map.entry(reason.as_str().to_owned())
            .or_default()
            .add(bytes);
    }

    /// Objects removed for `reason`.
    pub fn removed_objects(&self, reason: Reason) -> u64 {
        self.removed.get(reason.as_str()).map_or(0, |t| t.objects)
    }

    /// Objects found removable for `reason`.
    pub fn eligible_objects(&self, reason: Reason) -> u64 {
        self.eligible.get(reason.as_str()).map_or(0, |t| t.objects)
    }

    pub fn removed_total(&self) -> u64 {
        self.removed.values().map(|t| t.objects).sum()
    }

    pub fn eligible_total(&self) -> u64 {
        self.eligible.values().map(|t| t.objects).sum()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct RunReport {
    pub run_id: i64,
    pub mode: Mode,
    pub stats: RunStats,
}

#[derive(Debug, Clone, PartialEq)]
pub enum RunOutcome {
    Ran(RunReport),
    /// Another instance holds the job lock.
    Busy,
    /// The last run started less than one interval ago.
    NotDue,
    /// `SEGCAP_STORAGE_JOB=off`.
    Off,
}

/// The job lock: a session-level advisory lock on a connection of its
/// own, taken out of the pool. Dropping it closes the connection, which
/// releases the lock, so no path (error, panic, cancelled task, dead
/// process) can leave the lock behind.
struct RunLock {
    conn: PgConnection,
}

impl RunLock {
    async fn try_acquire(db: &sqlx::PgPool) -> sqlx::Result<Option<Self>> {
        let mut conn = db.acquire().await?.detach();
        let got: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
            .bind(LOCK_KEY)
            .fetch_one(&mut conn)
            .await?;
        if got {
            Ok(Some(Self { conn }))
        } else {
            let _ = conn.close().await;
            Ok(None)
        }
    }

    /// The lock lives as long as its connection does. If the connection
    /// is gone the run must stop: another instance may have started.
    async fn check(&mut self) -> anyhow::Result<()> {
        sqlx::query("SELECT 1")
            .execute(&mut self.conn)
            .await
            .context("the storage job lost its lock connection")?;
        Ok(())
    }

    async fn release(mut self) {
        let _ = sqlx::query("SELECT pg_advisory_unlock($1)")
            .bind(LOCK_KEY)
            .execute(&mut self.conn)
            .await;
        let _ = self.conn.close().await;
    }
}

/// Run the job if it is enabled and due. Called periodically by every
/// instance (see [`spawn`]).
pub async fn run_due(state: &AppState) -> anyhow::Result<RunOutcome> {
    let cfg = &state.config.storage;
    let mode = match cfg.mode {
        StorageJobMode::Off => return Ok(RunOutcome::Off),
        StorageJobMode::DryRun => Mode::DryRun,
        StorageJobMode::Enforce => Mode::Enforce,
    };
    run_if_due(state, mode, &Policy::from(cfg), cfg.interval).await
}

/// Run the job now, whatever the interval says. Still one run at a time.
pub async fn run_now(state: &AppState, mode: Mode, policy: &Policy) -> anyhow::Result<RunOutcome> {
    run(state, mode, policy, None, &CancellationToken::new()).await
}

/// Run the job unless a run (by any instance) started less than
/// `interval` ago.
pub async fn run_if_due(
    state: &AppState,
    mode: Mode,
    policy: &Policy,
    interval: Duration,
) -> anyhow::Result<RunOutcome> {
    run(
        state,
        mode,
        policy,
        Some(interval),
        &CancellationToken::new(),
    )
    .await
}

async fn run(
    state: &AppState,
    mode: Mode,
    policy: &Policy,
    interval: Option<Duration>,
    shutdown: &CancellationToken,
) -> anyhow::Result<RunOutcome> {
    let Some(mut lock) = RunLock::try_acquire(&state.db).await? else {
        return Ok(RunOutcome::Busy);
    };
    // Under the lock: of two instances that find the job due at the same
    // moment, the second sees the first one's row here.
    if let Some(interval) = interval {
        let recent: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM storage_runs
                             WHERE started_at > now() - make_interval(secs => $1))",
        )
        .bind(interval.as_secs_f64())
        .fetch_one(&mut lock.conn)
        .await?;
        if recent {
            lock.release().await;
            return Ok(RunOutcome::NotDue);
        }
    }
    let run_id: i64 =
        sqlx::query_scalar("INSERT INTO storage_runs (mode) VALUES ($1) RETURNING id")
            .bind(mode.as_str())
            .fetch_one(&mut lock.conn)
            .await?;
    let mut cx = Cx {
        state,
        mode,
        policy,
        run_id,
        stats: RunStats::default(),
        budget: policy.max_deletes,
        lock,
        shutdown,
    };
    let result = cx.passes().await;
    let error = result.as_ref().err().map(|e| format!("{e:#}"));
    let stats = cx.stats;
    sqlx::query(
        "UPDATE storage_runs SET finished_at = now(), stats = $2, error = $3 WHERE id = $1",
    )
    .bind(run_id)
    .bind(sqlx::types::Json(&stats))
    .bind(&error)
    .execute(&state.db)
    .await?;
    cx.lock.release().await;
    state.metrics.storage_run(&stats, error.is_none());
    state.usage_cache.invalidate();
    tracing::info!(
        run = run_id,
        mode = mode.as_str(),
        eligible = stats.eligible_total(),
        removed = stats.removed_total(),
        missing = stats.missing,
        errors = stats.errors,
        limit_reached = stats.limit_reached,
        error = ?error,
        "storage job run finished"
    );
    result?;
    Ok(RunOutcome::Ran(RunReport {
        run_id,
        mode,
        stats,
    }))
}

/// Start the periodic job. `None` when it is off.
pub fn spawn(state: &AppState, shutdown: CancellationToken) -> Option<JoinHandle<()>> {
    let cfg = &state.config.storage;
    let mode = match cfg.mode {
        StorageJobMode::Off => return None,
        StorageJobMode::DryRun => Mode::DryRun,
        StorageJobMode::Enforce => Mode::Enforce,
    };
    let state = state.clone();
    let poll = POLL.min(cfg.interval);
    Some(tokio::spawn(async move {
        tracing::info!(mode = mode.as_str(), "storage job enabled");
        // Instances started together do not all ask at the same moment.
        let mut wait = poll.mul_f64(rand::random::<f64>());
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = tokio::time::sleep(wait) => {}
            }
            wait = poll;
            let cfg = &state.config.storage;
            let policy = Policy::from(cfg);
            match run(&state, mode, &policy, Some(cfg.interval), &shutdown).await {
                Ok(_) => {}
                Err(e) => {
                    tracing::error!(error = %format!("{e:#}"), "storage job run failed")
                }
            }
        }
    }))
}

struct Cx<'a> {
    state: &'a AppState,
    mode: Mode,
    policy: &'a Policy,
    run_id: i64,
    stats: RunStats,
    /// Removals this run may still do.
    budget: u64,
    lock: RunLock,
    shutdown: &'a CancellationToken,
}

/// An object (or upload) and whose it is, for the audit trail.
#[derive(Clone, Copy)]
struct Subject<'a> {
    key: &'a str,
    upload_id: Option<&'a str>,
    bytes: Option<u64>,
    session: Uuid,
    index: u32,
    device: Option<Uuid>,
}

#[derive(sqlx::FromRow)]
struct SegDbRow {
    idx: i32,
    state: String,
    upload_id: Option<String>,
    row_age: f64,
    verified_age: Option<f64>,
    video_expired: bool,
    events_expired: bool,
    size_bytes: Option<i64>,
    events_size: Option<i64>,
}

const SEG_FACTS: &str = "idx, state, upload_id,
        extract(epoch FROM now() - updated_at)::FLOAT8 AS row_age,
        extract(epoch FROM now() - verified_at)::FLOAT8 AS verified_age,
        video_expired_at IS NOT NULL AS video_expired,
        events_expired_at IS NOT NULL AS events_expired,
        size_bytes, events_size";

fn secs(v: f64) -> Duration {
    Duration::from_secs_f64(v.max(0.0))
}

impl From<SegDbRow> for SegFacts {
    fn from(r: SegDbRow) -> Self {
        Self {
            state: r.state,
            upload_id: r.upload_id,
            row_age: secs(r.row_age),
            verified_age: r.verified_age.map(secs),
            video_expired: r.video_expired,
            events_expired: r.events_expired,
            size_bytes: r.size_bytes.map(|n| n.max(0) as u64),
            events_size: r.events_size.map(|n| n.max(0) as u64),
        }
    }
}

/// Time since `t`, by the database clock. `None` if `t` is unknown; zero
/// if `t` is in the future.
fn age_at(now: DateTime<Utc>, t: Option<DateTime<Utc>>) -> Option<Duration> {
    Some((now - t?).to_std().unwrap_or(Duration::ZERO))
}

/// What the database says about a session, read once per group of
/// listed objects.
struct SessionView {
    exists: bool,
    device: Option<Uuid>,
    now: DateTime<Utc>,
    segs: HashMap<u32, SegFacts>,
}

impl<'a> Cx<'a> {
    async fn passes(&mut self) -> anyhow::Result<()> {
        self.multipart_pass().await?;
        self.object_pass(UPLOADS_PREFIX).await?;
        self.object_pass(VERIFIED_PREFIX).await?;
        self.retention_pass(FileKind::Video).await?;
        self.retention_pass(FileKind::Events).await?;
        Ok(())
    }

    /// Between pages: stop if the server is shutting down or the lock
    /// connection is gone.
    async fn checkpoint(&mut self) -> anyhow::Result<()> {
        if self.shutdown.is_cancelled() {
            anyhow::bail!("interrupted by shutdown");
        }
        self.lock.check().await
    }

    /// Take one removal from the run's budget. `false`: the cap is
    /// reached and nothing more is removed in this run.
    fn take_budget(&mut self) -> bool {
        if self.budget == 0 {
            self.stats.limit_reached = true;
            return false;
        }
        self.budget -= 1;
        true
    }

    async fn session_view(
        &self,
        session: Uuid,
        indexes: Option<&[i32]>,
    ) -> sqlx::Result<SessionView> {
        let db = &self.state.db;
        let (now, device): (DateTime<Utc>, Option<Uuid>) =
            sqlx::query_as("SELECT now(), (SELECT device_id FROM sessions WHERE id = $1)")
                .bind(session)
                .fetch_one(db)
                .await?;
        let rows: Vec<SegDbRow> = match indexes {
            Some(indexes) => {
                sqlx::query_as(&format!(
                    "SELECT {SEG_FACTS} FROM segments WHERE session_id = $1 AND idx = ANY($2)"
                ))
                .bind(session)
                .bind(indexes)
                .fetch_all(db)
                .await?
            }
            None => {
                sqlx::query_as(&format!(
                    "SELECT {SEG_FACTS} FROM segments WHERE session_id = $1"
                ))
                .bind(session)
                .fetch_all(db)
                .await?
            }
        };
        Ok(SessionView {
            exists: device.is_some(),
            device,
            now,
            segs: rows
                .into_iter()
                .map(|r| (r.idx as u32, SegFacts::from(r)))
                .collect(),
        })
    }

    /// Write an audit row. `None`: the same dry-run finding or `missing`
    /// observation is already on record.
    async fn audit(
        &self,
        db: impl sqlx::PgExecutor<'_>,
        action: &str,
        reason: Reason,
        s: &Subject<'_>,
        dry_run: bool,
    ) -> sqlx::Result<Option<i64>> {
        sqlx::query_scalar(
            "INSERT INTO storage_audit (run_id, action, reason, object_key, upload_id, bytes,
                                        session_id, idx, device_id, dry_run)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
             ON CONFLICT (object_key, action, reason, (COALESCE(upload_id, '')))
                   WHERE dry_run OR action = 'missing' DO NOTHING
             RETURNING id",
        )
        .bind(self.run_id)
        .bind(action)
        .bind(reason.as_str())
        .bind(s.key)
        .bind(s.upload_id)
        .bind(s.bytes.map(|b| b as i64))
        .bind(s.session)
        .bind(s.index as i32)
        .bind(s.device)
        .bind(dry_run)
        .fetch_optional(db)
        .await
    }

    async fn audit_done(&self, id: Option<i64>) -> sqlx::Result<()> {
        if let Some(id) = id {
            sqlx::query("UPDATE storage_audit SET completed_at = now() WHERE id = $1")
                .bind(id)
                .execute(&self.state.db)
                .await?;
        }
        Ok(())
    }

    async fn audit_failed(&self, id: Option<i64>, err: &anyhow::Error) {
        if let Some(id) = id {
            let _ = sqlx::query("UPDATE storage_audit SET detail = $2 WHERE id = $1")
                .bind(id)
                .bind(format!("{err:#}"))
                .execute(&self.state.db)
                .await;
        }
    }

    // ---- 1. multipart uploads -------------------------------------------

    async fn multipart_pass(&mut self) -> anyhow::Result<()> {
        let mut marker = None;
        loop {
            self.checkpoint().await?;
            let (uploads, next) = self
                .state
                .storage
                .list_multipart_uploads(UPLOADS_PREFIX, marker)
                .await?;
            for u in uploads {
                self.stats.multipart_uploads += 1;
                // Only segment files are uploaded in parts.
                let Some(parsed) = parse_key(&u.key).filter(|p| p.kind == FileKind::Video) else {
                    continue;
                };
                let session = parsed.session.0;
                let view = self
                    .session_view(session, Some(&[parsed.index as i32]))
                    .await?;
                let decision = decide_multipart(
                    view.exists,
                    view.segs.get(&parsed.index),
                    &u.upload_id,
                    age_at(view.now, u.initiated),
                    self.policy,
                );
                let reason = match decision {
                    Decision::Keep(_) => continue,
                    Decision::Young(reason) => {
                        RunStats::tally(&mut self.stats.young, reason, 0);
                        continue;
                    }
                    Decision::Remove(reason) => reason,
                };
                if !self.take_budget() {
                    continue;
                }
                let bytes = self
                    .state
                    .storage
                    .multipart_bytes(&u.key, &u.upload_id)
                    .await
                    .ok()
                    .flatten();
                let subject = Subject {
                    key: &u.key,
                    upload_id: Some(&u.upload_id),
                    bytes,
                    session,
                    index: parsed.index,
                    device: view.device,
                };
                RunStats::tally(&mut self.stats.eligible, reason, bytes.unwrap_or(0));
                match self.mode {
                    Mode::DryRun => {
                        self.audit(&self.state.db, "abort", reason, &subject, true)
                            .await?;
                    }
                    Mode::Enforce => tokio::time::timeout(
                        GUARD_TIMEOUT,
                        self.abort_guarded(&subject, &u.upload_id, u.initiated, reason),
                    )
                    .await
                    .context("a guarded abort took too long")??,
                }
            }
            match next {
                Some(n) => marker = Some(n),
                None => return Ok(()),
            }
        }
    }

    /// Abort one upload, after deciding again under the row locks. The
    /// segment row is not changed: if a `complete` wins the race in
    /// storage, the abort fails and the upload stands; if the abort wins,
    /// `complete` answers `upload_expired` and the client starts over.
    async fn abort_guarded(
        &mut self,
        s: &Subject<'_>,
        upload_id: &str,
        initiated: Option<DateTime<Utc>>,
        reason: Reason,
    ) -> anyhow::Result<()> {
        let mut tx = self.state.db.begin().await?;
        let exists = crate::watermark::lock_session(&mut tx, s.session).await?;
        let (seg, now) = locked_segment(&mut tx, s.session, s.index).await?;
        let age = age_at(now, initiated);
        if decide_multipart(exists, seg.as_ref(), upload_id, age, self.policy)
            != Decision::Remove(reason)
        {
            self.stats.rechecked_kept += 1;
            return Ok(());
        }
        let audit = self
            .audit(&self.state.db, "abort", reason, s, false)
            .await?;
        match self
            .state
            .storage
            .try_abort_multipart(s.key, upload_id)
            .await
        {
            Ok(()) => {
                self.audit_done(audit).await?;
                RunStats::tally(&mut self.stats.removed, reason, s.bytes.unwrap_or(0));
                tracing::info!(
                    key = s.key,
                    upload_id,
                    reason = reason.as_str(),
                    "multipart upload aborted"
                );
            }
            Err(e) => {
                self.stats.errors += 1;
                self.audit_failed(audit, &e).await;
                tracing::warn!(key = s.key, error = %format!("{e:#}"), "abort failed; a later run retries");
            }
        }
        tx.rollback().await?;
        Ok(())
    }

    // ---- 2 and 3. objects ------------------------------------------------

    /// Walk one key space. Keys sort by session, so the listing is cut
    /// into one group per session and each group is judged against that
    /// session's rows: memory is bounded by the largest session.
    async fn object_pass(&mut self, prefix: &'static str) -> anyhow::Result<()> {
        let verified = prefix == VERIFIED_PREFIX;
        let mut seen = HashSet::new();
        let mut group: Vec<(ListedObject, ParsedKey)> = Vec::new();
        let mut token = None;
        loop {
            self.checkpoint().await?;
            let (objects, next) = self.state.storage.list_objects(prefix, token).await?;
            for obj in objects {
                let Some(parsed) = parse_key(&obj.key).filter(|p| p.tag.is_some() == verified)
                else {
                    self.stats.unknown.add(obj.size);
                    continue;
                };
                match (verified, parsed.kind) {
                    (false, _) => self.stats.uploads.add(obj.size),
                    (true, FileKind::Video) => self.stats.verified_video.add(obj.size),
                    (true, FileKind::Events) => self.stats.verified_events.add(obj.size),
                }
                if group
                    .first()
                    .is_some_and(|(_, p)| p.session != parsed.session)
                {
                    let done = std::mem::take(&mut group);
                    seen.insert(done[0].1.session.0);
                    self.judge_group(done[0].1.session.0, &done, verified)
                        .await?;
                }
                group.push((obj, parsed));
            }
            match next {
                Some(t) => token = Some(t),
                None => break,
            }
        }
        if let Some((_, first)) = group.first() {
            let session = first.session.0;
            seen.insert(session);
            self.judge_group(session, &group, verified).await?;
        }
        if verified {
            self.sessions_without_objects(&seen).await?;
        }
        Ok(())
    }

    async fn judge_group(
        &mut self,
        session: Uuid,
        group: &[(ListedObject, ParsedKey)],
        verified: bool,
    ) -> anyhow::Result<()> {
        // For `verified/` every row of the session is read: the same rows
        // tell which objects should be there.
        let indexes: Vec<i32> = group.iter().map(|(_, p)| p.index as i32).collect();
        let view = self
            .session_view(session, (!verified).then_some(indexes.as_slice()))
            .await?;
        for (obj, parsed) in group {
            let age = age_at(view.now, obj.last_modified);
            let seg = view.segs.get(&parsed.index);
            let decision = match &parsed.tag {
                Some(tag) => {
                    decide_verified_object(view.exists, seg, parsed.kind, tag, age, self.policy)
                }
                None => decide_upload_object(view.exists, seg, age, self.policy),
            };
            let reason = match decision {
                Decision::Keep(_) => continue,
                Decision::Young(reason) => {
                    RunStats::tally(&mut self.stats.young, reason, obj.size);
                    continue;
                }
                Decision::Remove(reason) => reason,
            };
            if !self.take_budget() {
                continue;
            }
            RunStats::tally(&mut self.stats.eligible, reason, obj.size);
            let subject = Subject {
                key: &obj.key,
                upload_id: None,
                bytes: Some(obj.size),
                session,
                index: parsed.index,
                device: view.device,
            };
            match self.mode {
                Mode::DryRun => {
                    self.audit(&self.state.db, "delete", reason, &subject, true)
                        .await?;
                }
                Mode::Enforce => tokio::time::timeout(
                    GUARD_TIMEOUT,
                    self.delete_guarded(&subject, parsed, reason),
                )
                .await
                .context("a guarded delete took too long")??,
            }
        }
        if verified && view.exists {
            let listed: HashSet<&str> = group.iter().map(|(o, _)| o.key.as_str()).collect();
            self.note_missing(session, &view, &listed).await?;
        }
        Ok(())
    }

    /// Delete one object, after deciding again under the row locks with
    /// the object's current modification time.
    async fn delete_guarded(
        &mut self,
        s: &Subject<'_>,
        parsed: &ParsedKey,
        reason: Reason,
    ) -> anyhow::Result<()> {
        let storage = &self.state.storage;
        let mut tx = self.state.db.begin().await?;
        let exists = crate::watermark::lock_session(&mut tx, s.session).await?;
        let (seg, now) = locked_segment(&mut tx, s.session, s.index).await?;
        let Some(head) = storage.head(s.key).await? else {
            // Already gone.
            self.stats.rechecked_kept += 1;
            return Ok(());
        };
        let age = age_at(now, head.last_modified);
        let decision = match &parsed.tag {
            Some(tag) => {
                decide_verified_object(exists, seg.as_ref(), parsed.kind, tag, age, self.policy)
            }
            None => decide_upload_object(exists, seg.as_ref(), age, self.policy),
        };
        let mut confirmed = decision == Decision::Remove(reason);
        if confirmed && reason == Reason::VerifiedOriginal {
            // The original goes only while the copy that is served (or
            // that retention expired on purpose) is accounted for.
            confirmed = match seg.as_ref() {
                Some(seg) => self.copy_accounted_for(parsed, seg).await?,
                None => false,
            };
        }
        if !confirmed {
            self.stats.rechecked_kept += 1;
            return Ok(());
        }
        let subject = Subject {
            bytes: Some(head.size),
            ..*s
        };
        let audit = self
            .audit(&self.state.db, "delete", reason, &subject, false)
            .await?;
        match storage.try_delete(s.key).await {
            Ok(()) => {
                self.audit_done(audit).await?;
                RunStats::tally(&mut self.stats.removed, reason, head.size);
                tracing::info!(
                    key = s.key,
                    bytes = head.size,
                    reason = reason.as_str(),
                    "object deleted"
                );
            }
            Err(e) => {
                self.stats.errors += 1;
                self.audit_failed(audit, &e).await;
                tracing::warn!(key = s.key, error = %format!("{e:#}"), "delete failed; a later run retries");
            }
        }
        // Nothing was written in it: the transaction only held the locks.
        tx.rollback().await?;
        Ok(())
    }

    /// Whether the verified copy that replaces an uploaded original is
    /// in the bucket with the registered size, or was expired by
    /// retention.
    async fn copy_accounted_for(&self, parsed: &ParsedKey, seg: &SegFacts) -> anyhow::Result<bool> {
        let Some(upload_id) = seg.upload_id.as_deref() else {
            return Ok(false);
        };
        let (key, expired, size) = match parsed.kind {
            FileKind::Video => (
                verified_segment_key(parsed.session, parsed.index, upload_id),
                seg.video_expired,
                seg.size_bytes,
            ),
            FileKind::Events => (
                verified_events_key(parsed.session, parsed.index, upload_id),
                seg.events_expired,
                seg.events_size,
            ),
        };
        if expired {
            return Ok(true);
        }
        let copy = self.state.storage.head(&key).await?;
        Ok(copy.is_some_and(|c| Some(c.size) == size))
    }

    /// Verified segments of `session` whose object was not listed. Only
    /// verdicts older than `orphan_min_age` count: a segment verified
    /// while the listing ran is not missing.
    async fn note_missing(
        &mut self,
        session: Uuid,
        view: &SessionView,
        listed: &HashSet<&str>,
    ) -> anyhow::Result<()> {
        let sid = SessionId(session);
        for (&index, seg) in &view.segs {
            let settled = seg
                .verified_age
                .is_some_and(|a| a >= self.policy.orphan_min_age);
            let (Some(upload_id), true) =
                (seg.upload_id.as_deref(), seg.state == "verified" && settled)
            else {
                continue;
            };
            let expected = [
                (
                    !seg.video_expired,
                    verified_segment_key(sid, index, upload_id),
                    Reason::MissingVideo,
                    seg.size_bytes,
                ),
                (
                    !seg.events_expired,
                    verified_events_key(sid, index, upload_id),
                    Reason::MissingEvents,
                    seg.events_size,
                ),
            ];
            for (wanted, key, reason, bytes) in expected {
                if !wanted || listed.contains(key.as_str()) {
                    continue;
                }
                // The listing is not a snapshot: ask for this one key.
                if self.state.storage.head(&key).await?.is_some() {
                    continue;
                }
                self.stats.missing += 1;
                let subject = Subject {
                    key: &key,
                    upload_id: None,
                    bytes,
                    session,
                    index,
                    device: view.device,
                };
                let first = self
                    .audit(&self.state.db, "missing", reason, &subject, false)
                    .await?;
                if first.is_some() {
                    tracing::error!(%session, index, key, "a verified segment's object is not in the bucket");
                }
            }
        }
        Ok(())
    }

    /// Sessions that account for stored bytes but had no object listed
    /// under `verified/` at all.
    async fn sessions_without_objects(&mut self, seen: &HashSet<Uuid>) -> anyhow::Result<()> {
        let mut after = Uuid::nil();
        loop {
            self.checkpoint().await?;
            let ids: Vec<Uuid> = sqlx::query_scalar(
                "SELECT id FROM sessions
                  WHERE (stored_video_bytes > 0 OR stored_events_bytes > 0) AND id > $1
                  ORDER BY id LIMIT 1000",
            )
            .bind(after)
            .fetch_all(&self.state.db)
            .await?;
            let Some(last) = ids.last() else {
                return Ok(());
            };
            after = *last;
            for id in ids {
                if seen.contains(&id) {
                    continue;
                }
                let view = self.session_view(id, None).await?;
                self.note_missing(id, &view, &HashSet::new()).await?;
            }
        }
    }

    // ---- 4. retention ----------------------------------------------------

    async fn retention_pass(&mut self, kind: FileKind) -> anyhow::Result<()> {
        let (window, column, size, reason) = match kind {
            FileKind::Video => (
                self.policy.retention_video,
                "video_expired_at",
                "size_bytes",
                Reason::ExpiredVideo,
            ),
            FileKind::Events => (
                self.policy.retention_events,
                "events_expired_at",
                "events_size",
                Reason::ExpiredEvents,
            ),
        };
        // No window, no retention: the default.
        let Some(window) = window else {
            return Ok(());
        };
        // Oldest verdict first, by the retention index. Only segments the
        // processed watermark has passed: what a consumer of the feed has
        // not been offered yet is never expired.
        let select = format!(
            "SELECT g.session_id, g.idx, g.upload_id, g.{size} AS bytes, g.verified_at,
                    s.device_id
               FROM segments g JOIN sessions s ON s.id = g.session_id
              WHERE g.state = 'verified' AND g.{column} IS NULL
                AND g.verified_at < now() - make_interval(secs => $1)
                AND g.idx < s.final_through AND g.upload_id IS NOT NULL
                AND ($2::TIMESTAMPTZ IS NULL
                     OR (g.verified_at, g.session_id, g.idx) > ($2, $3, $4))
              ORDER BY g.verified_at, g.session_id, g.idx LIMIT 500"
        );
        type Row = (Uuid, i32, String, Option<i64>, DateTime<Utc>, Uuid);
        let mut cursor: Option<(DateTime<Utc>, Uuid, i32)> = None;
        loop {
            self.checkpoint().await?;
            let rows: Vec<Row> = sqlx::query_as(&select)
                .bind(window.as_secs_f64())
                .bind(cursor.map(|c| c.0))
                .bind(cursor.map(|c| c.1).unwrap_or_default())
                .bind(cursor.map(|c| c.2).unwrap_or_default())
                .fetch_all(&self.state.db)
                .await?;
            let Some(last) = rows.last() else {
                return Ok(());
            };
            cursor = Some((last.4, last.0, last.1));
            for (session, idx, upload_id, bytes, _, device) in rows {
                if !self.take_budget() {
                    return Ok(());
                }
                let index = idx as u32;
                let sid = SessionId(session);
                let key = match kind {
                    FileKind::Video => verified_segment_key(sid, index, &upload_id),
                    FileKind::Events => verified_events_key(sid, index, &upload_id),
                };
                let bytes = bytes.map(|b| b.max(0) as u64);
                let subject = Subject {
                    key: &key,
                    upload_id: None,
                    bytes,
                    session,
                    index,
                    device: Some(device),
                };
                RunStats::tally(&mut self.stats.eligible, reason, bytes.unwrap_or(0));
                match self.mode {
                    Mode::DryRun => {
                        self.audit(&self.state.db, "delete", reason, &subject, true)
                            .await?;
                    }
                    Mode::Enforce => {
                        self.expire(&subject, &upload_id, column, window, reason)
                            .await?
                    }
                }
            }
        }
    }

    /// Expire one object: mark the row and write the audit row in one
    /// transaction, then delete the object. If the delete fails the
    /// object is garbage of an expired row, and the next run's object
    /// pass removes it.
    async fn expire(
        &mut self,
        s: &Subject<'_>,
        upload_id: &str,
        column: &str,
        window: Duration,
        reason: Reason,
    ) -> anyhow::Result<()> {
        let mut tx = self.state.db.begin().await?;
        crate::watermark::lock_session(&mut tx, s.session).await?;
        // Every condition again, on the locked row.
        let marked = sqlx::query(&format!(
            "UPDATE segments SET {column} = now()
              WHERE session_id = $1 AND idx = $2 AND state = 'verified'
                AND {column} IS NULL AND upload_id = $3
                AND verified_at < now() - make_interval(secs => $4)
                AND idx < (SELECT final_through FROM sessions WHERE id = $1)"
        ))
        .bind(s.session)
        .bind(s.index as i32)
        .bind(upload_id)
        .bind(window.as_secs_f64())
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if marked != 1 {
            self.stats.rechecked_kept += 1;
            return Ok(());
        }
        let audit = self.audit(&mut *tx, "delete", reason, s, false).await?;
        tx.commit().await?;
        match self.state.storage.try_delete(s.key).await {
            Ok(()) => {
                self.audit_done(audit).await?;
                RunStats::tally(&mut self.stats.removed, reason, s.bytes.unwrap_or(0));
                tracing::info!(
                    key = s.key,
                    reason = reason.as_str(),
                    "object expired by retention"
                );
            }
            Err(e) => {
                self.stats.errors += 1;
                self.audit_failed(audit, &e).await;
                tracing::warn!(key = s.key, error = %format!("{e:#}"), "delete of an expired object failed; a later run retries");
            }
        }
        Ok(())
    }
}

/// Lock a segment row for the rest of the transaction and read it, with
/// the database's clock. The session row must be locked first.
async fn locked_segment(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    session: Uuid,
    index: u32,
) -> sqlx::Result<(Option<SegFacts>, DateTime<Utc>)> {
    let row: Option<SegDbRow> = sqlx::query_as(&format!(
        "SELECT {SEG_FACTS} FROM segments WHERE session_id = $1 AND idx = $2 FOR UPDATE"
    ))
    .bind(session)
    .bind(index as i32)
    .fetch_optional(&mut **tx)
    .await?;
    let now: DateTime<Utc> = sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(&mut **tx)
        .await?;
    Ok((row.map(SegFacts::from), now))
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: Duration = Duration::from_secs(3600);
    const DAY: Duration = Duration::from_secs(86_400);

    fn policy() -> Policy {
        Policy {
            orphan_min_age: DAY,
            multipart_max_age: 7 * DAY,
            failed_grace: 3 * DAY,
            retention_video: None,
            retention_events: None,
            max_deletes: 100,
        }
    }

    fn seg(state: &str, upload: Option<&str>, row_age: Duration) -> SegFacts {
        SegFacts {
            state: state.into(),
            upload_id: upload.map(str::to_owned),
            row_age,
            verified_age: (state == "verified").then_some(row_age),
            video_expired: false,
            events_expired: false,
            size_bytes: Some(10),
            events_size: Some(1),
        }
    }

    const OLD: Option<Duration> = Some(Duration::from_secs(400 * 86_400));

    #[test]
    fn uploads_of_live_segments_are_kept_at_any_age() {
        let p = policy();
        for state in ["pending", "uploaded"] {
            let s = seg(state, Some("u"), 400 * DAY);
            assert!(
                matches!(
                    decide_upload_object(true, Some(&s), OLD, &p),
                    Decision::Keep(_)
                ),
                "{state}"
            );
        }
        // A state this code does not know is not garbage either.
        let s = seg("archived", Some("u"), 400 * DAY);
        assert!(matches!(
            decide_upload_object(true, Some(&s), OLD, &p),
            Decision::Keep(_)
        ));
    }

    #[test]
    fn upload_objects_by_segment_state_and_age() {
        let p = policy();
        use Decision::*;
        use Reason::*;
        // No session, or no row.
        assert_eq!(
            decide_upload_object(false, None, OLD, &p),
            Remove(OrphanUpload)
        );
        assert_eq!(
            decide_upload_object(true, None, OLD, &p),
            Remove(OrphanUpload)
        );
        assert_eq!(
            decide_upload_object(true, None, Some(23 * HOUR), &p),
            Young(OrphanUpload)
        );
        // A row of a session that is gone does not count.
        let v = seg("verified", Some("u"), 2 * DAY);
        assert_eq!(
            decide_upload_object(false, Some(&v), OLD, &p),
            Remove(OrphanUpload)
        );
        // Unknown modification time: never old enough.
        assert_eq!(
            decide_upload_object(true, None, None, &p),
            Young(OrphanUpload)
        );

        assert_eq!(
            decide_upload_object(true, Some(&v), OLD, &p),
            Remove(VerifiedOriginal)
        );
        assert_eq!(
            decide_upload_object(true, Some(&v), Some(HOUR), &p),
            Young(VerifiedOriginal)
        );
        let fresh = seg("verified", Some("u"), HOUR);
        assert_eq!(
            decide_upload_object(true, Some(&fresh), OLD, &p),
            Young(VerifiedOriginal)
        );

        let f = seg("failed", Some("u"), 4 * DAY);
        assert_eq!(
            decide_upload_object(true, Some(&f), OLD, &p),
            Remove(FailedOriginal)
        );
        let f = seg("failed", Some("u"), 2 * DAY);
        assert_eq!(
            decide_upload_object(true, Some(&f), OLD, &p),
            Young(FailedOriginal)
        );

        let l = seg("lost", None, 2 * DAY);
        assert_eq!(
            decide_upload_object(true, Some(&l), OLD, &p),
            Remove(LostOriginal)
        );
        assert_eq!(
            decide_upload_object(true, Some(&l), Some(HOUR), &p),
            Young(LostOriginal)
        );
    }

    #[test]
    fn verified_copies_by_segment_state_and_tag() {
        let p = policy();
        use Decision::*;
        use Reason::*;
        let tag = upload_tag("u");
        let other = upload_tag("older");
        let video = FileKind::Video;

        // The served copies stay, however old.
        let v = seg("verified", Some("u"), 400 * DAY);
        assert!(matches!(
            decide_verified_object(true, Some(&v), video, &tag, OLD, &p),
            Keep(_)
        ));
        // So do the copies a verifier is working on.
        let u = seg("uploaded", Some("u"), 400 * DAY);
        assert!(matches!(
            decide_verified_object(true, Some(&u), video, &tag, OLD, &p),
            Keep(_)
        ));
        // Copies of an upload the row no longer holds.
        for s in [
            &v,
            &u,
            &seg("pending", Some("u"), DAY),
            &seg("lost", None, DAY),
        ] {
            assert_eq!(
                decide_verified_object(true, Some(s), video, &other, OLD, &p),
                Remove(SupersededCopy)
            );
            assert_eq!(
                decide_verified_object(true, Some(s), video, &other, Some(HOUR), &p),
                Young(SupersededCopy)
            );
        }
        let f = seg("failed", Some("u"), 2 * DAY);
        assert_eq!(
            decide_verified_object(true, Some(&f), video, &tag, OLD, &p),
            Remove(FailedCopy)
        );
        assert_eq!(
            decide_verified_object(true, None, video, &tag, OLD, &p),
            Remove(OrphanCopy)
        );
        assert_eq!(
            decide_verified_object(false, Some(&v), video, &tag, OLD, &p),
            Remove(OrphanCopy)
        );
        assert_eq!(
            decide_verified_object(true, None, video, &tag, Some(HOUR), &p),
            Young(OrphanCopy)
        );

        // Expiry is per file.
        let mut e = seg("verified", Some("u"), 400 * DAY);
        e.video_expired = true;
        assert_eq!(
            decide_verified_object(true, Some(&e), video, &tag, OLD, &p),
            Remove(ExpiredVideo)
        );
        assert!(matches!(
            decide_verified_object(true, Some(&e), FileKind::Events, &tag, OLD, &p),
            Keep(_)
        ));
    }

    #[test]
    fn multipart_uploads_by_reference_and_age() {
        let p = policy();
        use Decision::*;
        use Reason::*;
        let pending = seg("pending", Some("u"), 8 * DAY);
        assert_eq!(
            decide_multipart(true, Some(&pending), "u", Some(8 * DAY), &p),
            Remove(StaleMultipart)
        );
        // Old upload, but the client asked about it recently (a resume).
        let resumed = seg("pending", Some("u"), HOUR);
        assert!(matches!(
            decide_multipart(true, Some(&resumed), "u", Some(8 * DAY), &p),
            Keep(_)
        ));
        // Past the orphan age but not the multipart age: still in flight.
        assert!(matches!(
            decide_multipart(true, Some(&pending), "u", Some(2 * DAY), &p),
            Keep(_)
        ));
        assert!(matches!(
            decide_multipart(true, Some(&pending), "u", None, &p),
            Keep(_)
        ));
        // The row moved on to another upload, or there is no row.
        assert_eq!(
            decide_multipart(true, Some(&pending), "other", Some(2 * DAY), &p),
            Remove(UnreferencedMultipart)
        );
        assert_eq!(
            decide_multipart(true, Some(&pending), "other", Some(HOUR), &p),
            Young(UnreferencedMultipart)
        );
        assert_eq!(
            decide_multipart(true, None, "u", Some(2 * DAY), &p),
            Remove(UnreferencedMultipart)
        );
        assert_eq!(
            decide_multipart(false, Some(&pending), "u", Some(2 * DAY), &p),
            Remove(UnreferencedMultipart)
        );
        // Referenced by a row that is past pending: not ours to abort.
        for state in ["uploaded", "verified", "failed"] {
            let s = seg(state, Some("u"), 400 * DAY);
            assert!(
                matches!(decide_multipart(true, Some(&s), "u", OLD, &p), Keep(_)),
                "{state}"
            );
        }
    }

    #[test]
    fn reasons_are_distinct_labels() {
        let labels: HashSet<&str> = Reason::ALL.iter().map(|r| r.as_str()).collect();
        assert_eq!(labels.len(), Reason::ALL.len());
    }
}
