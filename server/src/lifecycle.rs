//! The storage job: reconciles the bucket with the database, removes what
//! nothing needs any more, and enforces retention. `docs/storage.md` is
//! the operator's view of it.
//!
//! One run, in this order:
//!
//! 1. Objects under `verified/` (the server's copies). Kept while they
//!    are the copies of the segment's current upload and the segment is
//!    not `failed`. Deleted when the segment failed, or when retention
//!    already expired them. Objects no row explains (no session or
//!    segment row, or a copy of an upload the segment does not hold) are
//!    deleted only once older than `orphan_copy_min_age`, and only if
//!    the circuit breaker (below) lets them go. The same pass notes
//!    verified segments whose object is not in the bucket (`missing`);
//!    nothing is deleted for those.
//! 2. Multipart uploads in progress under `uploads/`. An upload no row
//!    refers to is aborted once it is older than `orphan_min_age`. An
//!    upload a `pending` segment refers to is aborted only once both the
//!    upload and the segment's last upload start are older than
//!    `multipart_max_age`; the client then starts over, which the upload
//!    protocol already handles.
//! 3. Objects under `uploads/` (what clients wrote). Kept, whatever their
//!    age, while the segment is `pending` or `uploaded`. Deleted when the
//!    segment is `verified` (the verified copy is what is served; it is
//!    checked to exist first), `failed` (after `failed_grace`), `lost`, or
//!    when no session or segment row exists.
//! 4. Retention, only if a window is configured: verified segments that
//!    the session's processed watermark passed longer ago than the
//!    window are marked expired, then their object is deleted. The window
//!    counts from the moment the watermark passed the segment
//!    (`segments.offered_at`), not from the verdict: only from then can a
//!    consumer of the feed fetch the segment, and only from then may the
//!    recorder prune its own copy.
//!
//! Safety rules, each one covered by a test in `server/tests/storage.rs`:
//!
//! - Nothing is deleted from a bucket that is not known to belong to
//!   this database. The bucket carries a marker object ([`MARKER_KEY`])
//!   with the database's deployment id and the number of enforcing runs
//!   it has admitted. An enforcing run that finds another id, a higher
//!   number (the database was restored from an older backup), an
//!   unreadable marker, or no marker in a bucket that holds objects,
//!   runs as a dry run and records the refusal.
//! - A circuit breaker for missing rows. Objects under `verified/`
//!   without a row are rare when things are right and many when the
//!   rows are gone. If their number or their share of `verified/`
//!   exceeds the limits, the run deletes no row-less object at all
//!   (under either prefix) and records the refusal.
//! - Nothing is deleted on the listing alone. Every delete re-reads the
//!   segment row under a lock on the session row and the segment row
//!   (the lock order everywhere), re-reads the object's modification
//!   time, and decides again. Every statement that changes a segment row
//!   needs that row's lock: upload start and complete take the segment
//!   row alone, the verifier's verdict, a tombstone and retention take
//!   the session row first. The job holds both until storage has
//!   answered, so the row cannot change between the decision and the
//!   delete.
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
//!   Postgres itself if the process dies. It needs a direct connection
//!   or a pooler in session mode: behind a transaction-mode pooler the
//!   lock would belong to whichever server connection ran the statement.
//!   The newest `storage_runs` row keeps the interval across instances.
//! - Every delete, abort and expiry writes a `storage_audit` row before
//!   it happens; the row is completed when storage confirmed it. While a
//!   guarded delete holds row locks it uses one pool connection (the
//!   transaction); the audit rows go through the job's own connection.
//! - A shutdown stops the run before its next object.

use crate::config::{AdoptBucket, MarkerState, StorageConfig, StorageJobMode};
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
    pub orphan_copy_min_age: Duration,
    pub max_orphan_copies: u64,
    pub max_orphan_copy_percent: u64,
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
            orphan_copy_min_age: c.orphan_copy_min_age,
            max_orphan_copies: c.max_orphan_copies,
            max_orphan_copy_percent: c.max_orphan_copy_percent,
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

impl Reason {
    /// An object under `verified/` that no row explains. If rows are
    /// missing by mistake, these are recordings: they get the long age
    /// threshold and the circuit breaker.
    pub fn unexplained_copy(self) -> bool {
        matches!(self, Self::OrphanCopy | Self::SupersededCopy)
    }
}

/// Why a run declined to delete. A closed set: a metric label and the
/// `reason` of a `refused` audit row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Refusal {
    /// The bucket holds objects but no deployment marker.
    MarkerAbsent,
    /// The marker could not be read, parsed or written.
    MarkerUnreadable,
    /// The marker names another database.
    MarkerMismatch,
    /// The marker has seen more enforcing runs than this database has
    /// admitted: the database was restored from an older backup.
    DatabaseRewound,
    /// `SEGCAP_STORAGE_ADOPT_BUCKET` names another database, or a marker
    /// state the bucket's marker is not in (the adoption it asked for
    /// has already happened, or the bucket changed since).
    AdoptMismatch,
    /// Too many objects under `verified/` that no row explains.
    OrphanShare,
}

