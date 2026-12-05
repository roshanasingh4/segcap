//! segcap-server: ingest API, verification workers and HLS playlists.
//!
//! The binary (`src/main.rs`) is a thin wrapper around [`run`]. Everything
//! is exposed as a library so integration tests can start the real server
//! in-process against a throwaway database and an in-process S3 fake.

pub mod api;
pub mod auth;
pub mod config;
pub mod error;
pub mod jobs;
pub mod metrics;
pub mod mp4scan;
pub mod playlist;
pub mod ratelimit;
pub mod storage;
#[cfg(feature = "testing")]
pub mod testing;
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

/// Serve the API on `listener` and run the verification workers until
/// `shutdown` is cancelled. In-flight requests and the job each worker is
/// on are allowed to finish.
pub async fn serve(
    state: AppState,
    listener: TcpListener,
    shutdown: CancellationToken,
) -> anyhow::Result<()> {
    let workers = jobs::spawn_workers(&state, state.config.verify_workers, shutdown.clone());
    let listener_task = watermark::spawn_listener(&state, shutdown.clone());
    let app: Router = api::router(state);
    let addr = listener.local_addr()?;
    tracing::info!(%addr, "listening");
    let result = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown.clone().cancelled_owned())
    .await;
    // The HTTP side is down; stop the workers too (no-op if already cancelled).
    shutdown.cancel();
    for w in workers {
        let _ = w.await;
    }
    let _ = listener_task.await;
    tracing::info!("shut down cleanly");
    result.context("HTTP server")
}

/// Production entry point: config from env, real prober, Ctrl-C/SIGTERM.
pub async fn run(config: Config) -> anyhow::Result<()> {
    let db = connect_db(&config.database_url).await?;
    let listener = TcpListener::bind(config.bind)
        .await
        .with_context(|| format!("bind {}", config.bind))?;
    let state = AppState::new(config, db, Arc::new(verify::CoreProber));
    let shutdown = CancellationToken::new();
    tokio::spawn({
        let shutdown = shutdown.clone();
        async move {
            shutdown_signal().await;
            tracing::info!("shutdown signal received");
            shutdown.cancel();
        }
    });
    serve(state, listener, shutdown).await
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
