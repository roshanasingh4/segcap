//! segcap-server: ingest API, verification workers and HLS playlists.
//!
//! Recorders enrol, register sessions and upload segments straight to
//! object storage through presigned URLs; this crate hands out those URLs,
//! verifies every uploaded segment, advances each session's processed
//! watermark and serves playlists, the dashboard's read routes and the
//! admin routes. The HTTP contract is `docs/api.md`; deployment and every
//! setting are in `docs/deploy.md`.
//!
//! Entry points:
//!
//! - [`run`]: the production server. Reads nothing itself; the binary
//!   (`src/main.rs`) builds a [`config::Config`] from the environment and
//!   calls it.
//! - [`serve`]: the API on a listener plus every background task, until a
//!   cancellation token fires. [`connect_db`] opens the pool and runs the
//!   embedded migrations ([`MIGRATOR`], `server/migrations`).
//! - [`api::router`]: the routes.
//!
//! Background tasks started by [`serve`]:
//!
//! - [`jobs`] and [`verify`]: the Postgres job queue and the verification
//!   workers that turn `uploaded` into `verified` or `failed`.
//! - [`watermark`]: the stored processed watermark and the `LISTEN`
//!   task that wakes long polls on any instance.
//! - [`lifecycle`]: the storage job (stale uploads, orphans, retention),
//!   with [`usage`] for accounting (`docs/storage.md`).
//! - [`ledger`]: the ledger of accepted time (`docs/ledger.md`).
//! - [`deletion`]: deletion on request (`docs/storage.md`, "Deletion").
//!
//! Everything is exposed as a library so integration tests can start the
//! real server in-process against a throwaway database and an in-process
//! S3-compatible store (module `testing`, feature `testing`).

/// A query text put together with `format!` from pieces of SQL that are
/// constants of this crate (column lists, shared clauses, a column chosen
/// by a `match`), for sqlx, which takes only literal strings without a
/// wrapper. Every value from a request or the database is a bind
/// parameter (`$1`, ...), never part of the text: keep it that way at
/// every use. The one other kind of piece is in [`testing`]: the names of
/// the test databases it creates (generated from a UUID) and drops
/// (quoted as identifiers), which Postgres takes in no bind parameter.
macro_rules! sql {
    ($($arg:tt)*) => {
        sqlx::AssertSqlSafe(format!($($arg)*))
    };
}

pub mod api;
pub mod auth;
pub mod config;
pub mod deletion;
pub mod error;
pub mod jobs;
pub mod ledger;
pub mod lifecycle;
pub mod metrics;
pub mod mp4scan;
pub mod playlist;
pub mod ratelimit;
pub mod remote_config;
pub mod storage;
#[cfg(feature = "testing")]
pub mod testing;
pub mod usage;
pub mod verify;
pub mod watermark;

use crate::config::Config;
use crate::metrics::Metrics;
use crate::ratelimit::RateLimiter;
use crate::storage::Storage;
use crate::verify::SegmentProber;
use anyhow::Context;
use axum::Router;
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;
use std::future::IntoFuture;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::{broadcast, Notify, Semaphore};
use tokio_util::sync::CancellationToken;

pub static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations");

/// Shared by every request handler and worker. Cheap to clone.
#[derive(Clone)]
pub struct AppState {
    pub db: PgPool,
    pub storage: Storage,
    pub config: Arc<Config>,
    pub prober: Arc<dyn SegmentProber>,
    /// Poked whenever a job is enqueued so idle workers wake immediately.
    pub jobs_notify: Arc<Notify>,
    pub enroll_limiter: Arc<RateLimiter>,
    /// Admission control: one permit per running API request.
    pub request_slots: Arc<Semaphore>,
    /// Process-local counters for `/metrics`.
    pub metrics: Arc<Metrics>,
    /// Ids of sessions whose watermark changed, fanned out from Postgres
    /// `NOTIFY` by [`watermark::spawn_listener`] to waiting long polls.
    pub watermark_tx: broadcast::Sender<uuid::Uuid>,
    /// Admission for waiting watermark long polls (they hold no request
    /// slot while they wait).
    pub long_polls: Arc<watermark::LongPolls>,
    /// The last `/readyz` result, reused for a short while.
    pub readiness: Arc<api::watermark::ReadinessCache>,
    /// Cancelled when the server starts to shut down. Requests that only
    /// wait (watermark long polls) answer with what they have, so the
    /// drain does not take as long as the longest poll.
    pub closing: CancellationToken,
    /// The storage totals `/metrics` reports, reused for a short while.
    pub usage_cache: Arc<usage::UsageCache>,
}

