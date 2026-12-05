//! Job queue semantics: exclusive leases, transient failures that never
//! give up, and burial of jobs that keep crashing their worker.

mod common;

use common::*;
use segcap_core::model::SessionId;
use segcap_server::jobs;
use segcap_server::storage::Storage;
use segcap_server::testing::{TestOptions, TestServer};
use segcap_server::verify::{verify_segment, Verdict};
use segcap_server::AppState;
use std::time::Duration;

async fn no_workers() -> Option<TestServer> {
    TestServer::start_with(TestOptions {
        verify_workers: 0,
        ..Default::default()
    })
    .await
}

#[tokio::test]
async fn claims_are_exclusive_and_owned() {
    let Some(srv) = no_workers().await else {
        return;
    };
    let db = &srv.state.db;
    for _ in 0..5 {
        sqlx::query("INSERT INTO jobs (kind, payload) VALUES ('test_noop', '{}')")
            .execute(db)
            .await
            .unwrap();
    }
    // Ten concurrent claimers, five jobs: each job is claimed exactly once.
    let handles: Vec<_> = (0..10)
        .map(|_| {
            let db = db.clone();
            tokio::spawn(async move { jobs::claim(&db).await.unwrap() })
        })
        .collect();
    let mut claimed = Vec::new();
    for h in handles {
        claimed.extend(h.await.unwrap());
    }
    assert_eq!(claimed.len(), 5);
    let mut ids: Vec<i64> = claimed.iter().map(|j| j.id).collect();
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), 5);
    assert!(jobs::claim(db).await.unwrap().is_none(), "leases hold");

    // A worker that lost its lease cannot finish or reschedule the job.
    let mut stale = claimed.pop().unwrap();
    assert!(jobs::renew(db, &stale).await.unwrap());
    let real_token = stale.lock_token;
    stale.lock_token = uuid::Uuid::new_v4();
    assert!(!jobs::renew(db, &stale).await.unwrap());
    assert!(!jobs::finish(db, &stale).await.unwrap());
    assert!(!jobs::retry_later(db, &stale, "x").await.unwrap());
    stale.lock_token = real_token;
    assert!(jobs::finish(db, &stale).await.unwrap());
}

#[tokio::test]
async fn transient_failures_retry_forever_and_crashes_get_buried() {
    let Some(srv) = no_workers().await else {
        return;
    };
    let db = &srv.state.db;
    // An unknown kind fails like a transient error: retried with backoff,
    // and never buried however often it fails.
    sqlx::query("INSERT INTO jobs (kind, payload, max_attempts) VALUES ('test_noop', '{}', 2)")
        .execute(db)
        .await
        .unwrap();
    for round in 1..=4 {
        assert!(jobs::run_one(&srv.state).await.unwrap());
        let (attempts, retries, locked, future, dead): (i32, i32, bool, bool, bool) =
            sqlx::query_as(
                "SELECT attempts, retries, lock_token IS NOT NULL, run_at > now(),
                        dead_at IS NOT NULL FROM jobs",
            )
            .fetch_one(db)
            .await
            .unwrap();
        assert_eq!(
            (attempts, retries, locked, future, dead),
            (0, round, false, true, false)
        );
        assert!(
            !jobs::run_one(&srv.state).await.unwrap(),
            "not runnable yet"
        );
        sqlx::query("UPDATE jobs SET run_at = now()")
            .execute(db)
            .await
            .unwrap();
    }
    assert_eq!(jobs::bury_crashed(&srv.state).await.unwrap(), 0);

    // A verification job whose worker keeps dying: every claim counts, the
    // job stops being claimed at max_attempts, and burial fails the segment.
    let (_, token) = srv.enroll("A").await;
    let dev = Api::new(&srv, &token);
    let sid = SessionId::new();
    dev.register(sid).await;
    let (data, info) = segment(sid, 0, 1, 500);
    dev.upload(&data, &info, &events_jsonl()).await;
    sqlx::query("DELETE FROM jobs WHERE kind = 'test_noop'")
        .execute(db)
        .await
        .unwrap();
    for _ in 0..5 {
        // Claim and "crash": the lease simply runs out.
        let job = jobs::claim(db).await.unwrap().expect("claimable");
        sqlx::query("UPDATE jobs SET locked_until = now() - interval '1 second' WHERE id = $1")
            .bind(job.id)
            .execute(db)
            .await
            .unwrap();
    }
    assert!(
        jobs::claim(db).await.unwrap().is_none(),
        "max_attempts reached"
    );
    assert_eq!(jobs::bury_crashed(&srv.state).await.unwrap(), 1);
    let v = wait_state(&dev, sid, 0, "failed").await;
    assert_eq!(v["error_code"], "malformed", "{v}");
}

