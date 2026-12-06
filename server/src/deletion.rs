//! Deleting a session, or everything of a device, on an administrator's
//! request. `docs/storage.md` ("Deletion") is the reference.
//!
//! A request is a row in `deletions`: the job and its audit record. A
//! worker takes it under a lease and works through it in steps that can
//! each be repeated, so a worker that dies is simply replaced:
//!
//! 1. Rows. Per session: a last assessment of whatever is final, so
//!    that time the ledger had not got to yet is not lost with the
//!    recording. Then, in one transaction and under the session lock:
//!    a tombstone, the session row and with it its segments, events and
//!    facts, and a `deletion` entry in the ledger (entries stay; the
//!    session's ledger is closed). From the commit on, nothing for the
//!    session is accepted: registering its id again is refused by a
//!    database trigger, uploads by the tombstone.
//! 2. First sweep: every object under the session's two key prefixes is
//!    deleted and its multipart uploads are aborted.
//! 3. Last sweep, after [`sweep_wait`]: a URL issued before step 1 can
//!    write until it expires, and a verifier that was mid-copy can
//!    leave a copy. Then the tombstone is marked swept and the deletion
//!    completed.
//!
//! The worker renews its lease as it goes and stops when it finds the
//! lease is no longer its own. Should two workers be at one deletion
//! all the same, each object is still counted once (`deletion_objects`).
//!
//! Until a tombstone is swept the storage job leaves the session's keys
//! alone: the objects are neither counted as unexplained nor do they
//! trip its circuit breaker.

use crate::storage::{UPLOADS_PREFIX, VERIFIED_PREFIX};
use crate::AppState;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::postgres::PgPoolOptions;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// How long a worker may hold a deletion without renewing its lease
/// before another takes it over (`Config::deletion_lease`).
pub const LEASE: Duration = Duration::from_secs(600);
/// The longest one step may run (`Config::deletion_step_limit`). The
/// lease is renewed on a timer while a step runs, so a step that does
/// not end (a storage call that never answers) would otherwise keep its
/// deletion for ever. Past the limit the step is dropped and tried again
/// after [`RETRY_AFTER`], by any worker. Steps can be repeated and pick
/// up where the last one got to, so a long deletion still finishes, one
/// step at a time.
pub const STEP_LIMIT: Duration = Duration::from_secs(3600);
/// How long one statement of a step waits for a lock before Postgres
/// ends it (`Config::deletion_lock_wait`). A lock that is never let go
/// (a forgotten session idle in a transaction) fails the step here, and
/// the connection is free again. Dropping a step does not end a
/// statement that is waiting: its connection would stay out of the pool
/// until the wait was over, one more with every attempt. The longest
/// legitimate wait is a guarded delete's (20 s, `docs/storage.md`).
pub const LOCK_WAIT: Duration = Duration::from_secs(60);
/// How long one statement of a step may run before Postgres ends it
/// (`Config::deletion_statement_timeout`), lock waits included. Below
/// [`STEP_LIMIT`], so that a step stopped at its limit gives its
/// connection back within this time at the latest.
pub const STATEMENT_TIMEOUT: Duration = Duration::from_secs(600);
/// How often in a row (no final assessment finishing in between) the
/// final assessment may give up waiting (see `gave_up_waiting`), or be
/// stopped at the [`STEP_LIMIT`], before the session is deleted without
/// it (`Config::deletion_assessment_give_ups`). Each try takes at least
/// [`RETRY_AFTER`] plus up to a [`LOCK_WAIT`], so 120 tries keep at it
/// for one to three hours when a lock is held, longer when statements
/// run out of time, and up to five days when every try reaches the step
/// limit. Past it the deletion entry records `failed`: no assessment
/// before the deletion finished.
pub const ASSESSMENT_GIVE_UPS: u32 = 120;
/// The `application_name` of a step's connections, as
/// `pg_stat_activity` shows it, when `DATABASE_URL` sets none (see
/// [`step_application_name`]).
pub const STEP_APPLICATION_NAME: &str = "segcap deletion step";

/// The `application_name` of one step's connections: the server's own
/// followed by "deletion step", or [`STEP_APPLICATION_NAME`], and then
/// `token`, which is the step's own. Postgres keeps 63 bytes of it; the
/// server's part is shortened so that the token is never cut off.
pub fn step_application_name(server: Option<&str>, token: &str) -> String {
    let base = match server.map(str::trim).filter(|s| !s.is_empty()) {
        Some(name) => format!("{name} deletion step"),
        None => STEP_APPLICATION_NAME.to_owned(),
    };
    // Postgres rewrites anything but printable ASCII in an
    // application_name ('?' before 16, an escape such as \xc3 from 16 on),
    // so the name is made printable ASCII here and the exact match on it
    // holds whatever the server version.
    let base: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_graphic() || c == ' ' {
                c
            } else {
                '?'
            }
        })
        .collect();
    let room = 63usize.saturating_sub(token.len() + 1);
    format!("{} {token}", &base[..base.len().min(room)])
}

/// End the backends of one step's connections: those whose
/// `application_name` is exactly `name` (see [`step_application_name`]),
/// which no other connection carries. Never ends the backend it runs
/// on. Returns how many it ended.
pub async fn end_step_connections(db: &sqlx::PgPool, name: &str) -> sqlx::Result<u64> {
    let ended: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM (
             SELECT pg_terminate_backend(pid) AS ended FROM pg_stat_activity
              WHERE application_name = $1 AND pid <> pg_backend_pid()) AS t
          WHERE ended",
    )
    .bind(name)
    .fetch_one(db)
    .await?;
    Ok(ended as u64)
}

tokio::task_local! {
    /// The session whose final assessment the running step is in, if
    /// any: a step stopped at its limit there counts as a give-up.
    static ASSESSING: Arc<Mutex<Option<Uuid>>>;
}