impl Refusal {
    pub const ALL: [Refusal; 6] = [
        Self::MarkerAbsent,
        Self::MarkerUnreadable,
        Self::MarkerMismatch,
        Self::DatabaseRewound,
        Self::AdoptMismatch,
        Self::OrphanShare,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::MarkerAbsent => "marker_absent",
            Self::MarkerUnreadable => "marker_unreadable",
            Self::MarkerMismatch => "marker_mismatch",
            Self::DatabaseRewound => "database_rewound",
            Self::AdoptMismatch => "adopt_mismatch",
            Self::OrphanShare => "orphan_share",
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
        return aged(Reason::OrphanCopy, &[age], p.orphan_copy_min_age);
    };
    let current = seg.upload_id.as_deref().map(upload_tag).as_deref() == Some(tag);
    if !current {
        // Upload ids are never reused, so a copy of another upload can
        // never become the served one.
        // But "another upload" is also what a recording looks like to
        // a database restored from before it: the long threshold.
        return aged(Reason::SupersededCopy, &[age], p.orphan_copy_min_age);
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
    /// Objects and multipart uploads of sessions an administrator's
    /// deletion is still removing (`crate::deletion`). Left to it: not
    /// judged, not counted as unexplained.
    pub being_deleted: u64,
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
    /// Objects under `verified/` that no row explains (no row, or a copy
    /// of an upload the row does not hold), whatever their age.
    pub unexplained_copies: Tally,
    /// Removable, but withheld because the run refused row-less deletes
    /// (`orphan_share` in `refusals`). Keyed like `eligible`; not counted
    /// there.
    pub refused: BTreeMap<String, Tally>,
    /// Why this run declined to delete, if it did ([`Refusal::as_str`]).
    /// A run asked to enforce that was refused by the bucket binding ran
    /// as a dry run.
    pub refusals: Vec<String>,
    /// How the bucket is bound to this database: `bound`,
    /// `unmarked_empty` (no marker and no objects; an enforcing run
    /// writes the marker), `adoptable` (a dry run saw a valid
    /// `SEGCAP_STORAGE_ADOPT_BUCKET`), or a [`Refusal`] label.
    pub binding: String,
    /// What the bucket's marker said when the run looked
    /// ([`MarkerState`] as text): `none`, `unreadable`,
    /// `<deployment id>:<enforce_seq>`, or empty if it could not be read.
    /// It is the second half of `SEGCAP_STORAGE_ADOPT_BUCKET`.
    pub marker: String,
    /// `SEGCAP_STORAGE_ADOPT_BUCKET` was set although the bucket was
    /// already bound to this database: the setting did nothing in this
    /// run and should be removed.
    pub adopt_setting_stale: bool,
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

    /// Objects withheld for `reason` by a refusal.
    pub fn refused_objects(&self, reason: Reason) -> u64 {
        self.refused.get(reason.as_str()).map_or(0, |t| t.objects)
    }

    pub fn refused_by(&self, refusal: Refusal) -> bool {
        self.refusals.iter().any(|r| r == refusal.as_str())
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
    Ran(Box<RunReport>),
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

/// Name of the marker object, at the root of the bucket, outside both key
/// spaces. It says which database the bucket belongs to.
pub const MARKER_KEY: &str = "segcap-deployment.json";

/// The share rule of the circuit breaker ignores this many unexplained
/// copies: one stray object in a bucket of five is not a share of
/// anything.
pub const ORPHAN_SHARE_FLOOR: u64 = 10;

/// Content of the marker object.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Marker {
    /// `storage_deployment.deployment_id` of the database that owns the
    /// bucket.
    pub deployment_id: Uuid,
    /// That database's `enforce_seq` when it last admitted an enforcing
    /// run.
    pub enforce_seq: i64,
}

/// The `storage_deployment` row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Deployment {
    pub id: Uuid,
    pub enforce_seq: i64,
    /// When the storage migration ran: the offer time of segments that
    /// were inside a watermark before then.
    pub created_at: DateTime<Utc>,
    /// This database has already bound a bucket that had no marker on
    /// the word of `SEGCAP_STORAGE_ADOPT_BUCKET`. It does not do that a
    /// second time: see [`binding_of`].
    pub unmarked_adopted: bool,
}

pub async fn deployment(db: impl sqlx::PgExecutor<'_>) -> sqlx::Result<Deployment> {
    let (id, enforce_seq, created_at, unmarked_adopted) = sqlx::query_as(
        "SELECT deployment_id, enforce_seq, created_at, unmarked_adopted_at IS NOT NULL
           FROM storage_deployment",
    )
    .fetch_one(db)
    .await?;
    Ok(Deployment {
        id,
        enforce_seq,
        created_at,
        unmarked_adopted,
    })
}

/// What the marker says about this database, before anything is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Binding {
    /// The marker names this database and is not ahead of it.
    Bound,
    /// No marker, and nothing under either key space: a new bucket.
    UnmarkedEmpty,
    /// The operator confirmed this database owns the bucket.
    Adoptable,
    Refused(Refusal),
}

impl Binding {
    fn as_str(self) -> &'static str {
        match self {
            Self::Bound => "bound",
            Self::UnmarkedEmpty => "unmarked_empty",
            Self::Adoptable => "adoptable",
            Self::Refused(r) => r.as_str(),
        }
    }
}

