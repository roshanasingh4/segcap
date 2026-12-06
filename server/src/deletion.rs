//! Deleting a session, or everything of a device, on an administrator's
//! request. `docs/storage.md` ("Deletion") is the reference.
//!
//! A request is a row in `deletions`: the job and its audit record. A
//! worker takes it under a lease and works through it in steps that can
//! each be repeated, so a worker that dies is simply replaced:
//!
//! 1. Rows. Per session, in one transaction and under the session lock:
//!    a tombstone, a `deletion` entry in the ledger (entries stay; the
//!    session's ledger is closed), then the session row and with it its
//!    segments, events and facts. From the commit on, nothing for the
//!    session is accepted: registering its id again is refused by a
//!    database trigger, uploads by the tombstone.
//! 2. First sweep: every object under the session's two key prefixes is
//!    deleted and its multipart uploads are aborted.
//! 3. Last sweep, after the presigned URL lifetime plus a margin: a URL
//!    issued before step 1 can write until it expires, and a verifier
//!    that was mid-copy can leave a copy. Then the tombstone is marked
//!    swept and the deletion completed.
//!
//! Until a tombstone is swept the storage job leaves the session's keys
//! alone: the objects are neither counted as unexplained nor do they
//! trip its circuit breaker.

use crate::storage::{UPLOADS_PREFIX, VERIFIED_PREFIX};
use crate::AppState;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::time::Duration;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// How long a worker may hold a deletion before another takes it over.
pub const LEASE: Duration = Duration::from_secs(600);
/// Added to the presigned URL lifetime before the last sweep.
pub const SWEEP_MARGIN: Duration = Duration::from_secs(120);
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
pub async fn find(db: &sqlx::PgPool, session: Option<Uuid>, device: Uuid) -> sqlx::Result<Found> {
    const WHICH: &str = "($1::UUID IS NULL AND s.device_id = $2) OR s.id = $1";
    let (sessions, stored_bytes): (i64, i64) = sqlx::query_as(&format!(
        "SELECT count(*), COALESCE(sum(stored_video_bytes + stored_events_bytes), 0)::bigint
           FROM sessions s WHERE {WHICH}"
    ))
    .bind(session)
    .bind(device)
    .fetch_one(db)
    .await?;
    let (segments, uploads_in_progress): (i64, i64) = sqlx::query_as(&format!(
        "SELECT count(*), count(*) FILTER (WHERE g.state = 'pending')
           FROM segments g JOIN sessions s ON s.id = g.session_id WHERE {WHICH}"
    ))
    .bind(session)
    .bind(device)
    .fetch_one(db)
    .await?;
    let (payable, entries): (i64, i64) = sqlx::query_as(
        "SELECT COALESCE(sum(accepted_hns + adjusted_hns), 0)::bigint,
                COALESCE(sum(entries), 0)::bigint
           FROM ledger_sessions l
          WHERE deleted_at IS NULL
            AND (($1::UUID IS NULL AND l.device_id = $2) OR l.session_id = $1)",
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
pub async fn record(db: &sqlx::PgPool, r: &Request) -> sqlx::Result<i64> {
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

async fn claim(db: &sqlx::PgPool) -> sqlx::Result<Option<Job>> {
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
    .bind(LEASE.as_secs_f64())
    .fetch_optional(db)
    .await
}

/// Add to a deletion's `removed` counts.
async fn add_removed(db: &sqlx::PgPool, id: i64, add: &Removed) -> sqlx::Result<()> {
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

/// Remove one session's rows, leaving a tombstone and closing its
/// ledger. One transaction. `false`: the session was not there (any
/// more), nothing changed.
pub async fn delete_session_rows(
    db: &sqlx::PgPool,
    deletion: i64,
    session: Uuid,
    actor: &str,
    reason: &str,
) -> sqlx::Result<bool> {
    let mut tx = db.begin().await?;
    // The lock a registration of this id takes too (migration 0010).
    sqlx::query("SELECT pg_advisory_xact_lock(session_deletion_key($1))")
        .bind(session)
        .execute(&mut *tx)
        .await?;
    // Session row first, as everywhere.
    let row: Option<(Uuid, DateTime<Utc>)> =
        sqlx::query_as("SELECT device_id, started_at FROM sessions WHERE id = $1 FOR UPDATE")
            .bind(session)
            .fetch_optional(&mut *tx)
            .await?;
    let Some((device, started_at)) = row else {
        return Ok(false);
    };
    let segments: i64 = sqlx::query_scalar("SELECT count(*) FROM segments WHERE session_id = $1")
        .bind(session)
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

    // The ledger keeps its entries and its numbers. It gains one entry
    // that says the session was deleted, by whom and why; what it showed
    // of the recording (signal spans, application names) goes.
    sqlx::query(
        "INSERT INTO ledger_sessions (session_id, device_id, started_at) VALUES ($1, $2, $3)
         ON CONFLICT (session_id) DO NOTHING",
    )
    .bind(session)
    .bind(device)
    .bind(started_at)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "WITH h AS (SELECT * FROM ledger_sessions WHERE session_id = $1 FOR UPDATE)
         INSERT INTO ledger_entries
                (session_id, device_id, seq, kind, rule_version, rule_key,
                 accepted_delta_hns, accepted_hns, rejected, adjusted_hns,
                 assessed_through, actor, reason, detail)
         SELECT h.session_id, h.device_id, h.entries + 1, 'deletion', $2, h.rule_key,
                0, h.accepted_hns, h.rejected, h.adjusted_hns, h.assessed_through, $3, $4,
                jsonb_build_object('deletion_id', $5::bigint)
           FROM h WHERE h.deleted_at IS NULL",
    )
    .bind(session)
    .bind(crate::ledger::rules::RULE_VERSION)
    .bind(actor)
    .bind(reason)
    .bind(deletion)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE ledger_sessions
            SET deleted_at = now(), signals = '[]'::jsonb, pending_hns = 0,
                entries = entries + 1, updated_at = now()
          WHERE session_id = $1 AND deleted_at IS NULL",
    )
    .bind(session)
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
                '{segments}', to_jsonb(COALESCE((removed->>'segments')::bigint, 0) + $2))
          WHERE id = $1",
    )
    .bind(deletion)
    .bind(segments)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(true)
}