#[tokio::test]
async fn storage_outage_keeps_the_segment_uploaded() {
    let Some(srv) = no_workers().await else {
        return;
    };
    let (_, token) = srv.enroll("A").await;
    let dev = Api::new(&srv, &token);
    let sid = SessionId::new();
    dev.register(sid).await;
    let (data, info) = segment(sid, 0, 1, 500);
    dev.upload(&data, &info, &events_jsonl()).await;

    // Same server, but storage is unreachable.
    let mut s3 = srv.state.config.s3.clone();
    s3.endpoint = Some("http://127.0.0.1:9".into());
    let broken = AppState {
        storage: Storage::new(&s3, Duration::from_secs(60)),
        ..srv.state.clone()
    };
    assert!(verify_segment(&broken, sid.0, 0).await.is_err());
    assert!(jobs::run_one(&broken).await.unwrap());
    let (_, v) = dev.get(&format!("/v1/sessions/{sid}/segments/0")).await;
    assert_eq!(v["state"], "uploaded", "a transient error is not a verdict");
    let (retries, err): (i32, Option<String>) =
        sqlx::query_as("SELECT retries, last_error FROM jobs")
            .fetch_one(&srv.state.db)
            .await
            .unwrap();
    assert_eq!(retries, 1);
    assert!(err.is_some());

    // Storage is back: the retry verifies.
    sqlx::query("UPDATE jobs SET run_at = now()")
        .execute(&srv.state.db)
        .await
        .unwrap();
    assert!(jobs::run_one(&srv.state).await.unwrap());
    let (_, v) = dev.get(&format!("/v1/sessions/{sid}/segments/0")).await;
    assert_eq!(v["state"], "verified");
    assert_eq!(
        verify_segment(&srv.state, sid.0, 0).await.unwrap(),
        Verdict::Skipped
    );
}

/// Collect every plan node of an `EXPLAIN (FORMAT JSON)` tree.
fn plan_nodes<'a>(node: &'a serde_json::Value, out: &mut Vec<&'a serde_json::Value>) {
    out.push(node);
    for child in node["Plans"].as_array().into_iter().flatten() {
        plan_nodes(child, out);
    }
}

