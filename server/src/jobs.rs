//! Postgres-backed job queue.
//!
//! Workers claim one job at a time with `FOR UPDATE SKIP LOCKED`, so any
//! number of workers in any number of server processes can share the
//! table. A claim is a lease identified by a random `lock_token`: the
//! worker renews it while the job runs, and finishing or rescheduling a job
//! only works while the token still matches, so a worker that lost its
//! lease cannot clobber the new owner's outcome.
//!
//! Two counters with different meanings:
//! - `retries`: transient failures (storage or database unavailable). They
//!   never give up; the delay grows to [`MAX_BACKOFF_SECS`] and stays there.
//! - `attempts`: claims that ended without any outcome, because the worker
//!   panicked, the process died, the lease ran out, or the job hit
//!   [`JOB_TIMEOUT`]. It is incremented at claim and reset whenever the job
//!   returns. A job that keeps killing or hanging its worker reaches
//!   `max_attempts`, is no longer claimed, and is buried by
//!   [`bury_crashed`]; for verification that is a definite `malformed`
//!   verdict, since the input is what crashes the worker.

use crate::verify::FailCode;
use crate::AppState;
use segcap_core::model::SessionId;
use serde::{Deserialize, Serialize};
use sqlx::{Postgres, Transaction};
use std::time::Duration;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub const KIND_VERIFY_SEGMENT: &str = "verify_segment";

/// A claim not renewed within this long is handed to another worker.
const LEASE: Duration = Duration::from_secs(300);
/// Renewal interval while a job runs.
const RENEW_EVERY: Duration = Duration::from_secs(60);
/// A job running longer than this is cancelled and counted like a crash:
/// an input that hangs the verifier must end up buried, not retried forever.
const JOB_TIMEOUT: Duration = Duration::from_secs(3600);
/// Idle poll interval; enqueues also wake workers through `jobs_notify`.
const IDLE_POLL: Duration = Duration::from_secs(2);
/// Ceiling for the retry delay of transient failures.
pub const MAX_BACKOFF_SECS: u64 = 600;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VerifyPayload {
    pub session_id: Uuid,
    pub index: u32,
}

/// Priority of segments uploaded while their session is recording.
pub const PRIORITY_LIVE: i16 = 0;
/// Priority of everything else (a backlog being caught up).
pub const PRIORITY_BACKFILL: i16 = 1;

/// Queue the verification of one segment. Segments of a session that is
/// recording right now go to the live class, which each claim round tries
/// first (see [`claim`]), so a device working through a large backlog
/// holds up anyone's live stream (its own included) by at most one
/// backfill turn.
pub async fn enqueue_verify(
    tx: &mut Transaction<'_, Postgres>,
    payload: &VerifyPayload,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO jobs (kind, payload, priority, device_id)
         VALUES ($1, $2,
                 COALESCE((SELECT CASE WHEN state = 'recording' THEN $4 ELSE $5 END
                             FROM sessions WHERE id = $3), $5),
                 (SELECT device_id FROM sessions WHERE id = $3))",
    )
    .bind(KIND_VERIFY_SEGMENT)
    .bind(sqlx::types::Json(payload))
    .bind(payload.session_id)
    .bind(PRIORITY_LIVE)
    .bind(PRIORITY_BACKFILL)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

#[derive(Debug, sqlx::FromRow)]
pub struct Job {
    pub id: i64,
    pub kind: String,
    pub payload: serde_json::Value,
    pub attempts: i32,
    pub max_attempts: i32,
    pub retries: i32,
    pub lock_token: Uuid,
}

