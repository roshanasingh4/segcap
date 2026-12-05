//! Hermetic test harness (feature `testing`).
//!
//! [`TestServer::start`] gives each test:
//! - a fresh Postgres database (created from `TEST_DATABASE_URL`, migrated,
//!   dropped again when the server is dropped);
//! - an in-process S3-compatible server (`s3s-fs` over a temp dir) with real
//!   SigV4 auth, so presigned URLs are exercised for real;
//! - the real segcap server on a random localhost port.
//!
//! Returns `None` (and prints why) when `TEST_DATABASE_URL` is unset, so
//! `cargo test` stays green on machines without Postgres. When the `CI`
//! environment variable is set, a missing `TEST_DATABASE_URL` panics
//! instead: CI must never skip the database tests silently.

use crate::config::{Config, Limits, S3Config};
use crate::verify::SegmentProber;
use crate::AppState;
use anyhow::Context;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{ConnectOptions, Executor};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub const ENROLL_KEY: &str = "test-enroll-key-0123456789";
pub const VIEWER_TOKEN: &str = "test-viewer-token-0123456789";
const S3_ACCESS_KEY: &str = "segcap-test-access";
const S3_SECRET_KEY: &str = "segcap-test-secret";
const BUCKET: &str = "segcap-test";

pub struct TestOptions {
    pub prober: Arc<dyn SegmentProber>,
    /// 0 disables background workers; drive jobs with [`crate::jobs::run_one`].
    pub verify_workers: usize,
    pub presign_ttl: Duration,
    pub limits: Limits,
    pub stale_after: Duration,
    pub metrics_token: Option<String>,
}

impl Default for TestOptions {
    fn default() -> Self {
        Self {
            prober: Arc::new(crate::verify::ScanProber),
            verify_workers: 1,
            presign_ttl: Duration::from_secs(900),
            limits: Limits::default(),
            stale_after: Duration::from_secs(600),
            metrics_token: None,
        }
    }
}

pub struct TestServer {
    pub base_url: String,
    pub state: AppState,
    shutdown: CancellationToken,
    server: Option<JoinHandle<anyhow::Result<()>>>,
    s3_task: JoinHandle<()>,
    _s3_dir: tempfile::TempDir,
    admin: PgConnectOptions,
    db_name: String,
}

/// Prints a skip notice and returns `None` when Postgres is not configured
/// (panics instead under `CI`).
pub fn database_url() -> Option<String> {
    match std::env::var("TEST_DATABASE_URL") {
        Ok(u) if !u.is_empty() => Some(u),
        _ if std::env::var_os("CI").is_some() => {
            panic!("CI is set but TEST_DATABASE_URL is not: database tests must run in CI")
        }
        _ => {
            eprintln!(
                "skipping: TEST_DATABASE_URL is not set \
                 (e.g. postgres://segcap:segcap@localhost/segcap)"
            );
            None
        }
    }
}

async fn start_s3(dir: &std::path::Path) -> anyhow::Result<(String, JoinHandle<()>)> {
    use hyper_util::rt::{TokioExecutor, TokioIo};
    let fs = s3s_fs::FileSystem::new(dir).map_err(|e| anyhow::anyhow!("s3s-fs: {e:?}"))?;
    let mut b = s3s::service::S3ServiceBuilder::new(fs);
    b.set_auth(s3s::auth::SimpleAuth::from_single(
        S3_ACCESS_KEY,
        S3_SECRET_KEY,
    ));
    let service = b.build();
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    let task = tokio::spawn(async move {
        loop {
            let Ok((sock, _)) = listener.accept().await else {
                continue;
            };
            let svc = service.clone();
            tokio::spawn(async move {
                let builder = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new());
                let _ = builder.serve_connection(TokioIo::new(sock), svc).await;
            });
        }
    });
    Ok((url, task))
}

impl TestServer {
    pub async fn start() -> Option<Self> {
        Self::start_with(TestOptions::default()).await
    }

    pub async fn start_with(opts: TestOptions) -> Option<Self> {
        let url = database_url()?;
        Some(
            Self::start_inner(&url, opts)
                .await
                .expect("start test server"),
        )
    }