/// Connections one step may use at once.
const STEP_CONNECTIONS: u32 = 4;
/// Allowance for clocks, on top of what [`sweep_wait`] derives.
pub const SWEEP_MARGIN: Duration = Duration::from_secs(60);
/// How often the rows step assesses a session again because more of it
/// became final in the meantime, before it deletes regardless.
pub const FINAL_ASSESSMENTS: u32 = 3;

/// How long after the rows are gone the last sweep runs. A request
/// that was let in just before can still hand out a presigned URL
/// until its deadline, and that URL works for its lifetime.
pub fn sweep_wait(config: &crate::config::Config) -> Duration {
    config.limits.request_timeout + config.presign_ttl + SWEEP_MARGIN
}
/// How often an idle worker looks for work.
pub const POLL: Duration = Duration::from_secs(2);
/// A failed step is tried again after this long.
pub const RETRY_AFTER: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    Session,
    Device,
}

impl Scope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Session => "session",
            Self::Device => "device",
        }
    }
}

/// What a deletion covers, counted from the database when the request
/// is made. Objects in storage are not listed for this: the byte count
/// is what the rows say is stored.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Found {
    pub sessions: i64,
    pub segments: i64,
    /// Verified files still stored, video and events.
    pub stored_bytes: i64,
    pub uploads_in_progress: i64,
    /// What the ledger holds for the sessions. It stays.
    pub ledger_payable_seconds: f64,
    pub ledger_entries: i64,
    /// Time uploaded that is not final (not verified yet, or behind a
    /// gap). It was never assessed and goes with the recording: the
    /// ledger will hold nothing for it.
    pub not_final_seconds: f64,
}

/// What a deletion removed so far.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Removed {
    pub sessions: i64,
    pub segments: i64,
    pub objects: i64,
    pub bytes: i64,
    pub multipart_uploads: i64,
    pub device: bool,
}

/// Count what deleting `session` (or every session of `device`) covers.
///
/// One statement, so one snapshot, on whatever executor the caller
/// holds. It takes no connection of its own: a caller that holds a lock
/// in a transaction counts in that transaction, and cannot end up
/// waiting for a second pool connection that the requests queued behind
/// its lock may be holding.
pub async fn find<'e>(
    db: impl sqlx::PgExecutor<'e>,
    session: Option<Uuid>,
    device: Uuid,
) -> sqlx::Result<Found> {
    #[allow(clippy::type_complexity)]
    let (sessions, stored_bytes, segments, uploads_in_progress, payable, entries, not_final): (
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
    ) = sqlx::query_as(
        "WITH s AS (
             SELECT id, final_through, stored_video_bytes, stored_events_bytes
               FROM sessions s
              WHERE ($1::UUID IS NULL AND s.device_id = $2) OR s.id = $1),
         g AS (
             SELECT g.state, g.idx, s.final_through,
                    COALESCE(g.duration_hns, (g.info->>'duration_hns')::bigint, 0) AS hns
               FROM segments g JOIN s ON s.id = g.session_id)
         SELECT (SELECT count(*) FROM s),
                (SELECT COALESCE(sum(stored_video_bytes + stored_events_bytes), 0)::bigint
                   FROM s),
                (SELECT count(*) FROM g),
                (SELECT count(*) FILTER (WHERE state = 'pending') FROM g),
                (SELECT COALESCE(sum(accepted_hns + adjusted_hns), 0)::bigint
                   FROM ledger_sessions l
                  WHERE deleted_at IS NULL
                    AND (($1::UUID IS NULL AND l.device_id = $2) OR l.session_id = $1)),
                (SELECT COALESCE(sum(entries), 0)::bigint
                   FROM ledger_sessions l
                  WHERE deleted_at IS NULL
                    AND (($1::UUID IS NULL AND l.device_id = $2) OR l.session_id = $1)),
                (SELECT COALESCE(sum(hns), 0)::bigint FROM g
                  WHERE state IN ('pending', 'uploaded')
                     OR (state = 'verified' AND idx >= final_through))",
    )
    .bind(session)
    .bind(device)
    .fetch_one(db)
    .await?;
    Ok(Found {
        sessions,
        segments,
        stored_bytes,
        uploads_in_progress,
        ledger_payable_seconds: (payable as f64 / 1e4).round() / 1e3,
        ledger_entries: entries,
        not_final_seconds: (not_final as f64 / 1e4).round() / 1e3,
    })
}

/// A request, already checked by the API layer.
pub struct Request {
    pub scope: Scope,
    pub session: Option<Uuid>,
    pub device: Uuid,
    pub actor: String,
    pub reason: String,
    pub dry_run: bool,
    pub found: Found,
}

/// Record a request. A dry run is recorded as a `preview` and nothing
/// else happens; anything else is `pending` until a worker takes it.
pub async fn record<'e>(db: impl sqlx::PgExecutor<'e>, r: &Request) -> sqlx::Result<i64> {
    sqlx::query_scalar(
        "INSERT INTO deletions (scope, session_id, device_id, actor, reason, dry_run, state, found)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8) RETURNING id",
    )
    .bind(r.scope.as_str())
    .bind(r.session)
    .bind(r.device)
    .bind(&r.actor)
    .bind(&r.reason)
    .bind(r.dry_run)
    .bind(if r.dry_run { "preview" } else { "pending" })
    .bind(sqlx::types::Json(&r.found))
    .fetch_one(db)
    .await
}

#[derive(Debug, Clone, sqlx::FromRow)]
struct Job {
    id: i64,
    scope: String,
    session_id: Option<Uuid>,
    device_id: Uuid,
    actor: String,
    reason: String,
    state: String,
    lease_token: Uuid,
}

