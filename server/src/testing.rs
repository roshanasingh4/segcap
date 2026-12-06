//! Hermetic test harness (feature `testing`).
//!
//! [`TestServer::start`] gives each test:
//! - a fresh Postgres database (created from `TEST_DATABASE_URL`, migrated,
//!   dropped again when the server is dropped);
//! - an in-process S3-compatible server (`s3s-fs` over a temp dir) with real
//!   SigV4 auth, so presigned URLs are exercised for real. `s3s-fs` has no
//!   `ListMultipartUploads`; [`LocalStore`] adds it by reading the files
//!   `s3s-fs` keeps for an upload in progress;
//! - the real segcap server on a random localhost port.
//!
//! The server, its database pool, its workers and the S3 fake run on a
//! runtime of their own (two threads), not on the test's. Dropping a
//! [`TestServer`] can therefore shut the server down properly from a
//! plain `Drop`, also in a single-threaded test whose runtime stands
//! still while `Drop` runs: stop accepting, let requests finish, stop
//! the workers and the listener, close the pool, and only then drop the
//! database. Dropping the database under a server that is still running
//! is what must not happen: a connection the pool is just opening stays
//! in backend startup, and `DROP DATABASE` waits for it until Postgres
//! gives up on that backend (`authentication_timeout`, a minute).
//!
//! Returns `None` (and prints why) when `TEST_DATABASE_URL` is unset, so
//! `cargo test` stays green on machines without Postgres. When the `CI`
//! environment variable is set, a missing `TEST_DATABASE_URL` panics
//! instead: CI must never skip the database tests silently.

use crate::config::{Config, Limits, S3Config, StorageConfig, StorageJobMode};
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
pub const ADMIN_TOKEN: &str = "test-admin-token-0123456789";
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
    /// The storage job's settings. The default turns the periodic job
    /// off; tests run it themselves (see [`crate::lifecycle`]).
    pub storage: StorageConfig,
    /// The admin token; `None` runs the server without one.
    pub admin_token: Option<String>,
    /// Ledger settings. The default turns the worker off and assesses
    /// recording sessions without waiting; tests run
    /// [`crate::ledger::run_until_idle`] themselves.
    pub ledger: crate::ledger::LedgerConfig,
    /// How long a deletion worker's lease lasts between renewals.
    pub deletion_lease: Duration,
    /// The longest one step of a deletion may run.
    pub deletion_step_limit: Duration,
    /// How long one statement of a deletion step waits for a lock.
    pub deletion_lock_wait: Duration,
    /// How long one statement of a deletion step may run.
    pub deletion_statement_timeout: Duration,
    /// How often in a row a deletion's final assessment may give up.
    pub deletion_assessment_give_ups: u32,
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
            storage: StorageConfig {
                mode: StorageJobMode::Off,
                ..StorageConfig::default()
            },
            admin_token: Some(ADMIN_TOKEN.into()),
            ledger: crate::ledger::LedgerConfig {
                worker: false,
                assess_interval: Duration::ZERO,
                ..Default::default()
            },
            deletion_lease: crate::deletion::LEASE,
            deletion_step_limit: crate::deletion::STEP_LIMIT,
            deletion_lock_wait: crate::deletion::LOCK_WAIT,
            deletion_statement_timeout: crate::deletion::STATEMENT_TIMEOUT,
            deletion_assessment_give_ups: crate::deletion::ASSESSMENT_GIVE_UPS,
        }
    }
}

pub struct TestServer {
    pub base_url: String,
    pub state: AppState,
    shutdown: CancellationToken,
    server: Option<JoinHandle<anyhow::Result<()>>>,
    s3_task: JoinHandle<()>,
    s3_cut: CancellationToken,
    _s3_dir: tempfile::TempDir,
    admin: PgConnectOptions,
    db_name: String,
    /// Runs everything of the server. `None` once it has been shut down.
    runtime: Option<tokio::runtime::Runtime>,
}

/// How long a dropped server's in-flight work gets before it is cut off.
const DROP_DRAIN: Duration = Duration::from_secs(5);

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

/// `s3s-fs` plus `ListMultipartUploads`. Every other operation the server
/// uses is passed through unchanged. Public so that a helper outside this
/// crate (the end-to-end tool in `tools/segcap-e2e`) can serve the same
/// store from a process of its own.
pub struct LocalStore {
    fs: s3s_fs::FileSystem,
    root: std::path::PathBuf,
}