/// Claim the next runnable job: the live class before backfill, and within
/// a class the device that was served longest ago (round-robin by device),
/// then the oldest job. The chosen device's turn is recorded in the same
/// statement.
///
/// `None` means no job was claimable. A round that finds candidates but
/// claims none lost every one of them to claims running at that instant;
/// those commit at once and their jobs then no longer rank, so the claim
/// goes on, after a short pause that doubles each time
/// ([`contention_pause`]), however slow the machine and however many
/// workers claim at once. A class whose candidates all stay out of reach
/// for a [`CLASS_TURN`] gives the next class a turn, so a held live row
/// does not keep a worker from the backfill, and the classes take turns
/// until a job is claimed, both are empty, or the candidates have stayed
/// out of reach for [`CLAIM_PATIENCE`]: rows held by a transaction that
/// does not end, which no claim can take.
///
/// Live comes first within each round, not overall: a backfill turn that
/// has begun runs to its end, so a live job that becomes claimable during
/// it (a new job, or a held row let go) waits for that turn to claim or
/// to end, at most one [`CLASS_TURN`], and is then the first thing the
/// next round tries. Without contention a turn is a single statement, so
/// the wait is that one statement, and a live job that appears while the
/// backfill statement runs can see one backfill job claimed before it.
pub async fn claim(db: &sqlx::PgPool) -> sqlx::Result<Option<Job>> {
    claim_until(db, &CancellationToken::new()).await
}

/// [`claim`], giving up at once (`None`) when `shutdown` is cancelled, so
/// that a held row never delays a shutdown.
pub async fn claim_until(
    db: &sqlx::PgPool,
    shutdown: &CancellationToken,
) -> sqlx::Result<Option<Job>> {
    let deadline = tokio::time::Instant::now() + CLAIM_PATIENCE;
    loop {
        let mut contended = false;
        for priority in [PRIORITY_LIVE, PRIORITY_BACKFILL] {
            let turn_end = (tokio::time::Instant::now() + CLASS_TURN).min(deadline);
            match claim_class(db, priority, turn_end, shutdown).await? {
                Turn::Claimed(job) => return Ok(Some(job)),
                Turn::Empty => {}
                Turn::Contended => contended = true,
                Turn::Shutdown => return Ok(None),
            }
        }
        if !contended || tokio::time::Instant::now() >= deadline {
            return Ok(None);
        }
    }
}

enum Turn {
    Claimed(Job),
    /// Nothing claimable in the class.
    Empty,
    /// Candidates were there until the turn ended, and every round lost
    /// them to other claims.
    Contended,
    Shutdown,
}

/// Rounds on one priority class until a job is claimed, the class has no
/// candidates, or `turn_end` passes.
async fn claim_class(
    db: &sqlx::PgPool,
    priority: i16,
    turn_end: tokio::time::Instant,
    shutdown: &CancellationToken,
) -> sqlx::Result<Turn> {
    #[derive(sqlx::FromRow)]
    struct Claimed {
        candidates: i64,
        id: Option<i64>,
        kind: Option<String>,
        payload: Option<serde_json::Value>,
        attempts: Option<i32>,
        max_attempts: Option<i32>,
        retries: Option<i32>,
        lock_token: Option<Uuid>,
    }
    let mut lost = 0u32;
    loop {
        if shutdown.is_cancelled() {
            return Ok(Turn::Shutdown);
        }
        let c: Claimed = sqlx::query_as(CLAIM_SQL)
            .bind(Uuid::new_v4())
            .bind(LEASE.as_secs_f64())
            .bind(priority)
            .fetch_one(db)
            .await?;
        if let (
            Some(id),
            Some(kind),
            Some(payload),
            Some(attempts),
            Some(max_attempts),
            Some(retries),
            Some(lock_token),
        ) = (
            c.id,
            c.kind,
            c.payload,
            c.attempts,
            c.max_attempts,
            c.retries,
            c.lock_token,
        ) {
            return Ok(Turn::Claimed(Job {
                id,
                kind,
                payload,
                attempts,
                max_attempts,
                retries,
                lock_token,
            }));
        }
        if c.candidates == 0 {
            return Ok(Turn::Empty);
        }
        if tokio::time::Instant::now() >= turn_end {
            return Ok(Turn::Contended);
        }
        tokio::select! {
            _ = shutdown.cancelled() => return Ok(Turn::Shutdown),
            _ = tokio::time::sleep(contention_pause(lost)) => {}
        }
        lost = lost.saturating_add(1);
    }
}

/// How long one [`claim`] keeps at it while candidates are there but every
/// round loses them. Concurrent claims commit in milliseconds; only a row
/// held by a transaction that does not end keeps a claim out this long.
pub const CLAIM_PATIENCE: Duration = Duration::from_secs(10);
/// How long a class whose candidates all stay out of reach keeps the
/// claim before the next class gets a turn.
pub const CLASS_TURN: Duration = Duration::from_millis(250);
/// The longest pause between two rounds of a contended claim.
pub const MAX_CONTENTION_PAUSE: Duration = Duration::from_millis(100);

