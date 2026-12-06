//! Schema upgrades: a database in any earlier schema is brought to the
//! current one by the migrations a server runs at startup, and the data
//! a server of the first schema wrote is still served afterwards.
//!
//! The release check (`scripts/ci/check_migrations.py`) makes sure that
//! migrations are only ever appended, never edited or removed. Together
//! the two say that a database of the previous release (which holds a
//! prefix of today's migrations) upgrades cleanly.

mod common;

use common::*;
use segcap_core::model::SessionId;
use segcap_server::testing::{database_url, TestOptions, TestServer};
use segcap_server::{ledger, MIGRATOR};
use sha2::{Digest, Sha256};
use sqlx::migrate::Migrator;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{AssertSqlSafe, ConnectOptions, Connection, Executor};
use std::str::FromStr;
use uuid::Uuid;

/// A new, empty database, dropped again when the value goes away, also
/// when a test panics before it is done with it.
struct TempDatabase {
    admin: PgConnectOptions,
    name: String,
}

impl TempDatabase {
    async fn create(admin: &PgConnectOptions) -> Self {
        let name = format!("segcap_test_mig_{}", Uuid::new_v4().simple());
        let mut conn = admin.connect().await.expect("connect TEST_DATABASE_URL");
        conn.execute(AssertSqlSafe(format!("CREATE DATABASE {name}")))
            .await
            .expect("create database");
        conn.close().await.ok();
        Self {
            admin: admin.clone(),
            name,
        }
    }
}

impl Drop for TempDatabase {
    fn drop(&mut self) {
        let admin = self.admin.clone();
        let name = std::mem::take(&mut self.name);
        // From a thread with a runtime of its own: `Drop` cannot be async
        // and runs inside the test's runtime, where blocking is not
        // allowed.
        let _ = std::thread::spawn(move || {
            let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };
            runtime.block_on(async move {
                if let Ok(mut conn) = admin.connect().await {
                    let _ = conn
                        .execute(AssertSqlSafe(format!(
                            "DROP DATABASE IF EXISTS {name} WITH (FORCE)"
                        )))
                        .await;
                }
            });
        })
        .join();
    }
}

/// Apply the first `n` migrations, as a server of that schema would have:
/// from a directory holding only those files, so that sqlx records the
/// same versions and checksums a server built at that time recorded.
async fn migrate_first(admin: &PgConnectOptions, db: &str, n: usize) {
    let dir = tempfile::tempdir().unwrap();
    for m in &MIGRATOR.migrations[..n] {
        let file = format!("{:04}_{}.sql", m.version, m.description.replace(' ', "_"));
        std::fs::write(dir.path().join(file), m.sql.as_str().as_bytes()).unwrap();
    }
    let older = Migrator::new(dir.path()).await.expect("read migrations");
    assert_eq!(older.iter().count(), n);
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(admin.clone().database(db))
        .await
        .expect("connect");
    older.run(&pool).await.expect("apply the older migrations");
    pool.close().await;
}

fn admin() -> Option<PgConnectOptions> {
    let url = database_url()?;
    Some(
        PgConnectOptions::from_str(&url)
            .expect("TEST_DATABASE_URL")
            .disable_statement_logging(),
    )
}

#[test]
fn migrations_are_numbered_in_order() {
    let versions: Vec<i64> = MIGRATOR.migrations.iter().map(|m| m.version).collect();
    let expected: Vec<i64> = (1..=versions.len() as i64).collect();
    assert_eq!(
        versions, expected,
        "migrations must be numbered 1, 2, 3, ... with no gap"
    );
}

/// From every schema the project has had, including none at all, the
/// server starts, finishes the migrations and serves its API.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn upgrades_from_every_earlier_schema() {
    let Some(admin) = admin() else { return };
    for n in 0..=MIGRATOR.migrations.len() {
        let db = TempDatabase::create(&admin).await;
        migrate_first(&admin, &db.name, n).await;
        let srv = TestServer::start_on_database(&db.name, TestOptions::default())
            .await
            .unwrap();
        let viewer = Api::viewer(&srv);
        for path in [
            "/v1/sessions",
            "/v1/devices",
            "/v1/storage",
            "/v1/ledger/sessions",
        ] {
            let (st, v) = viewer.get(path).await;
            assert_eq!(st, 200, "after upgrading from schema {n}: {path}: {v}");
        }
        let (_, token) = srv.enroll("after-upgrade").await;
        let (st, v) = Api::new(&srv, &token).get("/v1/config").await;
        assert_eq!(st, 200, "after upgrading from schema {n}: {v}");
        // Every migration is recorded as applied, with the checksum of
        // the file this build carries.
        let applied: Vec<(i64, Vec<u8>)> = sqlx::query_as(
            "SELECT version, checksum FROM _sqlx_migrations WHERE success ORDER BY version",
        )
        .fetch_all(&srv.state.db)
        .await
        .unwrap();
        let expected: Vec<(i64, Vec<u8>)> = MIGRATOR
            .migrations
            .iter()
            .map(|m| (m.version, m.checksum.to_vec()))
            .collect();
        assert_eq!(applied, expected, "after upgrading from schema {n}");
        // Running them again changes nothing.
        MIGRATOR.run(&srv.state.db).await.expect("migrations again");
        srv.stop().await;
    }
}