impl LocalStore {
    /// A store over `dir`: one sub-directory per bucket.
    pub fn new(dir: &std::path::Path) -> anyhow::Result<Self> {
        let fs = s3s_fs::FileSystem::new(dir).map_err(|e| anyhow::anyhow!("s3s-fs: {e:?}"))?;
        Ok(Self {
            fs,
            root: dir.to_owned(),
        })
    }
}

/// The multipart uploads in progress, read from the files `s3s-fs` keeps
/// in its root for each: `.upload-{id}.json` (written at creation, removed
/// when the upload is completed or aborted; its modification time is the
/// upload's start) and
/// `.bucket-{bucket}.object-{key}.upload-{id}.metadata.json` (bucket and
/// key, base64url). Returns (bucket, key, upload id, initiated).
fn uploads_in_progress(
    root: &std::path::Path,
) -> std::io::Result<Vec<(String, String, String, std::time::SystemTime)>> {
    use base64::Engine;
    let decode = |s: &str| {
        base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(s)
            .ok()
            .and_then(|b| String::from_utf8(b).ok())
    };
    let mut found = Vec::new();
    for entry in std::fs::read_dir(root)? {
        let name = entry?.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some(rest) = name
            .strip_prefix(".bucket-")
            .and_then(|r| r.strip_suffix(".metadata.json"))
        else {
            continue;
        };
        let Some((bucket, rest)) = rest.split_once(".object-") else {
            continue;
        };
        let Some((key, upload_id)) = rest.split_once(".upload-") else {
            continue;
        };
        let (Some(bucket), Some(key)) = (decode(bucket), decode(key)) else {
            continue;
        };
        // Gone once the upload is completed or aborted.
        let Ok(meta) = std::fs::metadata(root.join(format!(".upload-{upload_id}.json"))) else {
            continue;
        };
        found.push((bucket, key, upload_id.to_owned(), meta.modified()?));
    }
    found.sort();
    Ok(found)
}

fn list_uploads(
    root: &std::path::Path,
    input: s3s::dto::ListMultipartUploadsInput,
) -> s3s::S3Result<s3s::S3Response<s3s::dto::ListMultipartUploadsOutput>> {
    let prefix = input.prefix.clone().unwrap_or_default();
    let all = uploads_in_progress(root)
        .map_err(|e| s3s::s3_error!(InternalError, "list uploads: {e}"))?;
    let uploads = all
        .into_iter()
        .filter(|(bucket, key, _, _)| *bucket == input.bucket && key.starts_with(&prefix))
        .map(|(_, key, upload_id, initiated)| s3s::dto::MultipartUpload {
            key: Some(key),
            upload_id: Some(upload_id),
            initiated: Some(initiated.into()),
            ..Default::default()
        })
        .collect();
    Ok(s3s::S3Response::new(s3s::dto::ListMultipartUploadsOutput {
        bucket: Some(input.bucket),
        prefix: input.prefix,
        is_truncated: Some(false),
        uploads: Some(uploads),
        ..Default::default()
    }))
}

// The whole impl comes out of the macro, so that `async_trait` sees the
// methods it has to rewrite.
macro_rules! local_store {
    ($($op:ident($input:ident) -> $output:ident;)*) => {
        #[async_trait::async_trait]
        impl s3s::S3 for LocalStore {
            $(async fn $op(
                &self,
                req: s3s::S3Request<s3s::dto::$input>,
            ) -> s3s::S3Result<s3s::S3Response<s3s::dto::$output>> {
                s3s::S3::$op(&self.fs, req).await
            })*

            async fn list_multipart_uploads(
                &self,
                req: s3s::S3Request<s3s::dto::ListMultipartUploadsInput>,
            ) -> s3s::S3Result<s3s::S3Response<s3s::dto::ListMultipartUploadsOutput>> {
                list_uploads(&self.root, req.input)
            }
        }
    };
}

