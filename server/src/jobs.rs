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

pub async fn enqueue_verify(
    tx: &mut Transaction<'_, Postgres>,
    payload: &VerifyPayload,
) -> sqlx::Result<()> {
    sqlx::query("INSERT INTO jobs (kind, payload) VALUES ($1, $2)")
        .bind(KIND_VERIFY_SEGMENT)
        .bind(sqlx::types::Json(payload))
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

pub async fn claim(db: &sqlx::PgPool) -> sqlx::Result<Option<Job>> {
    sqlx::query_as(
        "UPDATE jobs
            SET lock_token = $1, attempts = attempts + 1,
                locked_until = now() + make_interval(secs => $2)
          WHERE id = (
                SELECT id FROM jobs
                 WHERE dead_at IS NULL AND run_at <= now()
                   AND attempts < max_attempts
                   AND (locked_until IS NULL OR locked_until < now())
                 ORDER BY run_at, id
                 LIMIT 1
                 FOR UPDATE SKIP LOCKED)
      RETURNING id, kind, payload, attempts, max_attempts, retries, lock_token",
    )
    .bind(Uuid::new_v4())
    .bind(LEASE.as_secs_f64())
    .fetch_optional(db)
    .await
}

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
    for (_, kind, payload, attempts, _) in &dead {
        if kind == KIND_VERIFY_SEGMENT {
            if let Ok(p) = serde_json::from_value::<VerifyPayload>(payload.clone()) {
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
                }
            }
        }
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
    let Some(job) = claim(&state.db).await? else {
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
    fn backoff_grows_and_caps() {
        for a in 0..40 {
            let d = backoff(a).as_secs_f64();
            let base = 2f64.powi(a.min(30)).min(MAX_BACKOFF_SECS as f64);
            assert!(d >= base && d <= base * 1.25, "attempt {a}: {d}");
        }
    }
}