/// The pause after the `lost`-th round in a row that claimed nothing while
/// candidates were there: from about 1 ms, doubling up to
/// [`MAX_CONTENTION_PAUSE`], with up to 50% jitter so that claimers that
/// lost together do not come back together.
pub fn contention_pause(lost: u32) -> Duration {
    let base = Duration::from_millis(1)
        .saturating_mul(1u32 << lost.min(16))
        .min(MAX_CONTENTION_PAUSE);
    base.mul_f64(1.0 + rand::random::<f64>() * 0.5)
}

/// Claim one job of the priority class `$3` (`$1`: the new lock token,
/// `$2`: the lease in seconds).
///
/// The cost of a claim does not grow with the number of queued jobs. Every
/// read of `jobs` is a probe of the index `jobs_claim (priority,
/// device_id, run_at, id) WHERE dead_at IS NULL`:
///
/// - `dev` lists the devices that have live jobs in the class with a loose
///   index scan: one probe for the smallest device id, then one probe per
///   device for the next larger id. Jobs without a device (their session
///   is gone) form one more group.
/// - `ranked` takes, per listed device, its oldest runnable job: one probe
///   each, reading that device's jobs in `run_at` order until the first
///   one that is not leased (at most the number of workers are).
/// - Only those rows, one per device with queued work, are joined to
///   `devices` and sorted by whose turn it is. The sort is over devices
///   with a backlog, never over jobs.
///
/// `pick` then locks the first ranked job that nobody else is claiming
/// (`SKIP LOCKED`), re-checking that it is still runnable. Two workers
/// claiming at once therefore take the jobs of different devices instead
/// of waiting for each other. The statement always returns one row: the
/// claimed job (or NULLs) and how many candidates were ranked, so the
/// caller can tell an empty class from one whose candidates were all
/// taken by concurrent claims.
///
/// The plan is checked in `server/tests/jobs.rs`.
pub const CLAIM_SQL: &str = "
WITH RECURSIVE dev(id) AS (
        (SELECT j.device_id FROM jobs j
          WHERE j.dead_at IS NULL AND j.priority = $3 AND j.device_id IS NOT NULL
          ORDER BY j.device_id LIMIT 1)
      UNION ALL
        SELECT (SELECT j.device_id FROM jobs j
                 WHERE j.dead_at IS NULL AND j.priority = $3 AND j.device_id > dev.id
                 ORDER BY j.device_id LIMIT 1)
          FROM dev WHERE dev.id IS NOT NULL),
     ranked AS (
        SELECT r.id, r.run_at, c.id AS device_id, d.verify_claimed_at
          FROM dev c
          LEFT JOIN devices d ON d.id = c.id
         CROSS JOIN LATERAL (
                SELECT j.id, j.run_at FROM jobs j
                 WHERE j.dead_at IS NULL AND j.priority = $3 AND j.device_id = c.id
                   AND j.run_at <= now() AND j.attempts < j.max_attempts
                   AND (j.locked_until IS NULL OR j.locked_until < now())
                 ORDER BY j.run_at, j.id LIMIT 1) r
         WHERE c.id IS NOT NULL
        UNION ALL
        (SELECT j.id, j.run_at, NULL::UUID, NULL::TIMESTAMPTZ FROM jobs j
          WHERE j.dead_at IS NULL AND j.priority = $3 AND j.device_id IS NULL
            AND j.run_at <= now() AND j.attempts < j.max_attempts
            AND (j.locked_until IS NULL OR j.locked_until < now())
          ORDER BY j.run_at, j.id LIMIT 1)),
     pick AS (
        SELECT j.id, r.device_id
          FROM ranked r
          JOIN jobs j ON j.id = r.id
         WHERE j.dead_at IS NULL AND j.run_at <= now()
           AND j.attempts < j.max_attempts
           AND (j.locked_until IS NULL OR j.locked_until < now())
         ORDER BY r.verify_claimed_at NULLS FIRST, r.run_at, r.id
         LIMIT 1
           FOR UPDATE OF j SKIP LOCKED),
     turn AS (
        UPDATE devices SET verify_claimed_at = clock_timestamp()
         WHERE id = (SELECT device_id FROM pick)),
     claimed AS (
        UPDATE jobs
           SET lock_token = $1, attempts = attempts + 1,
               locked_until = now() + make_interval(secs => $2)
         WHERE id = (SELECT id FROM pick)
     RETURNING id, kind, payload, attempts, max_attempts, retries, lock_token)
