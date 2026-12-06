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

/// The race behind the rest, made to last: the job at the head of the
/// queue is held by another claim that has not committed yet, so every
/// round finds a candidate and takes nothing. Such a claim commits in
/// moments on any machine but a slow one may need many rounds for it; a
/// claim must wait it out and take a job, not report that there is none.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_claim_that_loses_to_a_claim_in_flight_waits_for_it_instead_of_giving_up() {
    let Some(srv) = no_workers().await else {
        return;
    };
    let db = &srv.state.db;
    for _ in 0..2 {
        sqlx::query("INSERT INTO jobs (kind, payload) VALUES ('test_noop', '{}')")
            .execute(db)
            .await
            .unwrap();
    }
    let mut in_flight = db.begin().await.unwrap();
    let head: i64 =
        sqlx::query_scalar("SELECT id FROM jobs ORDER BY run_at, id LIMIT 1 FOR UPDATE")
            .fetch_one(&mut *in_flight)
            .await
            .unwrap();
    let claimer = {
        let db = db.clone();
        tokio::spawn(async move { jobs::claim(&db).await.unwrap() })
    };
    // Far longer than any number of rounds without a pause would take.
    tokio::time::sleep(Duration::from_millis(500)).await;
    // The other claim commits: it took the head job.
    sqlx::query("UPDATE jobs SET locked_until = now() + interval '5 minutes' WHERE id = $1")
        .bind(head)
        .execute(&mut *in_flight)
        .await
        .unwrap();
    in_flight.commit().await.unwrap();
    let job = claimer
        .await
        .unwrap()
        .expect("a job was claimable all along");
    assert_ne!(job.id, head);
}

/// A claim that waits out a held row stops at once when the server shuts
/// down: it is no reason to keep a shutdown waiting.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_waiting_claim_stops_when_the_server_shuts_down() {
    let Some(srv) = no_workers().await else {
        return;
    };
    let db = &srv.state.db;
    sqlx::query("INSERT INTO jobs (kind, payload) VALUES ('test_noop', '{}')")
        .execute(db)
        .await
        .unwrap();
    let mut held = db.begin().await.unwrap();
    sqlx::query("SELECT id FROM jobs FOR UPDATE")
        .execute(&mut *held)
        .await
        .unwrap();
    let shutdown = tokio_util::sync::CancellationToken::new();
    let claimer = {
        let (db, shutdown) = (db.clone(), shutdown.clone());
        tokio::spawn(async move { jobs::claim_until(&db, &shutdown).await.unwrap() })
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!claimer.is_finished(), "the claim gave up on a held row");
    shutdown.cancel();
    // Well before the claim's patience would have run out.
    let got = tokio::time::timeout(jobs::CLAIM_PATIENCE / 4, claimer)
        .await
        .expect("the claim kept the shutdown waiting")
        .unwrap();
    assert!(got.is_none());
    held.rollback().await.unwrap();
}

/// Every live candidate held by a transaction that does not end: the
/// worker takes a backfill job after a short turn instead of waiting out
/// the whole patience on the live class.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_held_live_job_does_not_keep_a_claim_from_the_backfill() {
    let Some(srv) = no_workers().await else {
        return;
    };
    let db = &srv.state.db;
    let live: i64 = sqlx::query_scalar(
        "INSERT INTO jobs (kind, payload, priority) VALUES ('test_noop', '{}', $1) RETURNING id",
    )
    .bind(jobs::PRIORITY_LIVE)
    .fetch_one(db)
    .await
    .unwrap();
    let backfill: i64 = sqlx::query_scalar(
        "INSERT INTO jobs (kind, payload, priority) VALUES ('test_noop', '{}', $1) RETURNING id",
    )
    .bind(jobs::PRIORITY_BACKFILL)
    .fetch_one(db)
    .await
    .unwrap();
    let mut held = db.begin().await.unwrap();
    sqlx::query("SELECT id FROM jobs WHERE id = $1 FOR UPDATE")
        .bind(live)
        .execute(&mut *held)
        .await
        .unwrap();
    let job = tokio::time::timeout(jobs::CLAIM_PATIENCE / 4, jobs::claim(db))
        .await
        .expect("the claim waited out its patience on the held live job")
        .unwrap()
        .expect("the backfill job was claimable");
    assert_eq!(job.id, backfill);
    held.rollback().await.unwrap();
    // Once the row is free, the live job is next.
    assert_eq!(jobs::claim(db).await.unwrap().unwrap().id, live);
}

/// Many workers claiming at once, all from one group (jobs without a
/// device rank one candidate per round, so nearly every round is lost to
/// another claimer): every job is claimed exactly once, and a claimer
/// that gets `None` gets it only once no job is left to claim.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_claimers_take_every_job_once_and_none_means_none_is_left() {
    let Some(srv) = no_workers().await else {
        return;
    };
    let db = &srv.state.db;
    const JOBS: usize = 40;
    for _ in 0..JOBS {
        sqlx::query("INSERT INTO jobs (kind, payload) VALUES ('test_noop', '{}')")
            .execute(db)
            .await
            .unwrap();
    }
    let handles: Vec<_> = (0..24)
        .map(|_| {
            let db = db.clone();
            tokio::spawn(async move {
                let mut mine = Vec::new();
                while let Some(job) = jobs::claim(&db).await.unwrap() {
                    mine.push(job.id);
                }
                // `None`: nothing claimable was left at that moment.
                let left: i64 =
                    sqlx::query_scalar("SELECT count(*) FROM jobs WHERE locked_until IS NULL")
                        .fetch_one(&db)
                        .await
                        .unwrap();
                (mine, left)
            })
        })
        .collect();
    let mut ids = Vec::new();
    for h in handles {
        let (mine, left) = h.await.unwrap();
        assert_eq!(left, 0, "a claimer gave up with {left} jobs unclaimed");
        ids.extend(mine);
    }
    assert_eq!(ids.len(), JOBS);
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), JOBS, "a job was claimed twice");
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
        let plan: serde_json::Value = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "EXPLAIN (ANALYZE, FORMAT JSON) {}",
            jobs::CLAIM_SQL
        )))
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