/// A deletion a worker holds.
#[derive(Debug, Clone, Copy)]
pub struct Held {
    pub id: i64,
    pub token: Uuid,
}

async fn claim_job(state: &AppState) -> sqlx::Result<Option<Job>> {
    sqlx::query_as(
        "UPDATE deletions
            SET lease_until = now() + make_interval(secs => $2), lease_token = $1,
                attempts = attempts + 1
          WHERE id = (
                SELECT id FROM deletions
                 WHERE state IN ('pending', 'sweeping') AND not_before <= now()
                   AND (lease_until IS NULL OR lease_until < now())
                 ORDER BY id LIMIT 1 FOR UPDATE SKIP LOCKED)
      RETURNING id, scope, session_id, device_id, actor, reason, state, lease_token",
    )
    .bind(Uuid::new_v4())
    .bind(state.config.deletion_lease.as_secs_f64())
    .fetch_optional(&state.db)
    .await
}

/// Take the next due deletion under a lease, without working on it.
pub async fn claim(state: &AppState) -> sqlx::Result<Option<Held>> {
    Ok(claim_job(state).await?.map(|j| Held {
        id: j.id,
        token: j.lease_token,
    }))
}

/// Extend a lease. `false`: it is no longer this worker's (it ran out
/// and another worker took the deletion), and this worker must stop.
pub async fn renew(state: &AppState, held: &Held) -> sqlx::Result<bool> {
    let done = sqlx::query(
        "UPDATE deletions SET lease_until = now() + make_interval(secs => $3)
          WHERE id = $1 AND lease_token = $2",
    )
    .bind(held.id)
    .bind(held.token)
    .bind(state.config.deletion_lease.as_secs_f64())
    .execute(&state.db)
    .await?;
    Ok(done.rows_affected() == 1)
}

/// Renew `held` (if the step runs under a lease at all) or fail.
async fn keep(state: &AppState, held: Option<&Held>) -> anyhow::Result<()> {
    if let Some(h) = held {
        if !renew(state, h).await? {
            anyhow::bail!(
                "the lease on deletion {} was lost; another worker has it",
                h.id
            );
        }
    }
    Ok(())
}

/// Add to a deletion's `removed` counts.
async fn add_removed<'e>(
    db: impl sqlx::PgExecutor<'e>,
    id: i64,
    add: &Removed,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE deletions SET removed = jsonb_build_object(
                'sessions', COALESCE((removed->>'sessions')::bigint, 0) + $2,
                'segments', COALESCE((removed->>'segments')::bigint, 0) + $3,
                'objects', COALESCE((removed->>'objects')::bigint, 0) + $4,
                'bytes', COALESCE((removed->>'bytes')::bigint, 0) + $5,
                'multipart_uploads', COALESCE((removed->>'multipart_uploads')::bigint, 0) + $6,
                'device', COALESCE((removed->>'device')::boolean, false) OR $7)
          WHERE id = $1",
    )
    .bind(id)
    .bind(add.sessions)
    .bind(add.segments)
    .bind(add.objects)
    .bind(add.bytes)
    .bind(add.multipart_uploads)
    .bind(add.device)
    .execute(db)
    .await?;
    Ok(())
}

/// How the last assessment before a deletion went, for the ledger entry
/// (`detail.final_assessment`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Final {
    /// Everything that was final is in the ledger (`done`).
    Done,
    /// The assessment failed; the deletion went ahead without it
    /// (`failed`).
    Failed,
    /// It ran [`FINAL_ASSESSMENTS`] times and more of the session became
    /// final each time (the device was still uploading): the deletion
    /// went ahead with what was assessed by then (`incomplete`;
    /// `final_segments_not_assessed` says how much was left).
    Incomplete,
    /// The caller removed the rows without a final assessment
    /// ([`delete_session_rows`]; `not_run`).
    NotRun,
}

impl Final {
    fn as_str(self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Incomplete => "incomplete",
            Self::NotRun => "not_run",
        }
    }
}

enum Rows {
    Deleted,
    NotThere,
    /// More of the session is final than the ledger has assessed.
    Unassessed,
}

/// Remove one session's rows, leaving a tombstone and closing its
/// ledger. One transaction. `false`: the session was not there (any
/// more), nothing changed. Whatever is final and not assessed yet is
/// not assessed by this; [`rows_step`] sees to that first.
pub async fn delete_session_rows(
    db: &sqlx::PgPool,
    deletion: i64,
    session: Uuid,
    actor: &str,
    reason: &str,
) -> sqlx::Result<bool> {
    Ok(matches!(
        delete_rows(db, deletion, session, actor, reason, Final::NotRun).await?,
        Rows::Deleted
    ))
}

