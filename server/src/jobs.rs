//! Postgres-backed job queue.
//!
//! Workers claim one job at a time with `FOR UPDATE SKIP LOCKED`, so any
//! number of workers in any number of server processes can share the
//! table. A claim is a lease: if a worker dies mid-job, the job becomes
//! claimable again after [`LEASE`]. Failed attempts are retried with
//! exponential backoff plus jitter up to the job's `max_attempts`, after
//! which the job is marked dead (kept for inspection) and, for
//! verification, the segment is marked `failed`.

use crate::AppState;
use serde::{Deserialize, Serialize};
use sqlx::{Postgres, Transaction};
use std::time::Duration;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub const KIND_VERIFY_SEGMENT: &str = "verify_segment";

/// A claimed job not finished within this long is handed to another worker.
const LEASE: &str = "15 minutes";
/// Idle poll interval; enqueues also wake workers through `jobs_notify`.
const IDLE_POLL: Duration = Duration::from_secs(2);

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
}

pub async fn claim(db: &sqlx::PgPool) -> sqlx::Result<Option<Job>> {
    sqlx::query_as(&format!(
        "UPDATE jobs SET locked_at = now(), attempts = attempts + 1
          WHERE id = (
                SELECT id FROM jobs
                 WHERE dead_at IS NULL AND run_at <= now()
                   AND (locked_at IS NULL OR locked_at < now() - interval '{LEASE}')
                 ORDER BY run_at, id
                 LIMIT 1
                 FOR UPDATE SKIP LOCKED)
      RETURNING id, kind, payload, attempts, max_attempts"
    ))
    .fetch_optional(db)
    .await
}

/// Delay before attempt `attempts + 1`: 2^attempts seconds (capped at
/// 10 minutes), plus up to 25% jitter so retries do not synchronize.
pub fn backoff(attempts: i32) -> Duration {
    let base = 2u64.saturating_pow(attempts.clamp(0, 30) as u32).min(600);
    let jitter = rand::random::<f64>() * 0.25 * base as f64;
    Duration::from_secs_f64(base as f64 + jitter)
}

async fn finish(db: &sqlx::PgPool, id: i64) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM jobs WHERE id = $1")
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

async fn retry_or_bury(state: &AppState, job: &Job, err: &anyhow::Error) -> anyhow::Result<()> {
    let msg = format!("{err:#}");
    if job.attempts >= job.max_attempts {
        tracing::error!(job = job.id, kind = %job.kind, error = %msg, "job gave up");
        sqlx::query(
            "UPDATE jobs SET dead_at = now(), locked_at = NULL, last_error = $2 WHERE id = $1",
        )
        .bind(job.id)
        .bind(&msg)
        .execute(&state.db)
        .await?;
        if job.kind == KIND_VERIFY_SEGMENT {
            if let Ok(p) = serde_json::from_value::<VerifyPayload>(job.payload.clone()) {
                let reason = format!(
                    "verification gave up after {} attempts: {msg}",
                    job.attempts
                );
                crate::verify::mark_failed(state, p.session_id, p.index, &reason).await?;
            }
        }
    } else {
        let delay = backoff(job.attempts);
        tracing::warn!(job = job.id, kind = %job.kind, attempt = job.attempts, ?delay, error = %msg, "job failed, will retry");
        sqlx::query(
            "UPDATE jobs SET locked_at = NULL, last_error = $2,
                    run_at = now() + make_interval(secs => $3)
              WHERE id = $1",
        )
        .bind(job.id)
        .bind(&msg)
        .bind(delay.as_secs_f64())
        .execute(&state.db)
        .await?;
    }
    Ok(())
}

async fn execute(state: &AppState, job: &Job) -> anyhow::Result<()> {
    match job.kind.as_str() {
        KIND_VERIFY_SEGMENT => {
            let p: VerifyPayload = serde_json::from_value(job.payload.clone())?;
            crate::verify::verify_segment(state, p.session_id, p.index).await?;
            Ok(())
        }
        other => anyhow::bail!("unknown job kind {other:?}"),
    }
}

/// Claim and run one job. Returns whether a job was found.
pub async fn run_one(state: &AppState) -> anyhow::Result<bool> {
    let Some(job) = claim(&state.db).await? else {
        return Ok(false);
    };
    match execute(state, &job).await {
        Ok(()) => finish(&state.db, job.id).await?,
        Err(e) => retry_or_bury(state, &job, &e).await?,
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
                    match run_one(&state).await {
                        Ok(true) => continue,
                        Ok(false) => {}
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
            let base = 2f64.powi(a.min(30)).min(600.0);
            assert!(d >= base && d <= base * 1.25, "attempt {a}: {d}");
        }
    }
}