    async fn start_inner(url: &str, opts: TestOptions) -> anyhow::Result<Self> {
        let admin = PgConnectOptions::from_str(url)?.disable_statement_logging();
        let db_name = format!("segcap_test_{}", Uuid::new_v4().simple());
        let mut conn = admin.connect().await.context("connect TEST_DATABASE_URL")?;
        conn.execute(format!("CREATE DATABASE {db_name}").as_str())
            .await?;
        drop(conn);
        let db = PgPoolOptions::new()
            .max_connections(8)
            .connect_with(admin.clone().database(&db_name))
            .await?;
        crate::MIGRATOR.run(&db).await?;

        let s3_dir = tempfile::tempdir()?;
        let (s3_url, s3_task) = start_s3(s3_dir.path()).await?;

        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let base_url = format!("http://{}", listener.local_addr()?);
        let config = Config {
            database_url: String::new(),
            s3: S3Config {
                endpoint: Some(s3_url),
                bucket: BUCKET.into(),
                access_key_id: S3_ACCESS_KEY.into(),
                secret_access_key: S3_SECRET_KEY.into(),
                region: "us-east-1".into(),
                force_path_style: true,
            },
            enroll_key: ENROLL_KEY.into(),
            viewer_token: VIEWER_TOKEN.into(),
            bind: listener.local_addr()?,
            public_url: Some(base_url.clone()),
            verify_workers: opts.verify_workers,
            presign_ttl: opts.presign_ttl,
            dashboard_dir: None,
            trusted_proxy: false,
            tmp_dir: None,
            stale_after: opts.stale_after,
            metrics_token: opts.metrics_token,
            limits: opts.limits,
        };
        let state = AppState::new(config, db, opts.prober);
        state
            .storage
            .client()
            .create_bucket()
            .bucket(BUCKET)
            .send()
            .await
            .context("create test bucket")?;

        let shutdown = CancellationToken::new();
        let server = tokio::spawn(crate::serve(state.clone(), listener, shutdown.clone()));
        Ok(Self {
            base_url,
            state,
            shutdown,
            server: Some(server),
            s3_task,
            _s3_dir: s3_dir,
            admin,
            db_name,
        })
    }

    /// Run one statement against the server's database, binding `id` as
    /// `$1`: for tests in other crates that need to rearrange server
    /// state (forget a session, change its owner) without depending on
    /// the database driver.
    pub async fn sql(&self, statement: &str, id: Uuid) -> u64 {
        sqlx::query(statement)
            .bind(id)
            .execute(&self.state.db)
            .await
            .expect("test statement")
            .rows_affected()
    }

    pub fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base_url)
    }

    /// Enroll a device; returns (device_id, token).
    pub async fn enroll(&self, name: &str) -> (Uuid, String) {
        #[derive(serde::Deserialize)]
        struct R {
            device_id: Uuid,
            token: String,
        }
        let resp = reqwest::Client::new()
            .post(self.url("/v1/devices"))
            .bearer_auth(ENROLL_KEY)
            .json(&serde_json::json!({"name": name, "os_version": "Windows 11 26100"}))
            .send()
            .await
            .expect("enroll request");
        assert_eq!(resp.status(), 201, "enroll failed");
        let r: R = resp.json().await.expect("enroll response");
        (r.device_id, r.token)
    }

    /// Graceful shutdown: waits for in-flight work.
    pub async fn stop(mut self) {
        self.shutdown.cancel();
        if let Some(h) = self.server.take() {
            let _ = h.await;
        }
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.shutdown.cancel();
        if let Some(h) = self.server.take() {
            h.abort();
        }
        self.s3_task.abort();
        let admin = self.admin.clone();
        let name = self.db_name.clone();
        // Drop the database from a separate thread: Drop cannot be async
        // and may run inside a runtime.
        let _ = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");
            rt.block_on(async move {
                if let Ok(mut c) = admin.connect().await {
                    let _ = c
                        .execute(format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)").as_str())
                        .await;
                }
            });
        })
        .join();
    }
}