async fn delete_rows(
    db: &sqlx::PgPool,
    deletion: i64,
    session: Uuid,
    actor: &str,
    reason: &str,
    assessed: Final,
) -> sqlx::Result<Rows> {
    let mut tx = db.begin().await?;
    // The lock a registration of this id takes too (migration 0010).
    sqlx::query("SELECT pg_advisory_xact_lock(session_deletion_key($1))")
        .bind(session)
        .execute(&mut *tx)
        .await?;
    // Session row first, as everywhere.
    let row: Option<(Uuid, DateTime<Utc>, i32)> = sqlx::query_as(
        "SELECT device_id, started_at, final_through FROM sessions WHERE id = $1 FOR UPDATE",
    )
    .bind(session)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((device, started_at, final_through)) = row else {
        return Ok(Rows::NotThere);
    };
    sqlx::query(
        "INSERT INTO ledger_sessions (session_id, device_id, started_at) VALUES ($1, $2, $3)
         ON CONFLICT (session_id) DO NOTHING",
    )
    .bind(session)
    .bind(device)
    .bind(started_at)
    .execute(&mut *tx)
    .await?;
    let (through, closed): (i32, bool) = sqlx::query_as(
        "SELECT assessed_through, deleted_at IS NOT NULL FROM ledger_sessions
          WHERE session_id = $1 FOR UPDATE",
    )
    .bind(session)
    .fetch_one(&mut *tx)
    .await?;
    let behind = i64::from((final_through - through).max(0));
    if assessed == Final::Done && behind > 0 && !closed {
        return Ok(Rows::Unassessed);
    }
    // The last round may have caught up after all.
    let assessed = match assessed {
        Final::Incomplete if behind == 0 => Final::Done,
        other => other,
    };
    let segments: i64 = sqlx::query_scalar("SELECT count(*) FROM segments WHERE session_id = $1")
        .bind(session)
        .fetch_one(&mut *tx)
        .await?;
    let not_final: i64 = sqlx::query_scalar(
        "SELECT COALESCE(sum(COALESCE(duration_hns, (info->>'duration_hns')::bigint, 0)),
                         0)::bigint
           FROM segments
          WHERE session_id = $1
            AND (state IN ('pending', 'uploaded') OR (state = 'verified' AND idx >= $2))",
    )
    .bind(session)
    .bind(final_through)
    .fetch_one(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO deleted_sessions (session_id, device_id, deletion_id) VALUES ($1, $2, $3)",
    )
    .bind(session)
    .bind(device)
    .bind(deletion)
    .execute(&mut *tx)
    .await?;
    sqlx::query("DELETE FROM ledger_dirty WHERE session_id = $1")
        .bind(session)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM jobs WHERE kind = $1 AND payload->>'session_id' = $2")
        .bind(crate::jobs::KIND_VERIFY_SEGMENT)
        .bind(session.to_string())
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM sessions WHERE id = $1")
        .bind(session)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "UPDATE deletions SET removed = jsonb_set(jsonb_set(removed,
                '{sessions}', to_jsonb(COALESCE((removed->>'sessions')::bigint, 0) + 1)),
                '{segments}', to_jsonb(COALESCE((removed->>'segments')::bigint, 0) + $2)),
                assessment_give_ups = 0
          WHERE id = $1",
    )
    .bind(deletion)
    .bind(segments)
    .execute(&mut *tx)
    .await?;
    // The ledger keeps its entries and its numbers. It gains one entry
    // that says the session was deleted, by whom and why, and what of
    // the recording never reached the ledger; what it showed of the
    // recording (signal spans, application names) goes. The entry is
    // the last statement: it is stamped under a lock every other append
    // waits for (migration 0008).
    sqlx::query(
        "UPDATE ledger_sessions
            SET deleted_at = now(), signals = '[]'::jsonb, pending_hns = 0,
                entries = entries + 1, updated_at = now()
          WHERE session_id = $1 AND deleted_at IS NULL",
    )
    .bind(session)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO ledger_entries
                (session_id, device_id, seq, kind, rule_version, rule_key,
                 accepted_delta_hns, accepted_hns, rejected, adjusted_hns,
                 assessed_through, actor, reason, detail)
         SELECT h.session_id, h.device_id, h.entries, 'deletion', $2, h.rule_key,
                0, h.accepted_hns, h.rejected, h.adjusted_hns, h.assessed_through, $3, $4,
                jsonb_build_object('deletion_id', $5::bigint,
                                   'final_assessment', $6::text,
                                   'final_segments_not_assessed', $7::bigint,
                                   'not_final_seconds', $8::float8)
           FROM ledger_sessions h WHERE h.session_id = $1 AND NOT $9",
    )
    .bind(session)
    .bind(crate::ledger::rules::RULE_VERSION)
    .bind(actor)
    .bind(reason)
    .bind(deletion)
    .bind(assessed.as_str())
    .bind(behind)
    .bind((not_final as f64 / 1e4).round() / 1e3)
    .bind(closed)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Rows::Deleted)
}

/// Whether `e` says the work did not get its turn rather than that it
/// failed: Postgres ended a statement at a lock wait (`lock_timeout`,
/// 55P03), cancelled it (57014: the statement timeout [`step_pool`]
/// sets, or an operator's `pg_cancel_backend`) or ended a transaction
/// left idle (25P03, `idle_in_transaction_session_timeout`), or no
/// connection of the step's pool became free in time.
fn gave_up_waiting(e: &anyhow::Error) -> bool {
    e.chain().any(|c| match c.downcast_ref::<sqlx::Error>() {
        Some(sqlx::Error::PoolTimedOut) => true,
        Some(e) => e
            .as_database_error()
            .and_then(|d| d.code())
            .is_some_and(|code| matches!(code.as_ref(), "55P03" | "57014" | "25P03")),
        None => false,
    })
}

/// The error of a step whose final assessment gave up waiting (see
/// [`gave_up_waiting`]); [`run_one`] counts it towards
/// [`ASSESSMENT_GIVE_UPS`].
#[derive(Debug)]
struct AssessmentGaveUp {
    session: Uuid,
}

impl std::fmt::Display for AssessmentGaveUp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the last assessment of session {} before its deletion was cancelled, gave up \
             waiting or ran out of time; it is tried again",
            self.session
        )
    }
}