local_store! {
    create_bucket(CreateBucketInput) -> CreateBucketOutput;
    head_bucket(HeadBucketInput) -> HeadBucketOutput;
    put_object(PutObjectInput) -> PutObjectOutput;
    get_object(GetObjectInput) -> GetObjectOutput;
    head_object(HeadObjectInput) -> HeadObjectOutput;
    copy_object(CopyObjectInput) -> CopyObjectOutput;
    delete_object(DeleteObjectInput) -> DeleteObjectOutput;
    list_objects_v2(ListObjectsV2Input) -> ListObjectsV2Output;
    create_multipart_upload(CreateMultipartUploadInput) -> CreateMultipartUploadOutput;
    upload_part(UploadPartInput) -> UploadPartOutput;
    list_parts(ListPartsInput) -> ListPartsOutput;
    complete_multipart_upload(CompleteMultipartUploadInput) -> CompleteMultipartUploadOutput;
    abort_multipart_upload(AbortMultipartUploadInput) -> AbortMultipartUploadOutput;
}

/// Serves the bucket until `cut` is cancelled: then the listener closes
/// (new connections are refused) and open connections are dropped.
async fn start_s3(
    dir: &std::path::Path,
    cut: CancellationToken,
) -> anyhow::Result<(String, JoinHandle<()>)> {
    use hyper_util::rt::{TokioExecutor, TokioIo};
    let mut b = s3s::service::S3ServiceBuilder::new(LocalStore::new(dir)?);
    b.set_auth(s3s::auth::SimpleAuth::from_single(
        S3_ACCESS_KEY,
        S3_SECRET_KEY,
    ));
    let service = b.build();
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    let task = tokio::spawn(async move {
        loop {
            let accepted = tokio::select! {
                a = listener.accept() => a,
                () = cut.cancelled() => break,
            };
            let Ok((sock, _)) = accepted else {
                continue;
            };
            let svc = service.clone();
            let cut = cut.clone();
            tokio::spawn(async move {
                let builder = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new());
                tokio::select! {
                    _ = builder.serve_connection(TokioIo::new(sock), svc) => {}
                    () = cut.cancelled() => {}
                }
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
            Self::start_inner(&url, opts, None)
                .await
                .expect("start test server"),
        )
    }

    /// Like [`TestServer::start_with`], on a database that already exists
    /// (named `db_name`, reachable through `TEST_DATABASE_URL`) instead of
    /// a fresh one: migrations it does not have yet are applied, as a
    /// server does at startup. The database is dropped with the server.
    /// For tests that prepare a database in an older schema first.
    pub async fn start_on_database(db_name: &str, opts: TestOptions) -> Option<Self> {
        let url = database_url()?;
        Some(
            Self::start_inner(&url, opts, Some(db_name.to_owned()))
                .await
                .expect("start test server"),
        )
    }

    async fn start_inner(
        url: &str,
        opts: TestOptions,
        existing: Option<String>,
    ) -> anyhow::Result<Self> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("segcap-test-server")
            .enable_all()
            .build()
            .context("server runtime")?;
        // Everything is set up on the server's runtime, so that every
        // connection it opens is driven by that runtime's threads.
        let url = url.to_owned();
        match runtime
            .spawn(Self::start_on_runtime(url, opts, existing))
            .await
        {
            Ok(Ok(mut srv)) => {
                srv.runtime = Some(runtime);
                Ok(srv)
            }
            Ok(Err(e)) => {
                runtime.shutdown_background();
                Err(e)
            }
            Err(e) => {
                runtime.shutdown_background();
                Err(anyhow::anyhow!("server start task: {e}"))
            }
        }
    }

    async fn start_on_runtime(
        url: String,
        opts: TestOptions,
        existing: Option<String>,
    ) -> anyhow::Result<Self> {
        let admin = PgConnectOptions::from_str(&url)?.disable_statement_logging();
        let db_name = match existing {
            Some(name) => name,
            None => {
                let name = format!("segcap_test_{}", Uuid::new_v4().simple());
                let mut conn = admin.connect().await.context("connect TEST_DATABASE_URL")?;
                conn.execute(sql!("CREATE DATABASE {name}")).await?;
                name
            }
        };
        let db = PgPoolOptions::new()
            .max_connections(8)
            .connect_with(admin.clone().database(&db_name))
            .await?;
        crate::MIGRATOR.run(&db).await?;

        let s3_dir = tempfile::tempdir()?;
        let s3_cut = CancellationToken::new();
        let (s3_url, s3_task) = start_s3(s3_dir.path(), s3_cut.clone()).await?;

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
            admin_token: opts.admin_token,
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
            storage: opts.storage,
            ledger: opts.ledger,
            // Tests run [`crate::deletion::run_until_idle`] themselves.
            deletion_worker: false,
            deletion_lease: opts.deletion_lease,
            deletion_step_limit: opts.deletion_step_limit,
            deletion_lock_wait: opts.deletion_lock_wait,
            deletion_statement_timeout: opts.deletion_statement_timeout,
            deletion_assessment_give_ups: opts.deletion_assessment_give_ups,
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
            s3_cut,
            _s3_dir: s3_dir,
            admin,
            db_name,
            runtime: None,
        })
    }

    /// Run one statement against the server's database, binding `id` as
    /// `$1`: for tests in other crates that need to rearrange server
    /// state (forget a session, change its owner) without depending on
    /// the database driver.
    pub async fn sql(&self, statement: &'static str, id: Uuid) -> u64 {
        sqlx::query(statement)
            .bind(id)
            .execute(&self.state.db)
            .await
            .expect("test statement")
            .rows_affected()
    }

    /// Make the stored object `key` look as if it was last written `by`
    /// ago: the local store reports a file's modification time as the
    /// object's. For tests of the storage job's age thresholds.
    pub fn age_object(&self, key: &str, by: Duration) {
        let path = self._s3_dir.path().join(BUCKET).join(key);
        set_mtime(&path, by);
    }

    /// Make the multipart upload `upload_id` look as if it was started
    /// `by` ago.
    pub fn age_upload(&self, upload_id: &str, by: Duration) {
        let path = self
            ._s3_dir
            .path()
            .join(format!(".upload-{upload_id}.json"));
        set_mtime(&path, by);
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

    /// Take object storage away: from now on every connection to it is
    /// refused, as when the storage service is down or out of reach.
    pub fn cut_storage(&self) {
        self.s3_cut.cancel();
    }

    /// Graceful shutdown like [`TestServer::stop`], but the database and
    /// the bucket stay for a look at what the shutdown left behind.
    pub async fn shut_down(&mut self) {
        self.shutdown.cancel();
        if let Some(h) = self.server.take() {
            let _ = h.await;
        }
    }

    /// Graceful shutdown: waits for in-flight work.
    pub async fn stop(mut self) {
        self.shutdown.cancel();
        if let Some(h) = self.server.take() {
            let _ = h.await;
        }
    }
}