impl AppState {
    pub fn new(config: Config, db: PgPool, prober: Arc<dyn SegmentProber>) -> Self {
        let storage = Storage::new(&config.s3, config.presign_ttl);
        let request_slots = Arc::new(Semaphore::new(config.limits.max_concurrent_requests));
        Self {
            db,
            storage,
            config: Arc::new(config),
            prober,
            jobs_notify: Arc::new(Notify::new()),
            // 10 attempts at once, then one every 6 s, per client address.
            enroll_limiter: Arc::new(RateLimiter::new(10, Duration::from_secs(6))),
            request_slots,
            metrics: Arc::new(Metrics::default()),
            watermark_tx: broadcast::channel(1024).0,
            long_polls: Arc::new(watermark::LongPolls::default()),
            readiness: Arc::new(api::watermark::ReadinessCache::default()),
            closing: CancellationToken::new(),
            usage_cache: Arc::new(usage::UsageCache::default()),
        }
    }
}

pub async fn connect_db(url: &str) -> anyhow::Result<PgPool> {
    let pool = PgPoolOptions::new()
        .max_connections(16)
        .acquire_timeout(Duration::from_secs(10))
        .connect(url)
        .await
        .context("connect to Postgres")?;
    MIGRATOR.run(&pool).await.context("run migrations")?;
    Ok(pool)
}

/// How long in-flight requests get to finish once shutdown has begun.
/// Past that the remaining connections are dropped: an orchestrator
/// would kill the process soon after anyway, without the workers having
/// handed their jobs back.
pub const DRAIN_TIMEOUT: Duration = Duration::from_secs(20);

/// How long closing the database pool may take at shutdown.
const POOL_CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a shutdown waits for a run of the storage job to stop on its
/// own before cancelling it.
pub const STORAGE_JOB_STOP_TIMEOUT: Duration = Duration::from_secs(5);

/// Serve the API on `listener` and run the verification workers and the
/// storage job until `shutdown` is cancelled. Then, in this order: the listener stops
/// accepting, waiting long polls answer with what they have, in-flight
/// requests finish (for at most [`DRAIN_TIMEOUT`]), each worker hands
/// the job it is on back to the queue, and the watermark listener ends.
/// The database pool is left open: it belongs to the caller (see
/// [`close_db`]).
pub async fn serve(
    state: AppState,
    listener: TcpListener,
    shutdown: CancellationToken,
) -> anyhow::Result<()> {
    let workers = jobs::spawn_workers(&state, state.config.verify_workers, shutdown.clone());
    let listener_task = watermark::spawn_listener(&state, shutdown.clone());
    let storage_job = lifecycle::spawn(&state, shutdown.clone());
    let ledger_worker = ledger::spawn(&state, shutdown.clone());
    let deletion_worker = deletion::spawn(&state, shutdown.clone());
    let closing = state.closing.clone();
    let app: Router = api::router(state);
    let addr = listener.local_addr()?;
    tracing::info!(%addr, "listening");
    let http = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown({
        let shutdown = shutdown.clone();
        async move {
            shutdown.cancelled().await;
            closing.cancel();
        }
    })
    .into_future();
    let drain_over = async {
        shutdown.cancelled().await;
        tokio::time::sleep(DRAIN_TIMEOUT).await;
    };
    let result = tokio::select! {
        r = http => r,
        _ = drain_over => {
            tracing::warn!(
                timeout = ?DRAIN_TIMEOUT,
                "requests still in flight after the drain timeout; dropping them"
            );
            Ok(())
        }
    };
    // The HTTP side is down; stop the workers too (no-op if already cancelled).
    shutdown.cancel();
    for w in workers {
        let _ = w.await;
    }
    let _ = listener_task.await;
    // The ledger worker finishes the session it is on (one transaction).
    if let Some(w) = ledger_worker {
        let _ = w.await;
    }
    // A deletion stopped between two objects is taken up again when its
    // lease runs out: every step can be repeated.
    if let Some(w) = deletion_worker {
        w.abort();
        let _ = w.await;
    }
    // A run in progress stops before its next object and records what
    // it did. One guarded delete may be waiting on a row lock or on
    // storage, for longer than a shutdown should take; past the timeout
    // the task is cancelled where it stands. That is safe at any point:
    // its transaction rolls back, closing its lock connection releases
    // the job lock, and an audit row without `completed_at` already
    // means "outcome unknown, a later run looks again".
    if let Some(mut job) = storage_job {
        if tokio::time::timeout(STORAGE_JOB_STOP_TIMEOUT, &mut job)
            .await
            .is_err()
        {
            tracing::warn!(
                timeout = ?STORAGE_JOB_STOP_TIMEOUT,
                "storage job still busy at shutdown; cancelling the run"
            );
            job.abort();
            let _ = job.await;
        }
    }
    tracing::info!("shut down cleanly");
    result.context("HTTP server")
}