/// Assess what is final of `session`, then remove its rows.
async fn delete_session(
    state: &AppState,
    deletion: i64,
    held: Option<&Held>,
    session: Uuid,
    actor: &str,
    reason: &str,
) -> anyhow::Result<()> {
    let mut gave_up_before: i32 =
        sqlx::query_scalar("SELECT assessment_give_ups FROM deletions WHERE id = $1")
            .bind(deletion)
            .fetch_one(&state.db)
            .await?;
    // At least one try: a limit of 0 would never assess at all.
    let cap = state.config.deletion_assessment_give_ups.max(1);
    let mut assessed = Final::Done;
    if i64::from(gave_up_before) >= i64::from(cap) {
        // Earlier steps were stopped in the assessment (at the step
        // limit) as often as allowed: do not start it again.
        tracing::warn!(%session, deletion, gave_up_before,
            "the last assessment before a deletion gave up too often; deleting without it");
        assessed = Final::Failed;
    }
    for attempt in 0.. {
        if assessed == Final::Done {
            let set = |s| {
                let _ = ASSESSING.try_with(|a| *a.lock().unwrap_or_else(|p| p.into_inner()) = s);
            };
            set(Some(session));
            let assessment = crate::ledger::assess_finally(state, session).await;
            set(None);
            if assessment.is_ok() && gave_up_before > 0 {
                // An assessment finished: the give-ups are no longer in a
                // row. Only while the lease is this worker's, like every
                // other write of the step.
                sqlx::query(
                    "UPDATE deletions SET assessment_give_ups = 0
                      WHERE id = $1 AND ($2::uuid IS NULL OR lease_token = $2)",
                )
                .bind(deletion)
                .bind(held.map(|h| h.token))
                .execute(&state.db)
                .await?;
                gave_up_before = 0;
            }
            if let Err(e) = assessment {
                // The assessment did not fail, it did not get its turn:
                // the step fails and is tried again. But a requested
                // deletion always completes: past the limit it goes
                // ahead as after a failed assessment.
                if gave_up_waiting(&e) && i64::from(gave_up_before) + 1 < i64::from(cap) {
                    return Err(e.context(AssessmentGaveUp { session }));
                }
                // A deletion someone asked for is not held up by the
                // ledger: it goes ahead, and the entry says so.
                tracing::warn!(%session, deletion, error = %format!("{e:#}"),
                    gave_up_before,
                    "the last assessment before a deletion failed, or gave up too often; \
                     deleting without it");
                assessed = Final::Failed;
            }
        }
        // The device may still be uploading: after a few rounds the
        // rest is deleted unassessed, and the entry says how much.
        let how = if attempt + 1 >= FINAL_ASSESSMENTS && assessed == Final::Done {
            Final::Incomplete
        } else {
            assessed
        };
        match delete_rows(&state.db, deletion, session, actor, reason, how).await? {
            Rows::Unassessed => continue,
            Rows::Deleted | Rows::NotThere => break,
        }
    }
    Ok(())
}

/// Step 1: the rows. For a device: lock the device out, then its
/// sessions one by one, then the device itself.
pub async fn rows_step(state: &AppState, id: i64) -> anyhow::Result<()> {
    rows(state, id, None).await
}

async fn rows(state: &AppState, id: i64, held: Option<&Held>) -> anyhow::Result<()> {
    let db = &state.db;
    let (scope, session, device, actor, reason): (String, Option<Uuid>, Uuid, String, String) =
        sqlx::query_as(
            "SELECT scope, session_id, device_id, actor, reason FROM deletions WHERE id = $1",
        )
        .bind(id)
        .fetch_one(db)
        .await?;
    if scope == "session" {
        let session = session.expect("checked by the table");
        delete_session(state, id, held, session, &actor, &reason).await?;
    } else {
        // The device's token stops working first: no new session and no
        // new upload starts while its sessions go.
        let mut tx = db.begin().await?;
        let locked = sqlx::query(
            "UPDATE devices SET token_hash = sha256(gen_random_uuid()::text::bytea || token_hash)
              WHERE id = $1
                AND NOT EXISTS (SELECT 1 FROM deleted_devices WHERE device_id = $1)",
        )
        .bind(device)
        .execute(&mut *tx)
        .await?;
        if locked.rows_affected() == 1 {
            sqlx::query("INSERT INTO deleted_devices (device_id, deletion_id) VALUES ($1, $2)")
                .bind(device)
                .bind(id)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        loop {
            // A request that was authenticated before the lock-out can
            // still register a session: look until there are none, and
            // remove the device only then.
            loop {
                keep(state, held).await?;
                let next: Option<Uuid> = sqlx::query_scalar(
                    "SELECT id FROM sessions WHERE device_id = $1 ORDER BY id LIMIT 1",
                )
                .bind(device)
                .fetch_optional(db)
                .await?;
                let Some(session) = next else { break };
                delete_session(state, id, held, session, &actor, &reason).await?;
            }
            let mut tx = db.begin().await?;
            let gone = sqlx::query(
                "DELETE FROM devices WHERE id = $1
                    AND NOT EXISTS (SELECT 1 FROM sessions WHERE device_id = $1)",
            )
            .bind(device)
            .execute(&mut *tx)
            .await?;
            let left: i64 =
                sqlx::query_scalar("SELECT count(*) FROM sessions WHERE device_id = $1")
                    .bind(device)
                    .fetch_one(&mut *tx)
                    .await?;
            if left > 0 {
                continue;
            }
            if gone.rows_affected() == 1 {
                add_removed(
                    &mut *tx,
                    id,
                    &Removed {
                        device: true,
                        ..Removed::default()
                    },
                )
                .await?;
            }
            tx.commit().await?;
            // The device's own configuration is cleared like any other
            // change of it: the row stays, empty, and the trail says who
            // cleared it and why.
            crate::remote_config::clear_for_deleted_device(db, device, &actor, id)
                .await
                .map_err(|e| {
                    anyhow::anyhow!("clearing the device's configuration: {}", e.message)
                })?;
            break;
        }
    }
    let wait = sweep_wait(&state.config);
    sqlx::query(
        "UPDATE deletions
            SET state = 'sweeping', rows_deleted_at = now(),
                not_before = now() + make_interval(secs => $2)
          WHERE id = $1 AND state = 'pending'",
    )
    .bind(id)
    .bind(wait.as_secs_f64())
    .execute(db)
    .await?;
    Ok(())
}

/// Count what is about to be removed, each object once whoever comes
/// by, and add it to the deletion's `removed` in the same transaction.
async fn count_once(
    db: &sqlx::PgPool,
    id: i64,
    keys: &[String],
    versions: &[String],
    bytes: &[i64],
    multipart: bool,
) -> sqlx::Result<()> {
    let mut tx = db.begin().await?;
    let (n, sum): (i64, i64) = sqlx::query_as(
        "WITH new AS (
             INSERT INTO deletion_objects (deletion_id, object_key, version, bytes)
             SELECT $1, * FROM unnest($2::TEXT[], $3::TEXT[], $4::BIGINT[])
             ON CONFLICT DO NOTHING RETURNING bytes)
         SELECT count(*), COALESCE(sum(bytes), 0)::bigint FROM new",
    )
    .bind(id)
    .bind(keys)
    .bind(versions)
    .bind(bytes)
    .fetch_one(&mut *tx)
    .await?;
    let add = if multipart {
        Removed {
            multipart_uploads: n,
            ..Removed::default()
        }
    } else {
        Removed {
            objects: n,
            bytes: sum,
            ..Removed::default()
        }
    };
    add_removed(&mut *tx, id, &add).await?;
    tx.commit().await
}