/// Read the marker and compare. Writes nothing. The second value is
/// what the marker said, `None` if it could not be read at all.
async fn check_binding(
    state: &AppState,
    dep: &Deployment,
    adopt: Option<AdoptBucket>,
) -> (Binding, Option<MarkerState>) {
    let storage = &state.storage;
    let marker = match storage.get_bytes(MARKER_KEY).await {
        Ok(m) => m,
        Err(e) => {
            tracing::warn!(error = %format!("{e:#}"), "the deployment marker could not be read");
            return (Binding::Refused(Refusal::MarkerUnreadable), None);
        }
    };
    let found = match marker.as_deref().map(serde_json::from_slice::<Marker>) {
        None => MarkerState::Absent,
        Some(Ok(m)) => MarkerState::Marker {
            deployment_id: m.deployment_id,
            enforce_seq: m.enforce_seq,
        },
        Some(Err(_)) => MarkerState::Unreadable,
    };
    (binding_of(state, dep, adopt, found).await, Some(found))
}

async fn binding_of(
    state: &AppState,
    dep: &Deployment,
    adopt: Option<AdoptBucket>,
    found: MarkerState,
) -> Binding {
    let storage = &state.storage;
    if let MarkerState::Marker {
        deployment_id,
        enforce_seq,
    } = found
    {
        if deployment_id == dep.id && enforce_seq <= dep.enforce_seq {
            return Binding::Bound;
        }
    }
    // Not bound. An explicit confirmation decides, in either direction:
    // it must name this database and the marker state it replaces. A
    // setting left over from an earlier adoption names a state the
    // marker is no longer in, and confirms nothing.
    //
    // "No marker" is the one state a bucket can be in twice: a marker
    // that is deleted after the adoption reads as absent again. So the
    // database remembers that it adopted an unmarked bucket, and a
    // setting that names "no marker" confirms nothing after that.
    if let Some(adopt) = adopt {
        let spent = found == MarkerState::Absent && dep.unmarked_adopted;
        return if adopt.deployment_id == dep.id && adopt.replacing == found && !spent {
            Binding::Adoptable
        } else {
            Binding::Refused(Refusal::AdoptMismatch)
        };
    }
    match found {
        MarkerState::Unreadable => Binding::Refused(Refusal::MarkerUnreadable),
        MarkerState::Marker { deployment_id, .. } if deployment_id != dep.id => {
            Binding::Refused(Refusal::MarkerMismatch)
        }
        MarkerState::Marker { .. } => Binding::Refused(Refusal::DatabaseRewound),
        MarkerState::Absent => {
            for prefix in [UPLOADS_PREFIX, VERIFIED_PREFIX] {
                match storage.any_under(prefix).await {
                    Ok(false) => {}
                    Ok(true) => return Binding::Refused(Refusal::MarkerAbsent),
                    Err(e) => {
                        tracing::warn!(error = %format!("{e:#}"), "the bucket could not be listed");
                        return Binding::Refused(Refusal::MarkerUnreadable);
                    }
                }
            }
            Binding::UnmarkedEmpty
        }
    }
}

/// Admit an enforcing run: count it in the database, then write the
/// marker with the new count. In this order a marker is never ahead of
/// the database that wrote it, and a database restored from a backup
/// taken before this run is behind the marker.
///
/// `replacing` is the marker an adoption overwrites. The new count is
/// then above that marker's too, so the bucket's marker can never again
/// read as the state the adoption named: an adoption setting works once.
async fn write_marker(
    state: &AppState,
    conn: &mut PgConnection,
    replacing: Option<MarkerState>,
) -> anyhow::Result<()> {
    let floor = match replacing {
        Some(MarkerState::Marker { enforce_seq, .. }) => enforce_seq,
        _ => 0,
    };
    let (deployment_id, enforce_seq): (Uuid, i64) = sqlx::query_as(
        "UPDATE storage_deployment SET enforce_seq = GREATEST(enforce_seq, $1) + 1
         RETURNING deployment_id, enforce_seq",
    )
    .bind(floor)
    .fetch_one(&mut *conn)
    .await?;
    let marker = Marker {
        deployment_id,
        enforce_seq,
    };
    state
        .storage
        .put_bytes(MARKER_KEY, "application/json", serde_json::to_vec(&marker)?)
        .await
}

/// Bind the bucket to this database on the operator's word: write the
/// marker whatever the bucket holds or its marker says. `deployment_id`
/// must be this database's (`GET /v1/storage` shows it); that is the
/// check that the operator is looking at the database they mean. The job
/// does the same, once, when `SEGCAP_STORAGE_ADOPT_BUCKET` names this
/// database and the marker state the bucket is in.
pub async fn adopt_bucket(state: &AppState, deployment_id: Uuid) -> anyhow::Result<()> {
    let mut conn = state.db.acquire().await?;
    let dep = deployment(&mut *conn).await?;
    anyhow::ensure!(
        dep.id == deployment_id,
        "{deployment_id} is not the deployment id of this database"
    );
    let replacing = match state.storage.get_bytes(MARKER_KEY).await? {
        None => MarkerState::Absent,
        Some(bytes) => match serde_json::from_slice::<Marker>(&bytes) {
            Ok(m) => MarkerState::Marker {
                deployment_id: m.deployment_id,
                enforce_seq: m.enforce_seq,
            },
            Err(_) => MarkerState::Unreadable,
        },
    };
    write_marker(state, &mut conn, Some(replacing)).await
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
    let policy = Policy::from(cfg);
    let ask = Ask {
        mode,
        policy: &policy,
        interval: Some(cfg.interval),
        adopt: cfg.adopt_bucket,
    };
    run(state, ask, &CancellationToken::new()).await
}