SELECT (SELECT count(*) FROM ranked) AS candidates, c.*
  FROM (SELECT 1) one LEFT JOIN claimed c ON true";

/// Extend the lease. `false`: the job is no longer ours.
pub async fn renew(db: &sqlx::PgPool, job: &Job) -> sqlx::Result<bool> {
    let r = sqlx::query(
        "UPDATE jobs SET locked_until = now() + make_interval(secs => $3)
          WHERE id = $1 AND lock_token = $2",
    )
    .bind(job.id)
    .bind(job.lock_token)
    .bind(LEASE.as_secs_f64())
    .execute(db)
    .await?;
    Ok(r.rows_affected() == 1)
}

/// Delay before the next try after `n` failures: 2^n seconds, capped at
/// [`MAX_BACKOFF_SECS`], plus up to 25% jitter so retries do not
/// synchronize.
pub fn backoff(n: i32) -> Duration {
    let base = 2u64
        .saturating_pow(n.clamp(0, 30) as u32)
        .min(MAX_BACKOFF_SECS);
    let jitter = rand::random::<f64>() * 0.25 * base as f64;
    Duration::from_secs_f64(base as f64 + jitter)
}

/// Delete a finished job. `false`: we had lost the lease.
pub async fn finish(db: &sqlx::PgPool, job: &Job) -> sqlx::Result<bool> {
    let r = sqlx::query("DELETE FROM jobs WHERE id = $1 AND lock_token = $2")
        .bind(job.id)
        .bind(job.lock_token)
        .execute(db)
        .await?;
    Ok(r.rows_affected() == 1)
}

/// Reschedule after a transient failure. Never gives up.
pub async fn retry_later(db: &sqlx::PgPool, job: &Job, err: &str) -> sqlx::Result<bool> {
    let delay = backoff(job.retries);
    tracing::error!(job = job.id, kind = %job.kind, retries = job.retries + 1, ?delay, error = %err, "job failed, will retry");
    let r = sqlx::query(
        "UPDATE jobs
            SET attempts = 0, retries = retries + 1, last_error = $3,
                lock_token = NULL, locked_until = NULL,
                run_at = now() + make_interval(secs => $4)
          WHERE id = $1 AND lock_token = $2",
    )
    .bind(job.id)
    .bind(job.lock_token)
    .bind(err)
    .bind(delay.as_secs_f64())
    .execute(db)
    .await?;
    Ok(r.rows_affected() == 1)
}

/// Release a job whose run crashed. `attempts` stays incremented, so a job
/// that crashes every time is eventually buried.
async fn release_crashed(db: &sqlx::PgPool, job: &Job, err: &str) -> sqlx::Result<()> {
    let delay = backoff(job.attempts);
    tracing::error!(job = job.id, kind = %job.kind, attempts = job.attempts, error = %err, "job crashed");
    sqlx::query(
        "UPDATE jobs
            SET last_error = $3, lock_token = NULL, locked_until = NULL,
                run_at = now() + make_interval(secs => $4)
          WHERE id = $1 AND lock_token = $2",
    )
    .bind(job.id)
    .bind(job.lock_token)
    .bind(err)
    .bind(delay.as_secs_f64())
    .execute(db)
    .await?;
    Ok(())
}