/// Step 1: the rows. For a device: lock the device out, then its
/// sessions one by one, then the device itself.
pub async fn rows_step(state: &AppState, id: i64) -> anyhow::Result<()> {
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
        delete_session_rows(db, id, session, &actor, &reason).await?;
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
                let next: Option<Uuid> = sqlx::query_scalar(
                    "SELECT id FROM sessions WHERE device_id = $1 ORDER BY id LIMIT 1",
                )
                .bind(device)
                .fetch_optional(db)
                .await?;
                let Some(session) = next else { break };
                delete_session_rows(db, id, session, &actor, &reason).await?;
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
            // The device's own configuration goes; the trail of who set
            // what stays.
            sqlx::query("DELETE FROM remote_config WHERE device_id = $1")
                .bind(device)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            if gone.rows_affected() == 1 {
                add_removed(
                    db,
                    id,
                    &Removed {
                        device: true,
                        ..Removed::default()
                    },
                )
                .await?;
            }
            break;
        }
    }
    let wait = state.config.presign_ttl + SWEEP_MARGIN;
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

/// Delete every object under the session's keys and abort its multipart
/// uploads.
async fn sweep_session(state: &AppState, session: Uuid) -> anyhow::Result<Removed> {
    let mut removed = Removed::default();
    for root in [UPLOADS_PREFIX, VERIFIED_PREFIX] {
        let prefix = format!("{root}{session}/");
        // Deleting changes the listing: start over until a listing is
        // empty rather than follow continuation tokens.
        loop {
            let (objects, _) = state.storage.list_objects(&prefix, None).await?;
            if objects.is_empty() {
                break;
            }
            for o in objects {
                state.storage.try_delete(&o.key).await?;
                removed.objects += 1;
                removed.bytes += o.size as i64;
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
        for u in uploads {
            state
                .storage
                .try_abort_multipart(&u.key, &u.upload_id)
                .await?;
            removed.multipart_uploads += 1;
        }
        match next {
            Some(n) => marker = Some(n),
            None => break,
        }
    }
    Ok(removed)
}

/// Steps 2 and 3: sweep the objects of every session the deletion
/// removed. With `last`, the tombstones are marked swept and the
/// deletion completed.
pub async fn sweep_step(state: &AppState, id: i64, last: bool) -> anyhow::Result<()> {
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
            let removed = sweep_session(state, session).await?;
            add_removed(db, id, &removed).await?;
            if last {
                sqlx::query("UPDATE deleted_sessions SET swept_at = now() WHERE session_id = $1")
                    .bind(session)
                    .execute(db)
                    .await?;
            }
        }
    }
    if last {
        sqlx::query(
            "UPDATE deletions SET state = 'completed', completed_at = now(), last_error = NULL
              WHERE id = $1 AND state = 'sweeping'",
        )
        .bind(id)
        .execute(db)
        .await?;
    }
    Ok(())
}

async fn work(state: &AppState, job: &Job) -> anyhow::Result<()> {
    if job.state == "pending" {
        rows_step(state, job.id).await?;
        // The first sweep, at once: most of the data goes now.
        sweep_step(state, job.id, false).await
    } else {
        sweep_step(state, job.id, true).await
    }
}

/// Take one due deletion and do its next step. `false`: none was due.
pub async fn run_one(state: &AppState) -> anyhow::Result<bool> {
    let Some(job) = claim(&state.db).await? else {
        return Ok(false);
    };
    let result = work(state, &job).await;
    let (error, retry) = match &result {
        Ok(()) => (None, 0.0),
        Err(e) => (Some(format!("{e:#}")), RETRY_AFTER.as_secs_f64()),
    };
    if let Some(e) = &error {
        tracing::warn!(deletion = job.id, error = %e, "deletion step failed; it is tried again");
    } else {
        tracing::info!(deletion = job.id, scope = %job.scope, session = ?job.session_id,
            device = %job.device_id, actor = %job.actor, reason = %job.reason,
            step = %job.state, "deletion step done");
    }
    sqlx::query(
        "UPDATE deletions
            SET lease_until = NULL, lease_token = NULL,
                last_error = COALESCE($3, last_error),
                not_before = GREATEST(not_before, now() + make_interval(secs => $4))
          WHERE id = $1 AND lease_token = $2",
    )
    .bind(job.id)
    .bind(job.lease_token)
    .bind(error)
    .bind(retry)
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
    Some(tokio::spawn(async move {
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
    }))
}