/// Delete every object under the session's keys and abort its multipart
/// uploads.
async fn sweep_session(
    state: &AppState,
    id: i64,
    session: Uuid,
    held: Option<&Held>,
) -> anyhow::Result<()> {
    for root in [UPLOADS_PREFIX, VERIFIED_PREFIX] {
        let prefix = format!("{root}{session}/");
        // Deleting changes the listing: start over until a listing is
        // empty rather than follow continuation tokens.
        loop {
            let (objects, _) = state.storage.list_objects(&prefix, None).await?;
            if objects.is_empty() {
                break;
            }
            keep(state, held).await?;
            let keys: Vec<String> = objects.iter().map(|o| o.key.clone()).collect();
            let versions: Vec<String> = objects
                .iter()
                .map(|o| o.last_modified.map(|t| t.to_rfc3339()).unwrap_or_default())
                .collect();
            let bytes: Vec<i64> = objects.iter().map(|o| o.size as i64).collect();
            count_once(&state.db, id, &keys, &versions, &bytes, false).await?;
            for o in objects {
                state.storage.try_delete(&o.key).await?;
            }
        }
    }
    let prefix = format!("{UPLOADS_PREFIX}{session}/");
    let mut marker = None;
    loop {
        let (uploads, next) = state
            .storage
            .list_multipart_uploads(&prefix, marker)
            .await?;
        if !uploads.is_empty() {
            keep(state, held).await?;
            let keys: Vec<String> = uploads.iter().map(|u| u.key.clone()).collect();
            let versions: Vec<String> = uploads
                .iter()
                .map(|u| format!("upload:{}", u.upload_id))
                .collect();
            let bytes = vec![0i64; uploads.len()];
            count_once(&state.db, id, &keys, &versions, &bytes, true).await?;
        }
        for u in uploads {
            state
                .storage
                .try_abort_multipart(&u.key, &u.upload_id)
                .await?;
        }
        match next {
            Some(n) => marker = Some(n),
            None => break,
        }
    }
    Ok(())
}

/// Steps 2 and 3: sweep the objects of every session the deletion
/// removed. With `last`, the tombstones are marked swept and the
/// deletion completed.
pub async fn sweep_step(state: &AppState, id: i64, last: bool) -> anyhow::Result<()> {
    sweep(state, id, last, None).await
}

/// The same sweep under a lease the caller holds (see [`claim`]): the
/// lease is renewed as the sweep goes, and the sweep stops, before it
/// deletes anything more, once the lease is someone else's.
pub async fn sweep_step_held(state: &AppState, held: &Held, last: bool) -> anyhow::Result<()> {
    sweep(state, held.id, last, Some(held)).await
}