/// Bury jobs that used up `max_attempts` without ever returning, and give
/// their segments a definite verdict. Returns how many were buried.
///
/// One transaction: a job is never left dead with its segment still
/// `uploaded` (which nothing would ever look at again). If anything fails,
/// nothing is buried and the next call starts over.
pub async fn bury_crashed(state: &AppState) -> anyhow::Result<u64> {
    let mut tx = state.db.begin().await?;
    let dead: Vec<(i64, String, serde_json::Value, i32, Option<String>)> = sqlx::query_as(
        "UPDATE jobs SET dead_at = now(), lock_token = NULL, locked_until = NULL
          WHERE dead_at IS NULL AND attempts >= max_attempts
            AND (locked_until IS NULL OR locked_until < now())
      RETURNING id, kind, payload, attempts, last_error",
    )
    .fetch_all(&mut *tx)
    .await?;
    // (session, index, upload id) of the segments failed here.
    let mut failed = Vec::new();
    let mut verify: Vec<(VerifyPayload, i32)> = dead
        .iter()
        .filter(|d| d.1 == KIND_VERIFY_SEGMENT)
        .filter_map(|d| Some((serde_json::from_value(d.2.clone()).ok()?, d.3)))
        .collect();
    verify.sort_by_key(|(p, _)| (p.session_id, p.index));
    // Lock order: every session row this transaction will touch, in id
    // order, before any segment row and before the feed lock that
    // `advance` takes and holds until commit. Locking them one at a time
    // while advancing would hold the feed lock and then wait for a session
    // row, the reverse of what a verifier does (session row, then feed
    // lock): a deadlock.
    let mut sessions: Vec<Uuid> = verify.iter().map(|(p, _)| p.session_id).collect();
    sessions.dedup();
    let mut present = std::collections::HashSet::new();
    for id in sessions {
        if crate::watermark::lock_session(&mut tx, id).await? {
            present.insert(id);
        }
    }
    for (p, attempts) in &verify {
        if !present.contains(&p.session_id) {
            continue;
        }
        let reason = format!(
            "verification did not finish in {attempts} attempts (the file crashes or hangs the verifier)"
        );
        let marked = crate::verify::mark_failed(
            &mut *tx,
            p.session_id,
            p.index,
            None,
            FailCode::Malformed,
            &reason,
        )
        .await?;
        if let Some(upload_id) = marked {
            failed.push((p.session_id, p.index, upload_id));
            state.metrics.verdict(FailCode::Malformed.as_str());
        }
        // `failed` is not final, so the watermark normally stays where it
        // is, now blocked on this index with an error code. Advancing here
        // anyway keeps the rule simple: every transaction that changes a
        // segment's verdict brings the stored watermark up to date.
        if crate::watermark::advance(&mut tx, p.session_id)
            .await?
            .is_some()
        {
            state.metrics.watermark_advanced();
        }
        crate::watermark::notify(&mut *tx, p.session_id).await?;
    }
    tx.commit().await?;
    for (id, kind, _, attempts, last_error) in &dead {
        tracing::error!(job = id, %kind, attempts, last_error = ?last_error, "job buried: it never finished");
    }
    // Whatever a crashed run copied is specific to that upload.
    for (session, index, upload_id) in failed {
        crate::verify::delete_verified_copies(state, SessionId(session), index, &upload_id).await;
    }
    Ok(dead.len() as u64)
}

async fn execute(state: AppState, kind: String, payload: serde_json::Value) -> anyhow::Result<()> {
    match kind.as_str() {
        KIND_VERIFY_SEGMENT => {
            let p: VerifyPayload = serde_json::from_value(payload)?;
            crate::verify::verify_segment(&state, p.session_id, p.index).await?;
            Ok(())
        }
        other => anyhow::bail!("unknown job kind {other:?}"),
    }
}

/// Claim and run one job. Returns whether a job was found.
pub async fn run_one(state: &AppState) -> anyhow::Result<bool> {
    run_one_until(state, &CancellationToken::new()).await
}