/// Claiming reads the queue through the `jobs_claim` index: with a long
/// queue it neither scans nor sorts the runnable jobs, and it still serves
/// the live class first and the device whose turn it is.
#[tokio::test]
async fn claiming_probes_an_index_whatever_the_queue_length() {
    let Some(srv) = no_workers().await else {
        return;
    };
    let db = &srv.state.db;
    let devices: Vec<uuid::Uuid> = (0..3).map(|_| uuid::Uuid::now_v7()).collect();
    for (i, id) in devices.iter().enumerate() {
        sqlx::query(
            "INSERT INTO devices (id, name, os_version, token_hash, verify_claimed_at)
             VALUES ($1, $2, 'test', $3, now() - make_interval(secs => $4))",
        )
        .bind(id)
        .bind(format!("D{i}"))
        .bind(id.as_bytes().as_slice())
        // D2 was served longest ago, D0 most recently.
        .bind(10.0 * (i as f64 + 1.0))
        .execute(db)
        .await
        .unwrap();
    }
    // 30000 backfill jobs over the three devices, 300 live ones for the
    // first two, some jobs in backoff, some leased, some without a device.
    sqlx::query(
        "INSERT INTO jobs (kind, payload, priority, device_id, run_at, locked_until, lock_token)
         SELECT 'test_noop', jsonb_build_object('n', g),
                CASE WHEN g % 100 = 0 AND g % 3 < 2 THEN 0 ELSE 1 END,
                CASE WHEN g % 1000 = 7 THEN NULL ELSE ($1::UUID[])[g % 3 + 1] END,
                now() - make_interval(secs => 30000 - g)
                      + CASE WHEN g % 50 = 1 THEN interval '1 day' ELSE interval '0' END,
                CASE WHEN g % 50 = 2 THEN now() + interval '5 minutes' END,
                CASE WHEN g % 50 = 2 THEN gen_random_uuid() END
           FROM generate_series(1, 30000) g",
    )
    .bind(&devices)
    .execute(db)
    .await
    .unwrap();
    sqlx::query("ANALYZE jobs").execute(db).await.unwrap();
    sqlx::query("ANALYZE devices").execute(db).await.unwrap();

    for priority in [jobs::PRIORITY_LIVE, jobs::PRIORITY_BACKFILL] {
        let plan: serde_json::Value = sqlx::query_scalar(&format!(
            "EXPLAIN (ANALYZE, FORMAT JSON) {}",
            jobs::CLAIM_SQL
        ))
        .bind(uuid::Uuid::new_v4())
        .bind(300.0f64)
        .bind(priority)
        .fetch_one(db)
        .await
        .unwrap();
        let mut nodes = Vec::new();
        plan_nodes(&plan[0]["Plan"], &mut nodes);
        let mut rows_read = 0.0;
        for n in &nodes {
            let kind = n["Node Type"].as_str().unwrap_or_default();
            let rows = n["Actual Rows"].as_f64().unwrap_or(0.0)
                * n["Actual Loops"].as_f64().unwrap_or(1.0);
            // (The update of the claimed row is a ModifyTable node.)
            if n["Relation Name"] == "jobs" && kind != "ModifyTable" {
                assert!(
                    kind.contains("Index"),
                    "jobs is read with a {kind}, not through an index:\n{plan:#}"
                );
                rows_read += rows
                    + n["Rows Removed by Filter"].as_f64().unwrap_or(0.0)
                        * n["Actual Loops"].as_f64().unwrap_or(1.0);
            }
            if kind == "Sort" {
                assert!(rows <= 8.0, "a sort over {rows} rows:\n{plan:#}");
            }
        }
        // A handful of probes per device with queued work, out of 30000 jobs.
        assert!(
            rows_read <= 100.0,
            "the claim read {rows_read} job rows:\n{plan:#}"
        );
    }
    // The two EXPLAIN ANALYZE runs claimed one job each. From here on:
    // the live class first, devices by whose turn it is.
    let device_of = |id: i64| {
        let db = db.clone();
        async move {
            sqlx::query_as::<_, (i16, Option<uuid::Uuid>)>(
                "SELECT priority, device_id FROM jobs WHERE id = $1",
            )
            .bind(id)
            .fetch_one(&db)
            .await
            .unwrap()
        }
    };
    let mut seen = Vec::new();
    for _ in 0..4 {
        let job = jobs::claim(db).await.unwrap().expect("a runnable job");
        seen.push(device_of(job.id).await);
    }
    assert!(
        seen.iter().all(|(p, _)| *p == jobs::PRIORITY_LIVE),
        "{seen:?}"
    );
    let turns: Vec<_> = seen.iter().map(|(_, d)| d.unwrap()).collect();
    assert_ne!(turns[0], turns[1], "devices take turns: {turns:?}");
    assert_eq!(turns[0], turns[2], "{turns:?}");
    assert_eq!(turns[1], turns[3], "{turns:?}");
    assert!(!turns.contains(&devices[2]), "D2 has no live jobs");
}