/// Run the job now, whatever the interval says. Still one run at a time.
/// An enforcing run that the bucket binding refuses runs as a dry run
/// (see [`RunStats::refusals`] and [`RunReport::mode`]).
pub async fn run_now(state: &AppState, mode: Mode, policy: &Policy) -> anyhow::Result<RunOutcome> {
    run_until(state, mode, policy, &CancellationToken::new()).await
}

/// [`run_now`], stopping before the next object once `shutdown` is
/// cancelled. The run then ends with an error; what it did is recorded.
pub async fn run_until(
    state: &AppState,
    mode: Mode,
    policy: &Policy,
    shutdown: &CancellationToken,
) -> anyhow::Result<RunOutcome> {
    let ask = Ask {
        mode,
        policy,
        interval: None,
        adopt: None,
    };
    run(state, ask, shutdown).await
}

/// Run the job unless a run (by any instance) started less than
/// `interval` ago.
pub async fn run_if_due(
    state: &AppState,
    mode: Mode,
    policy: &Policy,
    interval: Duration,
) -> anyhow::Result<RunOutcome> {
    let ask = Ask {
        mode,
        policy,
        interval: Some(interval),
        adopt: None,
    };
    run(state, ask, &CancellationToken::new()).await
}

/// What a caller asks of one run.
#[derive(Clone, Copy)]
struct Ask<'a> {
    mode: Mode,
    policy: &'a Policy,
    interval: Option<Duration>,
    adopt: Option<AdoptBucket>,
}

async fn started_within(db: impl sqlx::PgExecutor<'_>, interval: Duration) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM storage_runs
                         WHERE started_at > now() - make_interval(secs => $1))",
    )
    .bind(interval.as_secs_f64())
    .fetch_one(db)
    .await
}

async fn run(
    state: &AppState,
    ask: Ask<'_>,
    shutdown: &CancellationToken,
) -> anyhow::Result<RunOutcome> {
    let Ask {
        mode: asked,
        policy,
        interval,
        adopt,
    } = ask;
    // The common answer, without a connection of its own: every instance
    // asks once a minute, and the lock needs a dedicated connection that
    // is opened and closed around it.
    if let Some(interval) = interval {
        if started_within(&state.db, interval).await? {
            return Ok(RunOutcome::NotDue);
        }
    }
    let Some(mut lock) = RunLock::try_acquire(&state.db).await? else {
        return Ok(RunOutcome::Busy);
    };
    // Again under the lock: of two instances that find the job due at the
    // same moment, the second sees the first one's row here.
    if let Some(interval) = interval {
        if started_within(&mut lock.conn, interval).await? {
            lock.release().await;
            return Ok(RunOutcome::NotDue);
        }
    }
    let dep = deployment(&mut lock.conn).await?;
    let mut stats = RunStats::default();
    // Nothing is deleted from a bucket that is not known to belong to
    // this database: the run then only reports.
    let mut mode = asked;
    let mut refusal = None;
    let (binding, marker) = check_binding(state, &dep, adopt).await;
    stats.binding = binding.as_str().to_owned();
    stats.marker = marker.map(|m| m.to_string()).unwrap_or_default();
    if binding == Binding::Bound && adopt.is_some() {
        // Said on every run, in either mode, until the setting is gone:
        // it has done its work, and what it names is in the past.
        stats.adopt_setting_stale = true;
        tracing::warn!(
            deployment_id = %dep.id,
            "SEGCAP_STORAGE_ADOPT_BUCKET is still set although the bucket is bound to this \
             database; it adopts nothing any more: remove the setting"
        );
    }
    match (asked, binding) {
        (Mode::DryRun, _) => {}
        (Mode::Enforce, Binding::Refused(r)) => refusal = Some(r),
        (Mode::Enforce, b) => {
            let replacing = (b == Binding::Adoptable).then_some(marker).flatten();
            if b == Binding::Adoptable {
                tracing::warn!(
                    deployment_id = %dep.id,
                    replacing = %stats.marker,
                    "binding the bucket to this database as SEGCAP_STORAGE_ADOPT_BUCKET says; \
                     remove the setting now"
                );
            }
            match write_marker(state, &mut lock.conn, replacing).await {
                Ok(()) => {
                    stats.binding = Binding::Bound.as_str().to_owned();
                    if replacing == Some(MarkerState::Absent) {
                        // After the marker is written: a failed write
                        // must not use the setting up.
                        sqlx::query("UPDATE storage_deployment SET unmarked_adopted_at = now()")
                            .execute(&mut lock.conn)
                            .await?;
                    }
                }
                Err(e) => {
                    tracing::warn!(error = %format!("{e:#}"), "the deployment marker could not be written");
                    refusal = Some(Refusal::MarkerUnreadable);
                    stats.binding = Refusal::MarkerUnreadable.as_str().to_owned();
                }
            }
        }
    }
    if refusal.is_some() {
        mode = Mode::DryRun;
    }
    let run_id: i64 =
        sqlx::query_scalar("INSERT INTO storage_runs (mode) VALUES ($1) RETURNING id")
            .bind(mode.as_str())
            .fetch_one(&mut lock.conn)
            .await?;
    if let Some(r) = refusal {
        stats.refusals.push(r.as_str().to_owned());
        let detail = format!(
            "asked to enforce, ran as a dry run: the bucket is not bound to this database \
             (deployment {}, enforce_seq {}; the bucket's marker: {})",
            dep.id,
            dep.enforce_seq,
            if stats.marker.is_empty() {
                "could not be read"
            } else {
                &stats.marker
            }
        );
        audit_refusal(&mut lock.conn, run_id, r, MARKER_KEY, &detail, false).await?;
        tracing::error!(
            run = run_id,
            cause = r.as_str(),
            deployment_id = %dep.id,
            "the storage job refused to enforce: nothing is deleted; see docs/storage.md"
        );
    }
    let mut cx = Cx {
        state,
        mode,
        policy,
        run_id,
        stats,
        budget: policy.max_deletes,
        lock,
        shutdown,
        offered_default: dep.created_at,
        deferred: Vec::new(),
        deferred_tally: BTreeMap::new(),
        breaker_open: false,
    };
    let result = cx.passes().await;
    let error = result.as_ref().err().map(|e| format!("{e:#}"));
    let Cx { stats, lock, .. } = cx;
    sqlx::query(
        "UPDATE storage_runs SET finished_at = now(), stats = $2, error = $3 WHERE id = $1",
    )
    .bind(run_id)
    .bind(sqlx::types::Json(&stats))
    .bind(&error)
    // No row lock is held here, and the lock connection may be the very
    // thing that failed.
    .execute(&state.db)
    .await?;
    lock.release().await;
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
        refusals = ?stats.refusals,
        error = ?error,
        "storage job run finished"
    );
    result?;
    Ok(RunOutcome::Ran(Box::new(RunReport {
        run_id,
        mode,
        stats,
    })))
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
            let ask = Ask {
                mode,
                policy: &policy,
                interval: Some(cfg.interval),
                adopt: cfg.adopt_bucket,
            };
            match run(&state, ask, &shutdown).await {
                Ok(_) => {}
                Err(e) => {
                    tracing::error!(error = %format!("{e:#}"), "storage job run failed")
                }
            }
        }
    }))
}