async fn sweep(state: &AppState, id: i64, last: bool, held: Option<&Held>) -> anyhow::Result<()> {
    let db = &state.db;
    let mut after = Uuid::nil();
    loop {
        let sessions: Vec<Uuid> = sqlx::query_scalar(
            "SELECT session_id FROM deleted_sessions
              WHERE deletion_id = $1 AND session_id > $2 AND swept_at IS NULL
              ORDER BY session_id LIMIT 200",
        )
        .bind(id)
        .bind(after)
        .fetch_all(db)
        .await?;
        let Some(&end) = sessions.last() else { break };
        after = end;
        for session in sessions {
            keep(state, held).await?;
            sweep_session(state, id, session, held).await?;
            if last {
                sqlx::query(
                    "UPDATE deleted_sessions SET swept_at = now()
                      WHERE session_id = $1 AND swept_at IS NULL",
                )
                .bind(session)
                .execute(db)
                .await?;
            }
        }
    }
    if last {
        let mut tx = db.begin().await?;
        let done = sqlx::query(
            "UPDATE deletions SET state = 'completed', completed_at = now(), last_error = NULL
              WHERE id = $1 AND state = 'sweeping'",
        )
        .bind(id)
        .execute(&mut *tx)
        .await?;
        if done.rows_affected() == 1 {
            // The counting is over; the work table is not part of the
            // record.
            sqlx::query("DELETE FROM deletion_objects WHERE deletion_id = $1")
                .bind(id)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
    }
    Ok(())
}

async fn work(state: &AppState, job: &Job) -> anyhow::Result<()> {
    let held = Held {
        id: job.id,
        token: job.lease_token,
    };
    if job.state == "pending" {
        rows(state, job.id, Some(&held)).await?;
        // The first sweep, at once: most of the data goes now.
        sweep(state, job.id, false, Some(&held)).await
    } else {
        sweep(state, job.id, true, Some(&held)).await
    }
}

/// The connections a step runs on: its own few, on which Postgres ends a
/// statement that waits for a lock longer than [`LOCK_WAIT`] or runs
/// longer than [`STATEMENT_TIMEOUT`]. The lease renewals and the release
/// stay on the server's pool, out of reach of anything the step waits
/// for. Needs a direct connection or a pooler in session mode, as the
/// guarded deletes do. Every connection carries `name`, by which
/// [`end_step_connections`] ends them should the step be dropped.
fn step_pool(state: &AppState, name: String) -> sqlx::PgPool {
    let ms = |d: Duration| d.as_millis().clamp(1, i32::MAX as u128).to_string();
    let lock = ms(state.config.deletion_lock_wait);
    let statement = ms(state.config.deletion_statement_timeout);
    PgPoolOptions::new()
        .max_connections(STEP_CONNECTIONS)
        .min_connections(0)
        .acquire_timeout(Duration::from_secs(30))
        // The pool lives as long as one step: its connections are not
        // closed and replaced while the step runs.
        .idle_timeout(None)
        .max_lifetime(None)
        // Set on the session rather than as startup options, which some
        // poolers refuse. A transaction left open and idle (its step
        // dropped between two statements) is ended by Postgres after
        // the statement timeout at the latest.
        .after_connect(move |conn, _| {
            let (lock, statement, name) = (lock.clone(), statement.clone(), name.clone());
            Box::pin(async move {
                sqlx::query(
                    "SELECT set_config('lock_timeout', $1, false),
                            set_config('statement_timeout', $2, false),
                            set_config('idle_in_transaction_session_timeout', $2, false),
                            set_config('application_name', $3, false)",
                )
                .bind(lock)
                .bind(statement)
                .bind(name)
                .execute(conn)
                .await?;
                Ok(())
            })
        })
        .connect_lazy_with((*state.db.connect_options()).clone())
}

/// Aborts the lease renewals, and ends the step's connections unless the
/// step finished, when it is dropped: also when the step panics or the
/// future running it is dropped, so that no renewal outlives its step.
struct StepGuard {
    renewer: Option<JoinHandle<()>>,
    db: sqlx::PgPool,
    name: String,
    deletion: i64,
    finished: bool,
}

impl Drop for StepGuard {
    fn drop(&mut self) {
        if let Some(r) = self.renewer.take() {
            r.abort();
        }
        if self.finished {
            return;
        }
        let (db, name, deletion) = (self.db.clone(), self.name.clone(), self.deletion);
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move {
                if let Err(e) = end_step_connections(&db, &name).await {
                    tracing::warn!(deletion, error = %e,
                        "ending a dropped step's connections failed; their own timeouts end them");
                }
            });
        }
    }
}

/// Do the job's next step while renewing its lease on a timer, a third of
/// the lease apart, whatever the step is doing: one session's final
/// assessment, or one storage listing, may take longer than the lease.
/// The step itself also renews before it deletes anything ([`keep`]).
/// When a renewal finds the lease is someone else's, or the step runs
/// past its limit, the step is dropped where it stands and ends with an
/// error: tried again later, by whoever holds the lease then. Its
/// connections are then ended (`pg_terminate_backend`), so that nothing
/// it began, a transaction or a statement waiting for a lock, outlives
/// it holding locks.
async fn work_renewing(state: &AppState, job: &Job) -> anyhow::Result<()> {
    let token = Uuid::new_v4().simple().to_string();
    let name = step_application_name(state.db.connect_options().get_application_name(), &token);
    let pool = step_pool(state, name.clone());
    let on_step = AppState {
        db: pool.clone(),
        ..state.clone()
    };
    let mut guard = StepGuard {
        renewer: None,
        db: state.db.clone(),
        name,
        deletion: job.id,
        finished: false,
    };
    let (result, finished) = renewing(state, &on_step, job, &mut guard).await;
    if !finished {
        if let Err(e) = end_step_connections(&state.db, &guard.name).await {
            tracing::warn!(deletion = job.id, error = %e,
                "ending a stopped step's connections failed; their own timeouts end them");
        }
    }
    guard.finished = true;
    drop(guard);
    tokio::spawn(async move { pool.close().await });
    result
}

/// The step, beside the timer that renews its lease; `guard` stops the
/// timer whatever happens. `false`: the step was dropped before it
/// finished.
async fn renewing(
    state: &AppState,
    on_step: &AppState,
    job: &Job,
    guard: &mut StepGuard,
) -> (anyhow::Result<()>, bool) {
    let held = Held {
        id: job.id,
        token: job.lease_token,
    };
    let every = (state.config.deletion_lease / 3).max(Duration::from_millis(50));
    let limit = state.config.deletion_step_limit;
    let assessing = Arc::new(Mutex::new(None));
    let step = tokio::time::timeout(
        limit,
        ASSESSING.scope(assessing.clone(), work(on_step, job)),
    );
    tokio::pin!(step);
    // The renewals run in a task of their own. A renewal can wait for
    // the deletion's row while the step's own transaction holds it; were
    // it awaited here, the step would not be polled meanwhile and would
    // never let go.
    let (lost_tx, mut lost) = tokio::sync::oneshot::channel::<()>();
    guard.renewer = Some(tokio::spawn({
        let state = state.clone();
        async move {
            let mut ticker = tokio::time::interval(every);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            ticker.tick().await; // the first tick is immediate
            loop {
                ticker.tick().await;
                match renew(&state, &held).await {
                    Ok(true) => {}
                    Ok(false) => {
                        let _ = lost_tx.send(());
                        return;
                    }
                    // Tried again at the next tick; `keep` decides
                    // before anything is deleted.
                    Err(e) => {
                        tracing::warn!(deletion = held.id, error = %e, "lease renewal failed")
                    }
                }
            }
        }
    }));
    let out = tokio::select! {
        r = &mut step => match r {
            Ok(r) => (r, true),
            Err(_) => {
                let e = anyhow::anyhow!(
                    "the step ran longer than {limit:?} and was stopped; it is tried again"
                );
                // Stopped in a final assessment: that assessment did not
                // get done in time, which counts like a give-up.
                let session = *assessing.lock().unwrap_or_else(|p| p.into_inner());
                let e = match session {
                    Some(session) => e.context(AssessmentGaveUp { session }),
                    None => e,
                };
                (Err(e), false)
            }
        },
        Ok(()) = &mut lost => (
            Err(anyhow::anyhow!(
                "the lease on deletion {} was lost; another worker has it",
                job.id
            )),
            false,
        ),
    };
    if let Some(r) = guard.renewer.take() {
        r.abort();
    }
    out
}