/// [`run_one`], but on `shutdown` the running job is cancelled and handed
/// back without counting as a crash.
async fn run_one_until(state: &AppState, shutdown: &CancellationToken) -> anyhow::Result<bool> {
    let Some(job) = claim_until(&state.db, shutdown).await? else {
        return Ok(false);
    };
    // Run on its own task so a panic is contained and observable.
    let mut task = tokio::spawn(execute(
        state.clone(),
        job.kind.clone(),
        job.payload.clone(),
    ));
    let mut ticker = tokio::time::interval(RENEW_EVERY);
    ticker.tick().await; // the first tick is immediate
    let deadline = tokio::time::sleep(JOB_TIMEOUT);
    tokio::pin!(deadline);
    let outcome = loop {
        tokio::select! {
            r = &mut task => break Some(r),
            _ = ticker.tick() => match renew(&state.db, &job).await {
                Ok(true) => {}
                Ok(false) => {
                    tracing::warn!(job = job.id, "lost the job lease; abandoning the run");
                    task.abort();
                    break None;
                }
                Err(e) => tracing::warn!(job = job.id, error = %e, "lease renewal failed"),
            },
            _ = &mut deadline => {
                // Not `retry_later`: that would reset `attempts`, and a
                // file that hangs the verifier would be retried forever.
                task.abort();
                release_crashed(&state.db, &job, &format!("timed out after {JOB_TIMEOUT:?}"))
                    .await?;
                break None;
            }
            _ = shutdown.cancelled() => {
                task.abort();
                sqlx::query(
                    "UPDATE jobs SET attempts = greatest(attempts - 1, 0),
                            lock_token = NULL, locked_until = NULL
                      WHERE id = $1 AND lock_token = $2",
                )
                .bind(job.id)
                .bind(job.lock_token)
                .execute(&state.db)
                .await?;
                tracing::info!(job = job.id, "job handed back for shutdown");
                break None;
            }
        }
    };
    match outcome {
        None => {}
        Some(Ok(Ok(()))) => {
            if !finish(&state.db, &job).await? {
                tracing::warn!(job = job.id, "job finished after losing its lease");
            }
        }
        Some(Ok(Err(e))) => {
            retry_later(&state.db, &job, &format!("{e:#}")).await?;
        }
        Some(Err(join)) => {
            release_crashed(&state.db, &job, &format!("worker task failed: {join}")).await?;
        }
    }
    Ok(true)
}

pub fn spawn_workers(
    state: &AppState,
    n: usize,
    shutdown: CancellationToken,
) -> Vec<JoinHandle<()>> {
    (0..n)
        .map(|i| {
            let state = state.clone();
            let shutdown = shutdown.clone();
            tokio::spawn(async move {
                tracing::debug!(worker = i, "verify worker started");
                while !shutdown.is_cancelled() {
                    match run_one_until(&state, &shutdown).await {
                        Ok(true) => continue,
                        Ok(false) => {
                            if let Err(e) = bury_crashed(&state).await {
                                tracing::error!(worker = i, error = %format!("{e:#}"), "bury_crashed failed");
                            }
                            if let Err(e) = crate::verify::sweep_stale_copies(&state, 64).await {
                                tracing::warn!(worker = i, error = %format!("{e:#}"), "stale copy sweep failed");
                            }
                        }
                        Err(e) => {
                            tracing::error!(worker = i, error = %format!("{e:#}"), "job loop error")
                        }
                    }
                    tokio::select! {
                        _ = shutdown.cancelled() => break,
                        _ = state.jobs_notify.notified() => {}
                        _ = tokio::time::sleep(IDLE_POLL) => {}
                    }
                }
                tracing::debug!(worker = i, "verify worker stopped");
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_contended_claim_pauses_longer_each_round_up_to_a_cap() {
        let mut prev = Duration::ZERO;
        for lost in 0..40 {
            let p = contention_pause(lost);
            let base = Duration::from_millis(1u64 << lost.min(16)).min(MAX_CONTENTION_PAUSE);
            assert!(p >= base && p <= base.mul_f64(1.5), "round {lost}: {p:?}");
            assert!(
                p >= prev.mul_f64(1.0 / 1.5),
                "round {lost}: {p:?} after {prev:?}"
            );
            prev = p;
        }
        assert!(contention_pause(1000) <= MAX_CONTENTION_PAUSE.mul_f64(1.5));
    }

    #[test]
    fn backoff_grows_and_caps() {
        for a in 0..40 {
            let d = backoff(a).as_secs_f64();
            let base = 2f64.powi(a.min(30)).min(MAX_BACKOFF_SECS as f64);
            assert!(d >= base && d <= base * 1.25, "attempt {a}: {d}");
        }
    }
}