/// A removable object under `verified/` that no row explains, kept until
/// the whole key space has been listed and the circuit breaker decided.
struct Deferred {
    object: ListedObject,
    parsed: ParsedKey,
    reason: Reason,
    device: Option<Uuid>,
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
    /// When the storage migration ran. A segment inside a watermark
    /// whose `offered_at` is not set counts as offered at the later of
    /// this and its session's `watermark_at`: before the migration no
    /// offer time was recorded, and a process of the previous version
    /// (a rollback, a rolling upgrade) records none either. The
    /// session's watermark has not moved since it passed the segment
    /// at the latest, so the fallback is never earlier than the offer.
    offered_default: DateTime<Utc>,
    /// At most `max_deletes` of them; more could not be deleted anyway.
    deferred: Vec<Deferred>,
    /// Every one of them, kept or not in `deferred`.
    deferred_tally: BTreeMap<String, Tally>,
    /// The circuit breaker tripped: no row-less delete in this run.
    breaker_open: bool,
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
    /// The session was deleted on request and the deletion has not
    /// finished sweeping its keys.
    being_deleted: bool,
    device: Option<Uuid>,
    now: DateTime<Utc>,
    segs: HashMap<u32, SegFacts>,
}

impl<'a> Cx<'a> {
    async fn passes(&mut self) -> anyhow::Result<()> {
        // `verified/` first: its listing decides whether row-less
        // deletes are plausible at all, for `uploads/` too.
        self.object_pass(VERIFIED_PREFIX).await?;
        self.multipart_pass().await?;
        self.object_pass(UPLOADS_PREFIX).await?;
        self.retention_pass(FileKind::Video).await?;
        self.retention_pass(FileKind::Events).await?;
        Ok(())
    }

    /// Between pages: stop if the server is shutting down or the lock
    /// connection is gone.
    async fn checkpoint(&mut self) -> anyhow::Result<()> {
        self.stop_if_shutting_down()?;
        self.lock.check().await
    }