/// Data a server of the first schema wrote, upgraded to the current
/// schema: the device's token still works, the watermark is computed
/// for the old session, and the session takes new segments and completes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn data_of_the_first_schema_survives_the_upgrade() {
    let Some(admin) = admin() else { return };
    let db = TempDatabase::create(&admin).await;
    migrate_first(&admin, &db.name, 1).await;

    let device = Uuid::new_v4();
    // The shape of a device token: "sct_" and 43 characters of base64url.
    let token = format!(
        "sct_{}",
        &Uuid::new_v4().simple().to_string().repeat(2)[..43]
    );
    let token_hash = Sha256::digest(token.as_bytes()).to_vec();
    let sid = SessionId::new();
    let started = chrono::Utc::now() - chrono::Duration::hours(1);
    let meta = meta_at(sid, started);
    {
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .connect_with(admin.clone().database(&db.name))
            .await
            .unwrap();
        // As the server of schema 1 wrote them: a device enrolled a month
        // ago, a session still recording, and two leading segments the
        // recorder gave up (tombstones with a fixed gap).
        sqlx::query(
            "INSERT INTO devices (id, name, os_version, token_hash, created_at)
             VALUES ($1, 'old-device', 'Windows 11 26100', $2, now() - interval '30 days')",
        )
        .bind(device)
        .bind(&token_hash)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO sessions (id, device_id, meta, started_at, width, height, fps,
                                   video_codec, encoder_name, hardware_encoder, segment_target_hns)
             VALUES ($1, $2, $3, $4, $5, $6, $7, 'h264', $8, $9, $10)",
        )
        .bind(sid.0)
        .bind(device)
        .bind(serde_json::to_value(&meta).unwrap())
        .bind(started)
        .bind(meta.width as i32)
        .bind(meta.height as i32)
        .bind(meta.fps as i32)
        .bind(&meta.encoder_name)
        .bind(meta.hardware_encoder)
        .bind(meta.segment_target_hns)
        .execute(&pool)
        .await
        .unwrap();
        for idx in 0..2 {
            sqlx::query(
                "INSERT INTO segments (session_id, idx, state, error, gap_hns)
                 VALUES ($1, $2, 'lost', 'recorder gave up', $3)",
            )
            .bind(sid.0)
            .bind(idx)
            .bind(2 * HNS)
            .execute(&pool)
            .await
            .unwrap();
        }
        pool.close().await;
    }

    let srv = TestServer::start_on_database(&db.name, TestOptions::default())
        .await
        .unwrap();
    let viewer = Api::viewer(&srv);
    let dev = Api::new(&srv, &token);

    let (st, v) = dev.get("/v1/config").await;
    assert_eq!(st, 200, "the old device token: {v}");
    let (st, w) = viewer.get(&format!("/v1/sessions/{sid}/watermark")).await;
    assert_eq!(st, 200, "{w}");
    assert_eq!(w["final_through"], 2, "{w}");
    assert_eq!(w["lost_in_prefix"], 2, "{w}");
    assert_eq!(w["state"], "recording", "{w}");

    // The session goes on after the upgrade: one more segment, then stop.
    let (data, info) = segment(sid, 2, 1, 300);
    dev.upload(&data, &info, &events_jsonl()).await;
    wait_state(&viewer, sid, 2, "verified").await;
    stop(&dev, sid, 3).await;
    let (st, w) = viewer.get(&format!("/v1/sessions/{sid}/watermark")).await;
    assert_eq!(st, 200, "{w}");
    assert_eq!(w["final_through"], 3, "{w}");
    assert_eq!(w["complete"], true, "{w}");
    let playlist = viewer.playlist(sid).await;
    assert_eq!(playlist.matches("#EXT-X-GAP").count(), 2, "{playlist}");
    assert!(playlist.ends_with("#EXT-X-ENDLIST\n"), "{playlist}");
    // The ledger, which came long after schema 1, assesses the old session.
    ledger::run_until_idle(&srv.state).await.unwrap();
    let (st, v) = viewer.get(&format!("/v1/ledger/sessions/{sid}")).await;
    assert_eq!(st, 200, "{v}");

    srv.stop().await;
}
