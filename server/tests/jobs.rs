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