    /// Before every object: a shutdown does not wait for the rest of a
    /// page (up to a thousand guarded deletes).
    fn stop_if_shutting_down(&self) -> anyhow::Result<()> {
        if self.shutdown.is_cancelled() {
            anyhow::bail!("interrupted by shutdown");
        }
        Ok(())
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
        let (now, device, being_deleted): (DateTime<Utc>, Option<Uuid>, bool) = sqlx::query_as(
            "SELECT now(), (SELECT device_id FROM sessions WHERE id = $1),
                    EXISTS (SELECT 1 FROM deleted_sessions
                             WHERE session_id = $1 AND swept_at IS NULL)",
        )
        .bind(session)
        .fetch_one(db)
        .await?;
        let rows: Vec<SegDbRow> = match indexes {
            Some(indexes) => {
                sqlx::query_as(sql!(
                    "SELECT {SEG_FACTS} FROM segments WHERE session_id = $1 AND idx = ANY($2)"
                ))
                .bind(session)
                .bind(indexes)
                .fetch_all(db)
                .await?
            }
            None => {
                sqlx::query_as(sql!(
                    "SELECT {SEG_FACTS} FROM segments WHERE session_id = $1"
                ))
                .bind(session)
                .fetch_all(db)
                .await?
            }
        };
        Ok(SessionView {
            exists: device.is_some(),
            being_deleted,
            device,
            now,
            segs: rows
                .into_iter()
                .map(|r| (r.idx as u32, SegFacts::from(r)))
                .collect(),
        })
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
                self.stop_if_shutting_down()?;
                self.stats.multipart_uploads += 1;
                // Only segment files are uploaded in parts.
                let Some(parsed) = parse_key(&u.key).filter(|p| p.kind == FileKind::Video) else {
                    continue;
                };
                let session = parsed.session.0;
                let view = self
                    .session_view(session, Some(&[parsed.index as i32]))
                    .await?;
                if view.being_deleted {
                    self.stats.being_deleted += 1;
                    continue;
                }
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
                        audit_insert(
                            &mut self.lock.conn,
                            self.run_id,
                            "abort",
                            reason,
                            &subject,
                            true,
                        )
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
    ///
    /// The storage call is made while the row locks are held, on purpose
    /// (see "Held locks are bounded" in `docs/storage.md`): the recheck
    /// and the abort are one decision, and a request that would make the
    /// upload needed again waits until it is made. Only requests that
    /// write this one session's row wait, for one storage call, and never
    /// longer than [`GUARD_TIMEOUT`].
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
        // The audit row goes through the job's own connection: holding
        // the row locks, the job never waits for a second connection of
        // the pool that requests are waiting on too.
        let audit =
            audit_insert(&mut self.lock.conn, self.run_id, "abort", reason, s, false).await?;
        match self
            .state
            .storage
            .try_abort_multipart(s.key, upload_id)
            .await
        {
            Ok(()) => {
                audit_done(&mut self.lock.conn, audit).await?;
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
                audit_failed(&mut self.lock.conn, audit, &e).await;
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
            self.settle_unexplained().await?;
            self.sessions_without_objects(&seen).await?;
        }
        Ok(())
    }

    /// The circuit breaker. With the whole of `verified/` listed: are the
    /// objects no row explains few enough to be what they look like
    /// (leftovers of a verifier that died, of a failed upload that was
    /// retried)? If not, the rows are more likely missing than the
    /// objects stray (two deployments on one bucket, a restored or wrong
    /// database), and nothing row-less is deleted in this run.
    async fn settle_unexplained(&mut self) -> anyhow::Result<()> {
        let total = self.stats.verified_video.objects + self.stats.verified_events.objects;
        let n = self.stats.unexplained_copies.objects;
        let p = self.policy;
        let over_count = n > p.max_orphan_copies;
        let over_share = n > ORPHAN_SHARE_FLOOR
            && (n as u128) * 100 > (p.max_orphan_copy_percent as u128) * (total as u128);
        let deferred = std::mem::take(&mut self.deferred);
        let tally = std::mem::take(&mut self.deferred_tally);
        if over_count || over_share {
            self.breaker_open = true;
            self.stats.refused = tally;
            self.stats
                .refusals
                .push(Refusal::OrphanShare.as_str().to_owned());
            let detail = format!(
                "{n} of {total} objects under {VERIFIED_PREFIX} have no row that explains them                  (limits: {} objects, {} percent); no row-less object is deleted in this run",
                p.max_orphan_copies, p.max_orphan_copy_percent
            );
            audit_refusal(
                &mut self.lock.conn,
                self.run_id,
                Refusal::OrphanShare,
                VERIFIED_PREFIX,
                &detail,
                self.mode == Mode::DryRun,
            )
            .await?;
            tracing::error!(
                run = self.run_id,
                unexplained = n,
                total,
                "the storage job refused row-less deletes: too many objects under verified/                  have no row; see docs/storage.md"
            );
            return Ok(());
        }
        let kept: u64 = deferred.len() as u64;
        if tally.values().map(|t| t.objects).sum::<u64>() > kept {
            self.stats.limit_reached = true;
        }
        for d in deferred {
            self.stop_if_shutting_down()?;
            if !self.take_budget() {
                break;
            }
            let subject = Subject {
                key: &d.object.key,
                upload_id: None,
                bytes: Some(d.object.size),
                session: d.parsed.session.0,
                index: d.parsed.index,
                device: d.device,
            };
            self.remove_object(&subject, &d.parsed, d.reason).await?;
        }
        Ok(())
    }

    /// One object found removable: record it (dry run) or delete it
    /// under the row locks.
    async fn remove_object(
        &mut self,
        subject: &Subject<'_>,
        parsed: &ParsedKey,
        reason: Reason,
    ) -> anyhow::Result<()> {
        RunStats::tally(&mut self.stats.eligible, reason, subject.bytes.unwrap_or(0));
        match self.mode {
            Mode::DryRun => {
                audit_insert(
                    &mut self.lock.conn,
                    self.run_id,
                    "delete",
                    reason,
                    subject,
                    true,
                )
                .await?;
                Ok(())
            }
            // Past the timeout the transaction is dropped, which releases
            // the row locks. A DeleteObject that was already on the wire
            // can still take effect after that. It is the delete the
            // locked recheck confirmed, of garbage old enough that no
            // request can make it needed again (the age thresholds), so
            // landing late changes nothing; its audit row stays without
            // `completed_at`, which reads "outcome unknown".
            Mode::Enforce => {
                tokio::time::timeout(GUARD_TIMEOUT, self.delete_guarded(subject, parsed, reason))
                    .await
                    .context("a guarded delete took too long")?
            }
        }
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
        if view.being_deleted {
            self.stats.being_deleted += group.len() as u64;
            return Ok(());
        }
        for (obj, parsed) in group {
            self.stop_if_shutting_down()?;
            let age = age_at(view.now, obj.last_modified);
            let seg = view.segs.get(&parsed.index);
            let decision = match &parsed.tag {
                Some(tag) => {
                    decide_verified_object(view.exists, seg, parsed.kind, tag, age, self.policy)
                }
                None => decide_upload_object(view.exists, seg, age, self.policy),
            };
            if let Decision::Young(r) | Decision::Remove(r) = decision {
                if r.unexplained_copy() {
                    self.stats.unexplained_copies.add(obj.size);
                }
            }
            let reason = match decision {
                Decision::Keep(_) => continue,
                Decision::Young(reason) => {
                    RunStats::tally(&mut self.stats.young, reason, obj.size);
                    continue;
                }
                Decision::Remove(reason) => reason,
            };
            if reason.unexplained_copy() {
                // Not before the circuit breaker has seen all of
                // `verified/` (`settle_unexplained`).
                RunStats::tally(&mut self.deferred_tally, reason, obj.size);
                if (self.deferred.len() as u64) < self.policy.max_deletes {
                    self.deferred.push(Deferred {
                        object: obj.clone(),
                        parsed: parsed.clone(),
                        reason,
                        device: view.device,
                    });
                }
                continue;
            }
            if reason == Reason::OrphanUpload && self.breaker_open {
                RunStats::tally(&mut self.stats.refused, reason, obj.size);
                continue;
            }
            if !self.take_budget() {
                continue;
            }
            let subject = Subject {
                key: &obj.key,
                upload_id: None,
                bytes: Some(obj.size),
                session,
                index: parsed.index,
                device: view.device,
            };
            self.remove_object(&subject, parsed, reason).await?;
        }
        if verified && view.exists {
            let listed: HashSet<&str> = group.iter().map(|(o, _)| o.key.as_str()).collect();
            self.note_missing(session, &view, &listed).await?;
        }
        Ok(())
    }

    /// Delete one object, after deciding again under the row locks with
    /// the object's current modification time.
    ///
    /// The `HeadObject` calls and the `DeleteObject` are made while the
    /// row locks are held, on purpose, as in [`Self::abort_guarded`]: the
    /// modification time is read under the locks so that no request can
    /// write the key between the read and the delete.
    async fn delete_guarded(
        &mut self,
        s: &Subject<'_>,
        parsed: &ParsedKey,
        reason: Reason,
    ) -> anyhow::Result<()> {
        let state = self.state;
        let storage = &state.storage;
        let mut tx = state.db.begin().await?;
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
        // Through the job's own connection, not a second one of the pool
        // (see `abort_guarded`).
        let audit = audit_insert(
            &mut self.lock.conn,
            self.run_id,
            "delete",
            reason,
            &subject,
            false,
        )
        .await?;
        match storage.try_delete(s.key).await {
            Ok(()) => {
                audit_done(&mut self.lock.conn, audit).await?;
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
                audit_failed(&mut self.lock.conn, audit, &e).await;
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
                let first = audit_insert(
                    &mut self.lock.conn,
                    self.run_id,
                    "missing",
                    reason,
                    &subject,
                    false,
                )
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
        // Oldest verdict first, by the retention index. The window counts
        // from the moment the processed watermark passed the segment
        // (`offered_at`): from then a consumer of the feed can fetch it,
        // and from then the recorder may prune its own copy. A segment
        // verified long ago but held behind a hole has been offered to
        // nobody, and gets the whole window once the hole closes. The
        // verdict is never later than the offer, so the condition on
        // `verified_at` excludes nothing; it is there for the index.
        let select = format!(
            "SELECT g.session_id, g.idx, g.upload_id, g.{size} AS bytes, g.verified_at,
                    s.device_id
               FROM segments g JOIN sessions s ON s.id = g.session_id
              WHERE g.state = 'verified' AND g.{column} IS NULL
                AND g.verified_at < now() - make_interval(secs => $1)
                AND g.idx < s.final_through AND g.upload_id IS NOT NULL
                AND COALESCE(g.offered_at, GREATEST(s.watermark_at, $5))
                    < now() - make_interval(secs => $1)
                AND ($2::TIMESTAMPTZ IS NULL
                     OR (g.verified_at, g.session_id, g.idx) > ($2, $3, $4))
              ORDER BY g.verified_at, g.session_id, g.idx LIMIT 500"
        );
        type Row = (Uuid, i32, String, Option<i64>, DateTime<Utc>, Uuid);
        let mut cursor: Option<(DateTime<Utc>, Uuid, i32)> = None;
        loop {
            self.checkpoint().await?;
            let rows: Vec<Row> = sqlx::query_as(sqlx::AssertSqlSafe(select.as_str()))
                .bind(window.as_secs_f64())
                .bind(cursor.map(|c| c.0))
                .bind(cursor.map(|c| c.1).unwrap_or_default())
                .bind(cursor.map(|c| c.2).unwrap_or_default())
                .bind(self.offered_default)
                .fetch_all(&self.state.db)
                .await?;
            let Some(last) = rows.last() else {
                return Ok(());
            };
            cursor = Some((last.4, last.0, last.1));
            for (session, idx, upload_id, bytes, _, device) in rows {
                self.stop_if_shutting_down()?;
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
                        audit_insert(
                            &mut self.lock.conn,
                            self.run_id,
                            "delete",
                            reason,
                            &subject,
                            true,
                        )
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
        column: &'static str,
        window: Duration,
        reason: Reason,
    ) -> anyhow::Result<()> {
        let mut tx = self.state.db.begin().await?;
        crate::watermark::lock_session(&mut tx, s.session).await?;
        // Every condition again, on the locked row.
        let marked = sqlx::query(sql!(
            "UPDATE segments SET {column} = now()
              WHERE session_id = $1 AND idx = $2 AND state = 'verified'
                AND {column} IS NULL AND upload_id = $3
                AND verified_at < now() - make_interval(secs => $4)
                AND COALESCE(offered_at,
                             GREATEST((SELECT watermark_at FROM sessions WHERE id = $1), $5))
                    < now() - make_interval(secs => $4)
                AND idx < (SELECT final_through FROM sessions WHERE id = $1)"
        ))
        .bind(s.session)
        .bind(s.index as i32)
        .bind(upload_id)
        .bind(window.as_secs_f64())
        .bind(self.offered_default)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if marked != 1 {
            self.stats.rechecked_kept += 1;
            return Ok(());
        }
        let audit = audit_insert(&mut *tx, self.run_id, "delete", reason, s, false).await?;
        tx.commit().await?;
        match self.state.storage.try_delete(s.key).await {
            Ok(()) => {
                audit_done(&mut self.lock.conn, audit).await?;
                RunStats::tally(&mut self.stats.removed, reason, s.bytes.unwrap_or(0));
                tracing::info!(
                    key = s.key,
                    reason = reason.as_str(),
                    "object expired by retention"
                );
            }
            Err(e) => {
                self.stats.errors += 1;
                audit_failed(&mut self.lock.conn, audit, &e).await;
                tracing::warn!(key = s.key, error = %format!("{e:#}"), "delete of an expired object failed; a later run retries");
            }
        }
        Ok(())
    }
}

/// Write an audit row. `None`: the same dry-run finding or `missing`
/// observation is already on record.
async fn audit_insert(
    db: impl sqlx::PgExecutor<'_>,
    run_id: i64,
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
    .bind(run_id)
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

/// Record that a run declined to delete: one row per run and cause (in
/// a dry run, one row per cause, like every dry-run finding).
async fn audit_refusal(
    conn: &mut PgConnection,
    run_id: i64,
    refusal: Refusal,
    key: &str,
    detail: &str,
    dry_run: bool,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO storage_audit (run_id, action, reason, object_key, dry_run, detail)
         VALUES ($1, 'refused', $2, $3, $4, $5)
         ON CONFLICT (object_key, action, reason, (COALESCE(upload_id, '')))
               WHERE dry_run OR action = 'missing' DO NOTHING",
    )
    .bind(run_id)
    .bind(refusal.as_str())
    .bind(key)
    .bind(dry_run)
    .bind(detail)
    .execute(conn)
    .await?;
    Ok(())
}

async fn audit_done(conn: &mut PgConnection, id: Option<i64>) -> sqlx::Result<()> {
    if let Some(id) = id {
        sqlx::query("UPDATE storage_audit SET completed_at = now() WHERE id = $1")
            .bind(id)
            .execute(conn)
            .await?;
    }
    Ok(())
}

async fn audit_failed(conn: &mut PgConnection, id: Option<i64>, err: &anyhow::Error) {
    if let Some(id) = id {
        let _ = sqlx::query("UPDATE storage_audit SET detail = $2 WHERE id = $1")
            .bind(id)
            .bind(format!("{err:#}"))
            .execute(conn)
            .await;
    }
}

/// Lock a segment row for the rest of the transaction and read it, with
/// the database's clock. The session row must be locked first.
async fn locked_segment(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    session: Uuid,
    index: u32,
) -> sqlx::Result<(Option<SegFacts>, DateTime<Utc>)> {
    let row: Option<SegDbRow> = sqlx::query_as(sql!(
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
            orphan_copy_min_age: 30 * DAY,
            max_orphan_copies: 100,
            max_orphan_copy_percent: 10,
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