/// Close the database pool: idle connections now, the others as they
/// are given back, waiting at most a few seconds for those. For the end
/// of a shutdown, after [`serve`] has returned.
/// Run a background worker and start it again if it panics.
///
/// A worker is one long loop. A panic in it (a bug, or a panic inside a
/// library it calls) would otherwise end the task silently while the
/// server keeps answering: the queue it drains would only grow. Here the
/// panic is logged, and after `pause` the loop starts afresh. The task
/// ends when the worker returns, which it does on shutdown.
pub fn supervised<F, Fut>(
    name: &'static str,
    shutdown: CancellationToken,
    pause: Duration,
    worker: F,
) -> tokio::task::JoinHandle<()>
where
    F: Fn(CancellationToken) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    tokio::spawn(async move {
        loop {
            let run = tokio::spawn(worker(shutdown.clone()));
            match run.await {
                Ok(()) => return,
                Err(e) if e.is_panic() => {
                    tracing::error!(worker = name, error = %e, "a worker panicked; starting it again");
                }
                Err(_) => return,
            }
            tokio::select! {
                _ = shutdown.cancelled() => return,
                _ = tokio::time::sleep(pause) => {}
            }
        }
    })
}

pub async fn close_db(db: &PgPool) {
    if tokio::time::timeout(POOL_CLOSE_TIMEOUT, db.close())
        .await
        .is_err()
    {
        tracing::warn!("database connections still in use at shutdown");
    }
}

/// Production entry point: config from env, real prober, Ctrl-C/SIGTERM.
/// On either signal the server shuts down as [`serve`] describes and
/// then closes its database connections.
pub async fn run(config: Config) -> anyhow::Result<()> {
    let db = connect_db(&config.database_url).await?;
    let listener = TcpListener::bind(config.bind)
        .await
        .with_context(|| format!("bind {}", config.bind))?;
    let state = AppState::new(config, db.clone(), Arc::new(verify::CoreProber));
    let shutdown = CancellationToken::new();
    tokio::spawn({
        let shutdown = shutdown.clone();
        async move {
            shutdown_signal().await;
            tracing::info!("shutdown signal received");
            shutdown.cancel();
        }
    });
    let result = serve(state, listener, shutdown).await;
    close_db(&db).await;
    result
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {},
        _ = term => {},
    }
}

#[cfg(test)]
mod supervision_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn a_worker_that_panics_is_started_again() {
        let runs = Arc::new(AtomicUsize::new(0));
        let seen = runs.clone();
        let task = supervised(
            "test",
            CancellationToken::new(),
            Duration::from_millis(1),
            move |_| {
                let runs = seen.clone();
                async move {
                    if runs.fetch_add(1, Ordering::SeqCst) < 2 {
                        panic!("on purpose");
                    }
                }
            },
        );
        task.await.unwrap();
        assert_eq!(runs.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn a_panicking_worker_is_not_restarted_after_shutdown() {
        let shutdown = CancellationToken::new();
        shutdown.cancel();
        let runs = Arc::new(AtomicUsize::new(0));
        let seen = runs.clone();
        let task = supervised("test", shutdown, Duration::from_secs(3600), move |_| {
            seen.fetch_add(1, Ordering::SeqCst);
            async { panic!("on purpose") }
        });
        task.await.unwrap();
        assert_eq!(runs.load(Ordering::SeqCst), 1);
    }
}