/// A database name as a quoted SQL identifier: the name of a database
/// handed to [`TestServer::start_on_database`] is the caller's.
fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn set_mtime(path: &std::path::Path, by: Duration) {
    let file = std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap_or_else(|e| panic!("open {}: {e}", path.display()));
    file.set_modified(std::time::SystemTime::now() - by)
        .unwrap_or_else(|e| panic!("set mtime of {}: {e}", path.display()));
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.shutdown.cancel();
        let Some(runtime) = self.runtime.take() else {
            return;
        };
        let server = self.server.take();
        let db = self.state.db.clone();
        let admin = self.admin.clone();
        let name = self.db_name.clone();
        let s3_task = self.s3_task.abort_handle();
        // From a thread of its own: `Drop` cannot be async and may run
        // inside the test's runtime, where blocking on another runtime
        // is not allowed.
        let _ = std::thread::spawn(move || {
            runtime.block_on(async move {
                // The server first: requests, workers, listener.
                if let Some(mut h) = server {
                    if tokio::time::timeout(DROP_DRAIN, &mut h).await.is_err() {
                        h.abort();
                        let _ = h.await;
                    }
                }
                // Then its connections. Anything a test still holds on
                // to is given a moment and then cut off below.
                let _ = tokio::time::timeout(Duration::from_secs(2), db.close()).await;
                s3_task.abort();
                if let Ok(mut c) = admin.connect().await {
                    // No new connection can get in between the two.
                    let _ = c
                        .execute(sql!(
                            "ALTER DATABASE {} WITH ALLOW_CONNECTIONS false",
                            quoted(&name)
                        ))
                        .await;
                    let _ = c
                        .execute(sql!(
                            "DROP DATABASE IF EXISTS {} WITH (FORCE)",
                            quoted(&name)
                        ))
                        .await;
                }
            });
            runtime.shutdown_timeout(Duration::from_secs(1));
        })
        .join();
    }
}