/// Take one due deletion and do its next step. `false`: none was due.
pub async fn run_one(state: &AppState) -> anyhow::Result<bool> {
    let Some(job) = claim_job(state).await? else {
        return Ok(false);
    };
    let result = work_renewing(state, &job).await;
    let (error, retry) = match &result {
        Ok(()) => (None, 0.0),
        Err(e) => (Some(format!("{e:#}")), RETRY_AFTER.as_secs_f64()),
    };
    let gave_up = result
        .as_ref()
        .err()
        .is_some_and(|e| e.downcast_ref::<AssessmentGaveUp>().is_some());
    if let Some(e) = &error {
        tracing::warn!(deletion = job.id, error = %e, "deletion step failed; it is tried again");
    } else {
        tracing::info!(deletion = job.id, scope = %job.scope, session = ?job.session_id,
            device = %job.device_id, actor = %job.actor, reason = %job.reason,
            step = %job.state, "deletion step done");
    }
    // Only the holder lets go: a worker that lost its lease leaves the
    // row to whoever has it now.
    sqlx::query(
        "UPDATE deletions
            SET lease_until = NULL, lease_token = NULL,
                last_error = COALESCE($3, last_error),
                not_before = GREATEST(not_before, now() + make_interval(secs => $4)),
                assessment_give_ups = assessment_give_ups + $5::int
          WHERE id = $1 AND lease_token = $2",
    )
    .bind(job.id)
    .bind(job.lease_token)
    .bind(error)
    .bind(retry)
    .bind(i32::from(gave_up))
    .execute(&state.db)
    .await?;
    Ok(true)
}

/// Work until no deletion is due. Returns how many steps it took.
pub async fn run_until_idle(state: &AppState) -> anyhow::Result<u64> {
    let mut n = 0;
    while run_one(state).await? {
        n += 1;
    }
    Ok(n)
}

/// The worker (`SEGCAP_DELETION_WORKER`).
pub fn spawn(state: &AppState, shutdown: CancellationToken) -> Option<JoinHandle<()>> {
    if !state.config.deletion_worker {
        return None;
    }
    let state = state.clone();
    Some(crate::supervised(
        "deletion worker",
        shutdown,
        POLL,
        move |shutdown| work_loop(state.clone(), shutdown),
    ))
}

async fn work_loop(state: AppState, shutdown: CancellationToken) {
    loop {
        if shutdown.is_cancelled() {
            return;
        }
        match run_one(&state).await {
            Ok(true) => continue,
            Ok(false) => {}
            Err(e) => tracing::warn!(error = %format!("{e:#}"), "deletion worker"),
        }
        tokio::select! {
            _ = shutdown.cancelled() => return,
            _ = tokio::time::sleep(POLL) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_free_connection_is_giving_up_not_failing() {
        let e = anyhow::Error::new(sqlx::Error::PoolTimedOut).context("assessing");
        assert!(gave_up_waiting(&e));
        let e = anyhow::Error::new(sqlx::Error::RowNotFound).context("assessing");
        assert!(!gave_up_waiting(&e));
        let e = anyhow::anyhow!("a configuration document it cannot read");
        assert!(!gave_up_waiting(&e));
    }

    #[test]
    fn a_step_names_its_connections_after_the_server() {
        let token = Uuid::nil().simple().to_string();
        assert_eq!(
            step_application_name(None, &token),
            format!("{STEP_APPLICATION_NAME} {token}")
        );
        assert_eq!(
            step_application_name(Some(" "), &token),
            format!("{STEP_APPLICATION_NAME} {token}")
        );
        assert_eq!(
            step_application_name(Some("segcap-eu"), &token),
            format!("segcap-eu deletion step {token}")
        );
        // A long name gives way; the token stays whole within 63 bytes.
        let long = step_application_name(Some(&"x".repeat(80)), &token);
        assert!(long.len() <= 63, "{long}");
        assert!(long.ends_with(&format!(" {token}")), "{long}");
        // Postgres would rewrite this; the server's part is made printable
        // ASCII first, so the name and its byte count are the ones
        // Postgres keeps.
        assert!(step_application_name(Some("caf\u{e9}"), &token).starts_with("caf? "));
    }

    #[test]
    fn a_give_up_is_found_under_its_context() {
        let e = anyhow::Error::new(sqlx::Error::PoolTimedOut).context(AssessmentGaveUp {
            session: Uuid::nil(),
        });
        assert!(e.downcast_ref::<AssessmentGaveUp>().is_some());
        assert!(format!("{e:#}").contains("was cancelled, gave up waiting or ran out of time"));
    }
}
