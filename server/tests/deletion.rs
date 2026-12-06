//! Deleting a session or a device's data, against Postgres and a local
//! object store: what goes, what stays (the ledger, the audit record,
//! the tombstone), and each thing that could go wrong in between
//! (uploads in flight, a late presigned PUT, a verifier's leftover
//! copy, the storage job, a worker that dies, two workers at once).

mod common;

use common::*;
use reqwest::Method;
use segcap_core::model::SessionId;
use segcap_server::deletion;
use segcap_server::ledger;
use segcap_server::lifecycle::{self, Mode, Policy, RunOutcome, MARKER_KEY};
use segcap_server::testing::{TestOptions, TestServer, ADMIN_TOKEN};
use serde_json::{json, Value};
use std::time::Duration;
use uuid::Uuid;

fn ago(hours: i64) -> chrono::DateTime<chrono::Utc> {
    chrono::Utc::now() - chrono::Duration::hours(hours)
}

/// Every key in the bucket except the deployment marker, sorted.
async fn bucket(srv: &TestServer) -> Vec<String> {
    let mut keys = Vec::new();
    let mut token = None;
    loop {
        let (page, next) = srv.state.storage.list_objects("", token).await.unwrap();
        keys.extend(page.into_iter().map(|o| o.key).filter(|k| k != MARKER_KEY));
        match next {
            Some(t) => token = Some(t),
            None => break,
        }
    }
    keys.sort();
    keys
}

async fn keys_of(srv: &TestServer, sid: SessionId) -> Vec<String> {
    let id = sid.to_string();
    bucket(srv)
        .await
        .into_iter()
        .filter(|k| k.contains(&id))
        .collect()
}

async fn multipart_uploads(srv: &TestServer) -> usize {
    srv.state
        .storage
        .list_multipart_uploads("", None)
        .await
        .unwrap()
        .0
        .len()
}

/// `sql` is a test's own text (some name a table of a fixed list).
async fn count(srv: &TestServer, sql: &str, id: Uuid) -> i64 {
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_one(&srv.state.db)
        .await
        .unwrap()
}

async fn ask(admin: &Api, body: Value) -> (reqwest::StatusCode, Value) {
    admin.post("/v1/admin/deletions", body).await
}

fn session_request(sid: SessionId, dry_run: bool) -> Value {
    json!({"scope": "session", "session_id": sid, "actor": "maria",
           "reason": "asked for by the person recorded", "dry_run": dry_run})
}

/// Make every deletion that waits for its last sweep due now.
async fn presigned_urls_have_expired(srv: &TestServer) {
    sqlx::query("UPDATE deletions SET not_before = now() WHERE state = 'sweeping'")
        .execute(&srv.state.db)
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dry_run_counts_records_the_request_and_removes_nothing() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let admin = Api::new(&srv, ADMIN_TOKEN);
    let viewer = Api::viewer(&srv);
    let (device_id, token) = enroll_earlier(&srv, "A").await;
    let dev = Api::new(&srv, &token);
    let sid = SessionId::new();
    record(&dev, sid, ago(3), 16, 0, &[Input::Human; 2]).await;
    ledger::run_until_idle(&srv.state).await.unwrap();
    let before = bucket(&srv).await;
    assert_eq!(before.len(), 4);

    // Only the admin token asks, and it has to say whether it means it.
    assert_eq!(ask(&viewer, session_request(sid, true)).await.0, 401);
    assert_eq!(ask(&dev, session_request(sid, true)).await.0, 401);
    let mut vague = session_request(sid, true);
    vague.as_object_mut().unwrap().remove("dry_run");
    let (st, _) = ask(&admin, vague).await;
    assert!(st == 400 || st == 422, "{st}");
    for bad in [
        json!({"scope": "session", "actor": "m", "reason": "r", "dry_run": true}),
        json!({"scope": "session", "session_id": sid, "device_id": device_id,
               "actor": "m", "reason": "r", "dry_run": true}),
        json!({"scope": "device", "session_id": sid, "actor": "m", "reason": "r", "dry_run": true}),
        json!({"scope": "session", "session_id": sid, "actor": "", "reason": "r", "dry_run": true}),
        json!({"scope": "session", "session_id": sid, "actor": "m", "reason": "", "dry_run": true}),
    ] {
        let (st, v) = ask(&admin, bad.clone()).await;
        assert!(st == 400 || st == 422, "{bad}: {st} {v}");
    }
    assert_eq!(
        ask(&admin, session_request(SessionId::new(), true)).await.0,
        404
    );

    let (st, v) = ask(&admin, session_request(sid, true)).await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(
        (v["state"].as_str(), v["dry_run"].as_bool()),
        (Some("preview"), Some(true))
    );
    assert_eq!(v["found"]["sessions"], 1);
    assert_eq!(v["found"]["segments"], 2);
    assert!(v["found"]["stored_bytes"].as_i64().unwrap() > 0);
    assert_eq!(v["found"]["ledger_payable_seconds"], 120.0);
    let (st, d) = ask(
        &admin,
        json!({"scope": "device", "device_id": device_id, "actor": "maria",
               "reason": "looking", "dry_run": true}),
    )
    .await;
    assert_eq!(st, 200, "{d}");
    assert_eq!(d["found"], v["found"]);

    // Nothing happened, however long a worker looks.
    assert_eq!(deletion::run_until_idle(&srv.state).await.unwrap(), 0);
    assert_eq!(bucket(&srv).await, before);
    assert_eq!(viewer.get(&format!("/v1/sessions/{sid}")).await.0, 200);
    assert_eq!(
        dev.get(&format!("/v1/sessions/{sid}/segments/0")).await.0,
        200
    );
    // Both requests are on record, for the viewer too.
    let (st, list) = viewer.get("/v1/deletions").await;
    assert_eq!(st, 200, "{list}");
    let list = list["deletions"].as_array().unwrap().clone();
    assert_eq!(list.len(), 2);
    assert_eq!(list[1]["actor"], "maria");
    assert_eq!(list[1]["reason"], "asked for by the person recorded");
    assert_eq!(
        viewer.get(&format!("/v1/deletions/{}", v["id"])).await.1["state"],
        "preview"
    );
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_deleted_session_loses_rows_and_objects_keeps_its_ledger_and_takes_nothing_more() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let admin = Api::new(&srv, ADMIN_TOKEN);
    let viewer = Api::viewer(&srv);
    let (device_id, token) = enroll_earlier(&srv, "A").await;
    let dev = Api::new(&srv, &token);
    let (sid, other) = (SessionId::new(), SessionId::new());
    record(&dev, sid, ago(5), 16, 0, &[Input::Human, Input::Injected]).await;
    record(&dev, other, ago(2), 17, 0, &[Input::Human]).await;
    ledger::run_until_idle(&srv.state).await.unwrap();

    // An upload of segment 2 is under way: a multipart upload is open,
    // its events file is in place, and the client holds presigned URLs.
    let (data, info) = segment(sid, 2, LEDGER_FRAGMENTS, 16);
    let events = events_jsonl();
    let base = format!("/v1/sessions/{sid}/segments/2");
    let (st, start) = dev
        .post(
            &format!("{base}/uploads"),
            start_body(&info, &events, 5 * MIB),
        )
        .await;
    assert_eq!(st, 200, "{start}");
    put_bytes(start["events_url"].as_str().unwrap(), events.clone()).await;
    assert_eq!(multipart_uploads(&srv).await, 1);
    // Verified copies of two segments, and the events file just put.
    assert_eq!(keys_of(&srv, sid).await.len(), 5);
    let others_keys = keys_of(&srv, other).await;

    let (st, d) = ask(&admin, session_request(sid, false)).await;
    assert_eq!(st, 202, "{d}");
    assert_eq!(d["state"], "pending");
    let id = d["id"].as_i64().unwrap();
    // Asking twice does not queue it twice.
    assert_eq!(ask(&admin, session_request(sid, false)).await.0, 409);

    assert_eq!(deletion::run_until_idle(&srv.state).await.unwrap(), 1);
    let (_, d) = viewer.get(&format!("/v1/deletions/{id}")).await;
    assert_eq!(d["state"], "sweeping");
    assert!(!d["last_sweep_due_at"].is_null());
    assert_eq!(d["removed"]["sessions"], 1);
    assert_eq!(d["removed"]["segments"], 3);
    assert_eq!(d["removed"]["objects"], 5);
    assert_eq!(d["removed"]["multipart_uploads"], 1);

    // Rows and objects are gone, in both key spaces; the other session
    // of the device is as it was.
    for table in [
        "sessions WHERE id",
        "segments WHERE session_id",
        "segment_facts WHERE session_id",
    ] {
        assert_eq!(
            count(&srv, &format!("SELECT count(*) FROM {table} = $1"), sid.0).await,
            0,
            "{table}"
        );
    }
    assert!(keys_of(&srv, sid).await.is_empty());
    assert_eq!(multipart_uploads(&srv).await, 0);
    assert_eq!(keys_of(&srv, other).await, others_keys);
    assert_eq!(viewer.get(&format!("/v1/sessions/{sid}")).await.0, 404);
    assert_eq!(viewer.get(&format!("/v1/sessions/{other}")).await.0, 200);

    // The recorder carries on: everything it tries is refused with the
    // code that tells it to stop for good.
    let refused = |r: (reqwest::StatusCode, Value)| {
        assert_eq!(r.0, 403, "{}", r.1);
        assert_eq!(r.1["error"], "session_deleted", "{}", r.1);
    };
    let parts = json!([{"part_number": 1, "etag": "\"x\""}]);
    refused(
        dev.post(
            &format!("{base}/complete"),
            json!({"upload_id": start["upload_id"], "parts": parts}),
        )
        .await,
    );
    refused(
        dev.post(
            &format!("{base}/uploads"),
            start_body(&info, &events, 5 * MIB),
        )
        .await,
    );
    refused(
        dev.put(&format!("/v1/sessions/{sid}"), json!(meta_at(sid, ago(5))))
            .await,
    );
    refused(
        dev.post(
            &format!("/v1/sessions/{sid}/state"),
            json!({"state": "stopped", "segment_count": 3}),
        )
        .await,
    );
    refused(dev.get(&format!("/v1/sessions/{sid}/segments/0")).await);
    // Another device cannot take the id over either, and learns nothing
    // from upload routes.
    let (_, token) = enroll_earlier(&srv, "B").await;
    let stranger = Api::new(&srv, &token);
    refused(
        stranger
            .put(&format!("/v1/sessions/{sid}"), json!(meta_at(sid, ago(5))))
            .await,
    );
    assert_eq!(
        stranger
            .post(
                &format!("{base}/uploads"),
                start_body(&info, &events, 5 * MIB)
            )
            .await
            .0,
        404
    );
    assert_eq!(
        count(&srv, "SELECT count(*) FROM sessions WHERE id = $1", sid.0).await,
        0
    );

    // A presigned URL issued before the deletion still works at the
    // store until it expires: the client's late PUT lands.
    put_bytes(start["events_url"].as_str().unwrap(), events.clone()).await;
    let _ = data;
    assert_eq!(keys_of(&srv, sid).await.len(), 1);
    // The last sweep waits for the URLs to expire.
    assert_eq!(deletion::run_until_idle(&srv.state).await.unwrap(), 0);
    presigned_urls_have_expired(&srv).await;
    assert_eq!(deletion::run_until_idle(&srv.state).await.unwrap(), 1);
    assert!(keys_of(&srv, sid).await.is_empty());
    let (_, d) = viewer.get(&format!("/v1/deletions/{id}")).await;
    assert_eq!(d["state"], "completed");
    assert_eq!(d["removed"]["objects"], 6);
    assert!(!d["completed_at"].is_null());
    assert_eq!(
        count(
            &srv,
            "SELECT count(*) FROM deleted_sessions WHERE session_id = $1 AND swept_at IS NOT NULL",
            sid.0
        )
        .await,
        1
    );
    // Still refused afterwards.
    refused(
        dev.put(&format!("/v1/sessions/{sid}"), json!(meta_at(sid, ago(5))))
            .await,
    );
    assert_eq!(ask(&admin, session_request(sid, false)).await.0, 409);

    // The ledger: numbers and entries stay, marked deleted; what it
    // showed of the recording is gone; it takes no more changes.
    let (st, l) = viewer.get(&format!("/v1/ledger/sessions/{sid}")).await;
    assert_eq!(st, 200, "{l}");
    assert!(!l["deleted_at"].is_null());
    assert_eq!(l["accepted_seconds"], 60.0);
    assert_eq!(l["rejected_by_reason"], json!({"injected": 60.0}));
    assert_eq!(l["signals"], json!([]));
    let entries = l["entry_list"].as_array().unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0]["kind"], "deletion");
    assert_eq!(entries[0]["actor"], "maria");
    assert_eq!(entries[0]["reason"], "asked for by the person recorded");
    assert_eq!(entries[0]["accepted_delta_seconds"], 0.0);
    assert_eq!(entries[1]["kind"], "assessment");
    let (st, _) = admin
        .post(
            &format!("/v1/admin/ledger/sessions/{sid}/adjustments"),
            json!({"delta_seconds": 5, "actor": "maria", "reason": "x", "idempotency_key": "k"}),
        )
        .await;
    assert_eq!(st, 409);
    ledger::mark_dirty(&srv.state.db, sid.0).await.unwrap();
    ledger::run_until_idle(&srv.state).await.unwrap();
    assert_eq!(
        count(
            &srv,
            "SELECT count(*) FROM ledger_entries WHERE session_id = $1",
            sid.0
        )
        .await,
        2
    );
    // The device's sums still hold the session's accepted time.
    let (_, dl) = viewer.get(&format!("/v1/ledger/devices/{device_id}")).await;
    assert_eq!(dl["accepted_seconds"], 120.0);
    srv.stop().await;
}

/// A session that was never assessed is assessed once more before its
/// rows go: the time it would have counted for is on the ledger, not
/// lost with the recording.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_never_assessed_is_assessed_before_it_is_deleted() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let admin = Api::new(&srv, ADMIN_TOKEN);
    let (_, token) = enroll_earlier(&srv, "A").await;
    let dev = Api::new(&srv, &token);
    let sid = SessionId::new();
    record(&dev, sid, ago(5), 16, 0, &[Input::Human, Input::Injected]).await;
    // Nothing has looked at it yet.
    assert_eq!(
        count(
            &srv,
            "SELECT count(*) FROM ledger_sessions WHERE session_id = $1",
            sid.0
        )
        .await,
        0
    );
    // The preview says what the final assessment cannot count.
    let (st, v) = ask(&admin, session_request(sid, true)).await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["found"]["not_final_seconds"], 0.0);
    assert_eq!(ask(&admin, session_request(sid, false)).await.0, 202);
    deletion::run_until_idle(&srv.state).await.unwrap();
    // The ledger worker comes by afterwards and finds nothing to do.
    ledger::run_until_idle(&srv.state).await.unwrap();
    let (_, l) = Api::viewer(&srv)
        .get(&format!("/v1/ledger/sessions/{sid}"))
        .await;
    assert!(!l["deleted_at"].is_null(), "{l}");
    assert_eq!(l["accepted_seconds"], 60.0);
    assert_eq!(l["rejected_by_reason"], json!({"injected": 60.0}));
    let entries = l["entry_list"].as_array().unwrap();
    assert_eq!(entries.len(), 2, "{l}");
    assert_eq!(entries[0]["kind"], "deletion");
    assert_eq!(entries[0]["accepted_delta_seconds"], 0.0);
    assert_eq!(entries[0]["detail"]["final_assessment"], "done");
    assert_eq!(entries[0]["detail"]["final_segments_not_assessed"], 0);
    assert_eq!(entries[1]["kind"], "assessment");
    assert_eq!(entries[1]["accepted_delta_seconds"], 60.0);
    srv.stop().await;
}

/// When the final assessment fails, the deletion goes ahead and the
/// ledger misses the session's final time. Its ledger is closed to the
/// rules, but an administrator can still put the missed time right by
/// hand: the adjustment is taken, and it says that it came after the
/// deletion and why that was allowed.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_whose_final_assessment_failed_can_still_be_adjusted() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let admin = Api::new(&srv, ADMIN_TOKEN);
    let (device_id, token) = enroll_earlier(&srv, "A").await;
    let dev = Api::new(&srv, &token);
    let sid = SessionId::new();
    record(&dev, sid, ago(5), 16, 0, &[Input::Human]).await;
    // A configuration document the assessment cannot read: it refuses
    // to assess rather than guess the policy.
    let (st, v) = admin
        .put(
            &format!("/v1/admin/config/devices/{device_id}"),
            json!({"config": {}, "actor": "maria", "reason": "setup"}),
        )
        .await;
    assert_eq!(st, 200, "{v}");
    sqlx::query("UPDATE remote_config SET config = '{\"apps\": 7}'::jsonb WHERE device_id = $1")
        .bind(device_id)
        .execute(&srv.state.db)
        .await
        .unwrap();
    assert_eq!(ask(&admin, session_request(sid, false)).await.0, 202);
    deletion::run_until_idle(&srv.state).await.unwrap();
    let viewer = Api::viewer(&srv);
    let (_, l) = viewer.get(&format!("/v1/ledger/sessions/{sid}")).await;
    assert!(!l["deleted_at"].is_null(), "{l}");
    assert_eq!(l["accepted_seconds"], 0.0, "{l}");
    assert_eq!(l["entry_list"][0]["detail"]["final_assessment"], "failed");

    let adjust = |key: &'static str, reason: &'static str| {
        let admin = Api::new(&srv, ADMIN_TOKEN);
        async move {
            admin
                .post(
                    &format!("/v1/admin/ledger/sessions/{sid}/adjustments"),
                    json!({"delta_seconds": 60, "actor": "maria", "reason": reason,
                           "idempotency_key": key}),
                )
                .await
        }
    };
    let (st, a) = adjust(
        "missed",
        "final assessment failed; 60 s from the device log",
    )
    .await;
    assert_eq!(st, 200, "{a}");
    assert_eq!(a["replayed"], false);
    assert_eq!(a["ledger"]["payable_seconds"], 60.0);
    let (_, l) = viewer.get(&format!("/v1/ledger/sessions/{sid}")).await;
    let e = &l["entry_list"][0];
    assert_eq!(e["kind"], "adjustment");
    assert_eq!(e["detail"]["after_deletion"], true);
    assert_eq!(e["detail"]["final_assessment"], "failed");
    // Sent again, it is the same adjustment.
    let (st, again) = adjust(
        "missed",
        "final assessment failed; 60 s from the device log",
    )
    .await;
    assert_eq!(st, 200, "{again}");
    assert_eq!(again["replayed"], true);
    assert_eq!(again["entry_id"], a["entry_id"]);
    // The rules still do not reopen it.
    ledger::mark_dirty(&srv.state.db, sid.0).await.unwrap();
    ledger::run_until_idle(&srv.state).await.unwrap();
    let (_, l) = viewer.get(&format!("/v1/ledger/sessions/{sid}")).await;
    assert_eq!(l["entry_list"].as_array().unwrap().len(), 2, "{l}");
    srv.stop().await;
}

/// The ledger rows of a session that the assessment never reached (the
/// low-level row deletion, as used when the final assessment cannot
/// run) still get the deletion entry.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_whose_final_assessment_did_not_run_still_gets_its_deletion_entry() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let (_, token) = enroll_earlier(&srv, "A").await;
    let dev = Api::new(&srv, &token);
    let sid = SessionId::new();
    record(&dev, sid, ago(5), 16, 0, &[Input::Human]).await;
    let admin = Api::new(&srv, ADMIN_TOKEN);
    let (st, d) = ask(&admin, session_request(sid, false)).await;
    assert_eq!(st, 202, "{d}");
    let id = d["id"].as_i64().unwrap();
    assert!(
        deletion::delete_session_rows(&srv.state.db, id, sid.0, "maria", "asked")
            .await
            .unwrap()
    );
    deletion::run_until_idle(&srv.state).await.unwrap();
    ledger::run_until_idle(&srv.state).await.unwrap();
    let (_, l) = Api::viewer(&srv)
        .get(&format!("/v1/ledger/sessions/{sid}"))
        .await;
    assert!(!l["deleted_at"].is_null(), "{l}");
    assert_eq!(l["accepted_seconds"], 0.0);
    assert_eq!(l["entry_list"].as_array().unwrap().len(), 1);
    assert_eq!(l["entry_list"][0]["kind"], "deletion");
    assert_eq!(l["entry_list"][0]["detail"]["final_assessment"], "not_run");
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_verifier_in_flight_and_its_leftover_copy_do_not_survive() {
    // No background verification: the queued job is run by hand.
    let Some(srv) = TestServer::start_with(TestOptions {
        verify_workers: 0,
        ..Default::default()
    })
    .await
    else {
        return;
    };
    let admin = Api::new(&srv, ADMIN_TOKEN);
    let (_, token) = enroll_earlier(&srv, "A").await;
    let dev = Api::new(&srv, &token);
    let sid = SessionId::new();
    dev.register(sid).await;
    let (data, info) = segment(sid, 0, 2, 16);
    dev.upload(&data, &info, &events_jsonl()).await;
    assert_eq!(
        keys_of(&srv, sid).await.len(),
        2,
        "uploaded, not verified yet"
    );
    let jobs = |srv: &TestServer| {
        let db = srv.state.db.clone();
        async move {
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM jobs")
                .fetch_one(&db)
                .await
                .unwrap()
        }
    };
    assert_eq!(jobs(&srv).await, 1);

    assert_eq!(ask(&admin, session_request(sid, false)).await.0, 202);
    // Two workers at once.
    let (a, b) = tokio::join!(
        deletion::run_until_idle(&srv.state),
        deletion::run_until_idle(&srv.state)
    );
    assert_eq!(a.unwrap() + b.unwrap(), 1, "one of them did the step, once");
    assert_eq!(
        jobs(&srv).await,
        0,
        "the queued verification went with the session"
    );
    assert!(!segcap_server::jobs::run_one(&srv.state).await.unwrap());
    assert!(keys_of(&srv, sid).await.is_empty());

    // A verifier that had already read the row would notice the session
    // is gone and drop its verdict; a copy it made a moment earlier can
    // remain. The last sweep takes it.
    let leftover = format!("verified/{sid}/0123456789abcdef/seg_000000.mp4");
    srv.state
        .storage
        .put_bytes(&leftover, "video/mp4", data.clone())
        .await
        .unwrap();
    assert_eq!(
        segcap_server::verify::verify_segment(&srv.state, sid.0, 0)
            .await
            .unwrap(),
        segcap_server::verify::Verdict::Skipped
    );
    presigned_urls_have_expired(&srv).await;
    let (a, b) = tokio::join!(
        deletion::run_until_idle(&srv.state),
        deletion::run_until_idle(&srv.state)
    );
    assert_eq!(a.unwrap() + b.unwrap(), 1);
    assert!(bucket(&srv).await.is_empty());
    let (_, d) = Api::viewer(&srv).get("/v1/deletions").await;
    assert_eq!(d["deletions"][0]["state"], "completed");
    assert_eq!(d["deletions"][0]["removed"]["objects"], 3);
    srv.stop().await;
}

fn guarded_policy() -> Policy {
    let d = segcap_server::config::StorageConfig::default();
    let day = Duration::from_secs(86_400);
    Policy {
        orphan_copy_min_age: d.orphan_copy_min_age,
        // One unexplained copy would stop an enforcing run.
        max_orphan_copies: 0,
        max_orphan_copy_percent: 0,
        orphan_min_age: day,
        multipart_max_age: 7 * day,
        failed_grace: 3 * day,
        retention_video: None,
        retention_events: None,
        max_deletes: 1000,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_storage_job_leaves_a_session_that_is_being_deleted_to_the_deletion() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let id = lifecycle::deployment(&srv.state.db).await.unwrap().id;
    lifecycle::adopt_bucket(&srv.state, id).await.unwrap();
    let admin = Api::new(&srv, ADMIN_TOKEN);
    let (_, token) = enroll_earlier(&srv, "A").await;
    let dev = Api::new(&srv, &token);
    let (sid, kept) = (SessionId::new(), SessionId::new());
    record(&dev, sid, ago(5), 16, 0, &[Input::Human; 2]).await;
    record(&dev, kept, ago(2), 17, 0, &[Input::Human]).await;
    assert_eq!(ask(&admin, session_request(sid, false)).await.0, 202);
    // The worker dies right after the rows are gone: four verified
    // copies sit in the bucket without a row.
    let deletion_id: i64 = sqlx::query_scalar("SELECT id FROM deletions")
        .fetch_one(&srv.state.db)
        .await
        .unwrap();
    deletion::rows_step(&srv.state, deletion_id).await.unwrap();
    assert_eq!(keys_of(&srv, sid).await.len(), 4);
    for key in bucket(&srv).await {
        srv.age_object(&key, Duration::from_secs(400 * 86_400));
    }

    // An enforcing run with the breaker at its tightest: the copies are
    // not unexplained, nothing trips, nothing of either session goes.
    let before = bucket(&srv).await;
    let stats = match lifecycle::run_now(&srv.state, Mode::Enforce, &guarded_policy())
        .await
        .unwrap()
    {
        RunOutcome::Ran(report) => report.stats,
        other => panic!("the job did not run: {other:?}"),
    };
    assert_eq!(stats.being_deleted, 4);
    assert_eq!(stats.unexplained_copies.objects, 0);
    assert!(stats.removed.is_empty(), "{:?}", stats.removed);
    assert_eq!(bucket(&srv).await, before);

    // The next worker finishes the deletion.
    presigned_urls_have_expired(&srv).await;
    assert_eq!(deletion::run_until_idle(&srv.state).await.unwrap(), 1);
    assert!(keys_of(&srv, sid).await.is_empty());
    assert_eq!(keys_of(&srv, kept).await.len(), 2);
    let stats = match lifecycle::run_now(&srv.state, Mode::Enforce, &guarded_policy())
        .await
        .unwrap()
    {
        RunOutcome::Ran(report) => report.stats,
        other => panic!("the job did not run: {other:?}"),
    };
    assert_eq!(stats.being_deleted, 0);
    assert_eq!(keys_of(&srv, kept).await.len(), 2);
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_deletion_cut_short_at_any_step_is_finished_by_the_next_worker() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let db = &srv.state.db;
    let admin = Api::new(&srv, ADMIN_TOKEN);
    let (device_id, token) = enroll_earlier(&srv, "A").await;
    let dev = Api::new(&srv, &token);
    let sessions = [SessionId::new(), SessionId::new(), SessionId::new()];
    for (i, sid) in sessions.iter().enumerate() {
        record(
            &dev,
            *sid,
            ago(9 - 2 * i as i64),
            16 + i as u32,
            0,
            &[Input::Human],
        )
        .await;
    }
    let (st, d) = ask(
        &admin,
        json!({"scope": "device", "device_id": device_id, "actor": "maria",
               "reason": "left the project", "dry_run": false}),
    )
    .await;
    assert_eq!(st, 202, "{d}");
    let id = d["id"].as_i64().unwrap();
    assert_eq!(d["found"]["sessions"], 3);

    // A worker holds it: nobody else starts.
    sqlx::query("UPDATE deletions SET lease_until = now() + interval '5 minutes', lease_token = gen_random_uuid()")
        .execute(db)
        .await
        .unwrap();
    assert_eq!(deletion::run_until_idle(&srv.state).await.unwrap(), 0);
    // It removed one session's rows and died. Its lease runs out.
    assert!(
        deletion::delete_session_rows(db, id, sessions[1].0, "maria", "left the project")
            .await
            .unwrap()
    );
    assert_eq!(bucket(&srv).await.len(), 6);
    sqlx::query("UPDATE deletions SET lease_until = now() - interval '1 second'")
        .execute(db)
        .await
        .unwrap();
    assert_eq!(deletion::run_until_idle(&srv.state).await.unwrap(), 1);
    assert_eq!(
        count(
            &srv,
            "SELECT count(*) FROM sessions WHERE device_id = $1",
            device_id
        )
        .await,
        0
    );
    assert_eq!(
        count(
            &srv,
            "SELECT count(*) FROM devices WHERE id = $1",
            device_id
        )
        .await,
        0
    );
    assert_eq!(
        count(
            &srv,
            "SELECT count(*) FROM deleted_sessions WHERE device_id = $1",
            device_id
        )
        .await,
        3
    );
    assert!(
        bucket(&srv).await.is_empty(),
        "the first sweep covers every session"
    );

    // The next worker dies in the middle of the last sweep: one
    // tombstone swept, the deletion not completed. Running the step
    // again finishes it and counts nothing twice.
    srv.state
        .storage
        .put_bytes(
            &format!("uploads/{}/seg_000009.mp4", sessions[2]),
            "video/mp4",
            vec![1, 2, 3],
        )
        .await
        .unwrap();
    sqlx::query("UPDATE deleted_sessions SET swept_at = now() WHERE session_id = $1")
        .bind(sessions[0].0)
        .execute(db)
        .await
        .unwrap();
    presigned_urls_have_expired(&srv).await;
    assert_eq!(deletion::run_until_idle(&srv.state).await.unwrap(), 1);
    assert!(bucket(&srv).await.is_empty());
    let (_, d) = Api::viewer(&srv).get(&format!("/v1/deletions/{id}")).await;
    assert_eq!(d["state"], "completed");
    assert_eq!(
        d["removed"],
        json!({"sessions": 3, "segments": 3, "objects": 7, "bytes": d["removed"]["bytes"],
                                   "multipart_uploads": 0, "device": true})
    );
    assert_eq!(
        count(
            &srv,
            "SELECT count(*) FROM deleted_sessions WHERE device_id = $1 AND swept_at IS NULL",
            device_id
        )
        .await,
        0
    );
    // A completed deletion is never taken up again.
    assert_eq!(deletion::run_until_idle(&srv.state).await.unwrap(), 0);
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn deleting_a_device_locks_it_out_and_touches_nothing_of_another() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let admin = Api::new(&srv, ADMIN_TOKEN);
    let viewer = Api::viewer(&srv);
    let (dev_a, token) = enroll_earlier(&srv, "A").await;
    let a = Api::new(&srv, &token);
    let (dev_b, token) = enroll_earlier(&srv, "B").await;
    let b = Api::new(&srv, &token);
    let (a1, a2, b1) = (SessionId::new(), SessionId::new(), SessionId::new());
    record(&a, a1, ago(9), 16, 0, &[Input::Human]).await;
    record(&a, a2, ago(7), 17, 0, &[Input::Human]).await;
    record(&b, b1, ago(5), 18, 0, &[Input::Human]).await;
    ledger::run_until_idle(&srv.state).await.unwrap();
    let (st, _) = admin
        .call(
            Method::PUT,
            &format!("/v1/admin/config/devices/{dev_a}"),
            Some(json!({"config": {"killed": true}, "actor": "maria", "reason": "leaving"})),
        )
        .await;
    assert_eq!(st, 200);
    let b_keys = keys_of(&srv, b1).await;

    assert_eq!(ask(&admin, json!({"scope": "device", "device_id": Uuid::new_v4(), "actor": "m", "reason": "r", "dry_run": false})).await.0, 404);
    let body = json!({"scope": "device", "device_id": dev_a, "actor": "maria",
                      "reason": "left the project", "dry_run": false});
    let (st, d) = ask(&admin, body.clone()).await;
    assert_eq!(st, 202, "{d}");
    deletion::run_until_idle(&srv.state).await.unwrap();

    // The device's token is dead; the other device works as before.
    assert_eq!(a.get(&format!("/v1/sessions/{a1}/segments/0")).await.0, 401);
    assert_eq!(
        a.put(
            &format!("/v1/sessions/{}", SessionId::new()),
            json!(meta(SessionId::new()))
        )
        .await
        .0,
        401
    );
    assert_eq!(b.get(&format!("/v1/sessions/{b1}/segments/0")).await.0, 200);
    assert_eq!(keys_of(&srv, b1).await, b_keys);
    assert_eq!(bucket(&srv).await, b_keys);
    assert_eq!(
        count(&srv, "SELECT count(*) FROM devices WHERE id = $1", dev_a).await,
        0
    );
    assert_eq!(
        count(&srv, "SELECT count(*) FROM devices WHERE id = $1", dev_b).await,
        1
    );
    // Its configuration is cleared as a change like any other: the row
    // stays, empty, and the trail says who cleared it and why.
    assert_eq!(
        count(
            &srv,
            "SELECT count(*) FROM remote_config WHERE device_id = $1 AND config = '{}'::jsonb",
            dev_a
        )
        .await,
        1
    );
    assert_eq!(
        count(
            &srv,
            "SELECT count(*) FROM remote_config_audit WHERE device_id = $1",
            dev_a
        )
        .await,
        2
    );
    assert_eq!(
        count(
            &srv,
            "SELECT count(*) FROM remote_config_audit
              WHERE device_id = $1 AND actor = 'maria' AND reason LIKE '%deleted%'",
            dev_a
        )
        .await,
        1
    );
    // Both ledgers are closed, with their numbers.
    for sid in [a1, a2] {
        let (_, l) = viewer.get(&format!("/v1/ledger/sessions/{sid}")).await;
        assert!(!l["deleted_at"].is_null());
        assert_eq!(l["accepted_seconds"], 60.0);
    }
    let (_, l) = viewer.get(&format!("/v1/ledger/sessions/{b1}")).await;
    assert!(l["deleted_at"].is_null());
    let (_, dl) = viewer.get(&format!("/v1/ledger/devices/{dev_a}")).await;
    assert_eq!(
        (dl["accepted_seconds"].as_f64(), dl["name"].is_null()),
        (Some(120.0), true)
    );

    // Asked again, during or after: refused, with the deletion's number.
    let (st, v) = ask(&admin, body).await;
    assert_eq!(st, 409, "{v}");
    presigned_urls_have_expired(&srv).await;
    deletion::run_until_idle(&srv.state).await.unwrap();
    let (_, list) = viewer
        .get(&format!("/v1/deletions?device_id={dev_a}"))
        .await;
    let done = &list["deletions"][0];
    assert_eq!(
        (done["state"].as_str(), done["scope"].as_str()),
        (Some("completed"), Some("device"))
    );
    assert_eq!(done["removed"]["sessions"], 2);
    assert_eq!(done["removed"]["device"], true);
    assert_eq!(done["removed"]["objects"], 4);
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_record_of_a_deletion_and_its_tombstones_cannot_be_removed() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let db = &srv.state.db;
    let admin = Api::new(&srv, ADMIN_TOKEN);
    let (device_id, token) = enroll_earlier(&srv, "A").await;
    let dev = Api::new(&srv, &token);
    let sid = SessionId::new();
    record(&dev, sid, ago(5), 16, 0, &[Input::Human]).await;
    let (st, _) = ask(
        &admin,
        json!({"scope": "device", "device_id": device_id, "actor": "maria",
               "reason": "left the project", "dry_run": false}),
    )
    .await;
    assert_eq!(st, 202);
    deletion::run_until_idle(&srv.state).await.unwrap();
    for statement in [
        "DELETE FROM deletions",
        "TRUNCATE deletions CASCADE",
        "DELETE FROM deleted_sessions",
        "TRUNCATE deleted_sessions",
        "DELETE FROM deleted_devices",
        "TRUNCATE deleted_devices",
    ] {
        let err = sqlx::query(statement).execute(db).await.unwrap_err();
        assert!(
            err.to_string().contains("never removed"),
            "{statement}: {err}"
        );
    }
    // A row for the deleted id cannot be put back, whatever inserts it.
    let (other, _) = enroll_earlier(&srv, "B").await;
    let err = sqlx::query(
        "INSERT INTO sessions (id, device_id, meta, started_at, width, height, fps,
                               video_codec, encoder_name, hardware_encoder, segment_target_hns)
         VALUES ($1, $2, '{}'::jsonb, now(), 1, 1, 1, 'h264', 'x', false, 1)",
    )
    .bind(sid.0)
    .bind(other)
    .execute(db)
    .await
    .unwrap_err();
    assert!(err.to_string().contains("was deleted"), "{err}");
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_registration_racing_the_deletion_never_brings_the_session_back() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let admin = Api::new(&srv, ADMIN_TOKEN);
    let (_, token) = enroll_earlier(&srv, "A").await;
    let dev = std::sync::Arc::new(Api::new(&srv, &token));
    for round in 0..12 {
        let sid = SessionId::new();
        dev.register(sid).await;
        let (st, d) = ask(&admin, session_request(sid, false)).await;
        assert_eq!(st, 202, "{d}");
        // The recorder registers the id again and again (as it does
        // when it believes the server lost the session) while the
        // worker removes it.
        let again = {
            let dev = dev.clone();
            tokio::spawn(async move {
                let mut answers = Vec::new();
                for _ in 0..6 {
                    answers.push(
                        dev.put(&format!("/v1/sessions/{sid}"), json!(meta(sid)))
                            .await,
                    );
                }
                answers
            })
        };
        if round % 2 == 0 {
            tokio::task::yield_now().await;
        }
        deletion::run_until_idle(&srv.state).await.unwrap();
        let answers = again.await.unwrap();
        // Each answer is "there it is" (before) or "deleted" (after),
        // and once it was "deleted" it stays that.
        let mut deleted = false;
        for (st, v) in &answers {
            if deleted || *st != 200 {
                assert_eq!(
                    (st.as_u16(), v["error"].as_str()),
                    (403, Some("session_deleted")),
                    "{v}"
                );
                deleted = true;
            }
        }
        assert_eq!(
            count(
                &srv,
                "SELECT count(*) FROM deleted_sessions WHERE session_id = $1",
                sid.0
            )
            .await,
            1
        );
        assert_eq!(
            count(&srv, "SELECT count(*) FROM sessions WHERE id = $1", sid.0).await,
            0,
            "round {round}"
        );
        let (st, v) = dev
            .put(&format!("/v1/sessions/{sid}"), json!(meta(sid)))
            .await;
        assert_eq!(
            (st.as_u16(), v["error"].as_str()),
            (403, Some("session_deleted"))
        );
    }
    srv.stop().await;
}

/// The record can be advanced by the job and by nothing else: a request
/// is not rewritten, a finished deletion or a dry run is not changed, a
/// state does not go backwards, a tombstone is swept once.
#[tokio::test(flavor = "multi_thread")]
async fn the_record_of_a_deletion_and_its_tombstones_cannot_be_rewritten() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let db = &srv.state.db;
    let admin = Api::new(&srv, ADMIN_TOKEN);
    let (device_id, token) = enroll_earlier(&srv, "A").await;
    let dev = Api::new(&srv, &token);
    let (sid, other) = (SessionId::new(), SessionId::new());
    record(&dev, sid, ago(5), 16, 0, &[Input::Human]).await;
    record(&dev, other, ago(3), 17, 0, &[Input::Human]).await;
    let refused = |sql: &'static str, want: &'static str| async move {
        let err = sqlx::query(sql).execute(db).await.unwrap_err();
        assert!(err.to_string().contains(want), "{sql}: {err}");
    };

    // A dry run is a record of what was asked and found, nothing more.
    let (st, _) = ask(&admin, session_request(sid, true)).await;
    assert_eq!(st, 200);
    refused(
        "UPDATE deletions SET state = 'pending'",
        "cannot be changed",
    )
    .await;
    refused("UPDATE deletions SET actor = 'nobody'", "cannot be changed").await;
    refused(
        "UPDATE deletions SET removed = '{}'::jsonb",
        "cannot be changed",
    )
    .await;

    // A deletion at work: its request is fixed, its state only moves on.
    let (st, d) = ask(&admin, session_request(sid, false)).await;
    assert_eq!(st, 202, "{d}");
    for sql in [
        "UPDATE deletions SET actor = 'nobody' WHERE state = 'pending'",
        "UPDATE deletions SET reason = 'another' WHERE state = 'pending'",
        "UPDATE deletions SET session_id = gen_random_uuid() WHERE state = 'pending'",
        "UPDATE deletions SET found = '{}'::jsonb WHERE state = 'pending'",
        "UPDATE deletions SET dry_run = true WHERE state = 'pending'",
        "UPDATE deletions SET created_at = now() - interval '1 year' WHERE state = 'pending'",
    ] {
        refused(sql, "request cannot be changed").await;
    }
    refused(
        "UPDATE deletions SET state = 'completed' WHERE state = 'pending'",
        "cannot go from pending to completed",
    )
    .await;
    refused(
        "UPDATE deletions SET state = 'preview' WHERE state = 'pending'",
        "cannot go from pending to preview",
    )
    .await;
    deletion::run_until_idle(&srv.state).await.unwrap();
    refused(
        "UPDATE deletions SET state = 'pending' WHERE state = 'sweeping'",
        "cannot go from sweeping to pending",
    )
    .await;
    // The tombstone: nothing but the one mark that it was swept.
    refused(
        "UPDATE deleted_sessions SET deleted_at = now() - interval '1 year'",
        "tombstone cannot be changed",
    )
    .await;
    refused(
        "UPDATE deleted_sessions SET session_id = gen_random_uuid()",
        "tombstone cannot be changed",
    )
    .await;
    presigned_urls_have_expired(&srv).await;
    deletion::run_until_idle(&srv.state).await.unwrap();
    refused(
        "UPDATE deleted_sessions SET swept_at = NULL",
        "tombstone cannot be changed",
    )
    .await;
    refused(
        "UPDATE deleted_sessions SET swept_at = now()",
        "tombstone cannot be changed",
    )
    .await;
    // Completed: what it removed and when stay as they are.
    for sql in [
        "UPDATE deletions SET removed = '{}'::jsonb WHERE state = 'completed'",
        "UPDATE deletions SET state = 'sweeping' WHERE state = 'completed'",
        "UPDATE deletions SET completed_at = now() WHERE state = 'completed'",
        "UPDATE deletions SET rows_deleted_at = NULL WHERE state = 'completed'",
        "UPDATE deletions SET attempts = 0 WHERE state = 'completed'",
        "UPDATE deletions SET assessment_give_ups = 1 WHERE state = 'completed'",
    ] {
        refused(sql, "completed deletion cannot be changed").await;
    }

    // A device's tombstone takes no change at all.
    let (st, _) = ask(
        &admin,
        json!({"scope": "device", "device_id": device_id, "actor": "maria",
               "reason": "left the project", "dry_run": false}),
    )
    .await;
    assert_eq!(st, 202);
    deletion::run_until_idle(&srv.state).await.unwrap();
    refused(
        "UPDATE deleted_devices SET deleted_at = now()",
        "never changed",
    )
    .await;
    refused(
        "UPDATE deleted_devices SET device_id = gen_random_uuid()",
        "never changed",
    )
    .await;
    // And the job still finishes its own work under these rules.
    presigned_urls_have_expired(&srv).await;
    deletion::run_until_idle(&srv.state).await.unwrap();
    let open: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM deletions WHERE state NOT IN ('preview', 'completed')",
    )
    .fetch_one(db)
    .await
    .unwrap();
    assert_eq!(open, 0);
    assert!(bucket(&srv).await.is_empty());
    srv.stop().await;
}

/// Many requests for the same thing at the same moment: one deletion,
/// the others are told which.
#[tokio::test(flavor = "multi_thread")]
async fn concurrent_requests_for_the_same_deletion_make_one() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let (device_id, token) = enroll_earlier(&srv, "A").await;
    let dev = Api::new(&srv, &token);
    let sid = SessionId::new();
    record(&dev, sid, ago(5), 16, 0, &[Input::Human]).await;

    for body in [
        session_request(sid, false),
        json!({"scope": "device", "device_id": device_id, "actor": "maria",
               "reason": "left the project", "dry_run": false}),
    ] {
        let tasks: Vec<_> = (0..12)
            .map(|_| {
                let admin = Api::new(&srv, ADMIN_TOKEN);
                let body = body.clone();
                tokio::spawn(async move { ask(&admin, body).await })
            })
            .collect();
        let mut accepted = Vec::new();
        let mut conflicts = 0;
        for t in tasks {
            let (st, v) = t.await.unwrap();
            match st.as_u16() {
                202 => accepted.push(v["id"].as_i64().unwrap()),
                409 => conflicts += 1,
                other => panic!("{other}: {v}"),
            }
        }
        assert_eq!((accepted.len(), conflicts), (1, 11), "{body}");
        let scope = body["scope"].as_str().unwrap();
        let rows: i64 =
            sqlx::query_scalar("SELECT count(*) FROM deletions WHERE scope = $1 AND NOT dry_run")
                .bind(scope)
                .fetch_one(&srv.state.db)
                .await
                .unwrap();
        assert_eq!(rows, 1, "{scope}");
    }
    // The table itself refuses a second open deletion of the same
    // thing, whoever inserts it.
    let err = sqlx::query(
        "INSERT INTO deletions (scope, session_id, device_id, actor, reason, dry_run, state, found)
         SELECT scope, session_id, device_id, actor, reason, dry_run, state, found
           FROM deletions WHERE scope = 'session' AND NOT dry_run",
    )
    .execute(&srv.state.db)
    .await
    .unwrap_err();
    assert!(
        err.to_string().contains("deletions_one_open_per_session"),
        "{err}"
    );
    // Dry runs are not held to one.
    let admin = Api::new(&srv, ADMIN_TOKEN);
    let other = SessionId::new();
    record(&dev, other, ago(3), 17, 0, &[Input::Human]).await;
    for _ in 0..2 {
        assert_eq!(ask(&admin, session_request(other, true)).await.0, 200);
    }
    srv.stop().await;
}

/// A step can take longer than the lease (a long final assessment, a
/// slow listing): the worker renews on a timer while it works, so no
/// other worker takes the deletion from under it, and the step
/// completes.
#[tokio::test(flavor = "multi_thread")]
async fn a_step_that_takes_longer_than_the_lease_keeps_its_deletion() {
    let lease = Duration::from_millis(1500);
    let Some(srv) = TestServer::start_with(TestOptions {
        deletion_lease: lease,
        ..Default::default()
    })
    .await
    else {
        return;
    };
    let admin = Api::new(&srv, ADMIN_TOKEN);
    let (_, token) = enroll_earlier(&srv, "A").await;
    let dev = Api::new(&srv, &token);
    let sid = SessionId::new();
    record(&dev, sid, ago(5), 16, 0, &[Input::Human]).await;
    let (st, d) = ask(&admin, session_request(sid, false)).await;
    assert_eq!(st, 202, "{d}");
    let id = d["id"].as_i64().unwrap();

    // The session's row is held elsewhere: the final assessment waits
    // for it, for three times the lease.
    let mut holder = srv.state.db.begin().await.unwrap();
    sqlx::query("SELECT id FROM sessions WHERE id = $1 FOR UPDATE")
        .bind(sid.0)
        .execute(&mut *holder)
        .await
        .unwrap();
    let worker = {
        let state = srv.state.clone();
        tokio::spawn(async move { deletion::run_one(&state).await.unwrap() })
    };
    for _ in 0..9 {
        tokio::time::sleep(lease / 3).await;
        assert!(
            deletion::claim(&srv.state).await.unwrap().is_none(),
            "another worker took the deletion while the first was still at it"
        );
    }
    holder.commit().await.unwrap();
    assert!(worker.await.unwrap());
    let (_, d) = Api::viewer(&srv).get(&format!("/v1/deletions/{id}")).await;
    assert_eq!(d["state"], "sweeping", "{d}");
    assert!(d["last_error"].is_null(), "{d}");
    assert_eq!(d["removed"]["sessions"], 1, "{d}");
    srv.stop().await;
}

/// A step that hangs (here: the session's row is never let go) does not
/// keep its deletion for ever by renewing its lease: past the step limit
/// it is stopped, the deletion is let go with the reason, and a later
/// step finishes the work once the row is free.
#[tokio::test(flavor = "multi_thread")]
async fn a_step_that_hangs_is_stopped_at_the_step_limit_and_tried_again() {
    let lease = Duration::from_millis(600);
    let limit = Duration::from_secs(2);
    let Some(srv) = TestServer::start_with(TestOptions {
        deletion_lease: lease,
        deletion_step_limit: limit,
        // A lock wait past the limit pins the order: the limit stops the
        // step, never the lock wait (which has its own test below).
        deletion_lock_wait: Duration::from_secs(30),
        ..Default::default()
    })
    .await
    else {
        return;
    };
    let admin = Api::new(&srv, ADMIN_TOKEN);
    let (_, token) = enroll_earlier(&srv, "A").await;
    let dev = Api::new(&srv, &token);
    let sid = SessionId::new();
    record(&dev, sid, ago(5), 16, 0, &[Input::Human]).await;
    let (st, d) = ask(&admin, session_request(sid, false)).await;
    assert_eq!(st, 202, "{d}");
    let id = d["id"].as_i64().unwrap();

    let mut holder = srv.state.db.begin().await.unwrap();
    sqlx::query("SELECT id FROM sessions WHERE id = $1 FOR UPDATE")
        .bind(sid.0)
        .execute(&mut *holder)
        .await
        .unwrap();
    let started = std::time::Instant::now();
    assert!(deletion::run_one(&srv.state).await.unwrap());
    assert!(started.elapsed() >= limit);
    // It was stopped in the final assessment: that counts as a give-up.
    assert_eq!(give_ups(&srv, id).await, 1);
    let (_, d) = Api::viewer(&srv).get(&format!("/v1/deletions/{id}")).await;
    assert_eq!(d["state"], "pending", "{d}");
    assert!(
        d["last_error"]
            .as_str()
            .unwrap_or("")
            .contains("longer than"),
        "{d}"
    );
    // Let go: no lease stands in the way of the next worker.
    let (lease_left,): (Option<uuid::Uuid>,) =
        sqlx::query_as("SELECT lease_token FROM deletions WHERE id = $1")
            .bind(id)
            .fetch_one(&srv.state.db)
            .await
            .unwrap();
    assert!(lease_left.is_none());

    holder.commit().await.unwrap();
    sqlx::query("UPDATE deletions SET not_before = now() WHERE id = $1")
        .bind(id)
        .execute(&srv.state.db)
        .await
        .unwrap();
    assert!(deletion::run_one(&srv.state).await.unwrap());
    let (_, d) = Api::viewer(&srv).get(&format!("/v1/deletions/{id}")).await;
    assert_eq!(d["state"], "sweeping", "{d}");
    assert_eq!(d["removed"]["sessions"], 1, "{d}");
    srv.stop().await;
}

/// Backends of this test's database that wait for a lock.
async fn waiting_for_a_lock(srv: &TestServer) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM pg_stat_activity
          WHERE datname = current_database() AND wait_event_type = 'Lock'",
    )
    .fetch_one(&srv.state.db)
    .await
    .unwrap()
}

/// Request a session's deletion and hold its row, as a forgotten session
/// idle in a transaction would. Returns the deletion's id and the holder.
async fn deletion_held_up(srv: &TestServer) -> (i64, sqlx::Transaction<'static, sqlx::Postgres>) {
    let admin = Api::new(srv, ADMIN_TOKEN);
    let (_, token) = enroll_earlier(srv, "A").await;
    let dev = Api::new(srv, &token);
    let sid = SessionId::new();
    record(&dev, sid, ago(5), 16, 0, &[Input::Human]).await;
    let (st, d) = ask(&admin, session_request(sid, false)).await;
    assert_eq!(st, 202, "{d}");
    let id = d["id"].as_i64().unwrap();
    let mut holder = srv.state.db.begin().await.unwrap();
    sqlx::query("SELECT id FROM sessions WHERE id = $1 FOR UPDATE")
        .bind(sid.0)
        .execute(&mut *holder)
        .await
        .unwrap();
    (id, holder)
}

async fn due_now(srv: &TestServer, id: i64) {
    sqlx::query("UPDATE deletions SET not_before = now() WHERE id = $1")
        .bind(id)
        .execute(&srv.state.db)
        .await
        .unwrap();
}

/// A lock that is never let go fails the step after the lock wait, with
/// the reason, and the step's connection is free again: attempt after
/// attempt, nothing is left waiting.
#[tokio::test(flavor = "multi_thread")]
async fn a_step_held_up_by_a_lock_gives_up_and_leaves_nothing_waiting() {
    let Some(srv) = TestServer::start_with(TestOptions {
        deletion_lock_wait: Duration::from_millis(300),
        ..Default::default()
    })
    .await
    else {
        return;
    };
    let (id, holder) = deletion_held_up(&srv).await;
    for _ in 0..4 {
        let started = std::time::Instant::now();
        assert!(deletion::run_one(&srv.state).await.unwrap());
        assert!(started.elapsed() < Duration::from_secs(10));
        let (_, d) = Api::viewer(&srv).get(&format!("/v1/deletions/{id}")).await;
        assert_eq!(d["state"], "pending", "{d}");
        assert!(
            d["last_error"]
                .as_str()
                .unwrap_or("")
                .contains("lock timeout"),
            "{d}"
        );
        assert_eq!(waiting_for_a_lock(&srv).await, 0);
        due_now(&srv, id).await;
    }
    holder.commit().await.unwrap();
    assert!(deletion::run_one(&srv.state).await.unwrap());
    let (_, d) = Api::viewer(&srv).get(&format!("/v1/deletions/{id}")).await;
    assert_eq!(d["state"], "sweeping", "{d}");
    srv.stop().await;
}

/// A step stopped at its limit while a statement waits for a lock does
/// not leave that statement waiting: repeated attempts do not pile up
/// connections that wait for the same lock. The stopped step's
/// connections are ended; the statement timeout set here is the bound
/// should that fail.
#[tokio::test(flavor = "multi_thread")]
async fn steps_stopped_at_their_limit_do_not_pile_up_connections() {
    let limit = Duration::from_secs(1);
    let statement_timeout = Duration::from_secs(2);
    let Some(srv) = TestServer::start_with(TestOptions {
        deletion_step_limit: limit,
        // Past the limit, so that the limit stops each step.
        deletion_lock_wait: Duration::from_millis(1500),
        // The bound on a lingering statement. The lock wait is not: it
        // applies to each lock a statement waits for, and a statement
        // can wait for the previous attempt's transaction first and then
        // for the held row.
        deletion_statement_timeout: statement_timeout,
        ..Default::default()
    })
    .await
    else {
        return;
    };
    let (id, holder) = deletion_held_up(&srv).await;
    let mut most = 0;
    for _ in 0..4 {
        assert!(deletion::run_one(&srv.state).await.unwrap());
        let (_, d) = Api::viewer(&srv).get(&format!("/v1/deletions/{id}")).await;
        assert!(
            d["last_error"]
                .as_str()
                .unwrap_or("")
                .contains("longer than"),
            "{d}"
        );
        most = most.max(waiting_for_a_lock(&srv).await);
        due_now(&srv, id).await;
    }
    // The stopped steps' backends are ended, but the end of a backend
    // is not instant. Even should they outlive it, a waiting statement
    // is at most 2 s old and attempts start at least the 1 s limit
    // apart: statements of at most three attempts can be waiting at
    // once, however many attempts there are.
    assert!(most <= 3, "{most} connections waited for the lock at once");
    // And once the last one's statement timeout is over, none.
    let deadline = std::time::Instant::now() + statement_timeout + Duration::from_secs(3);
    loop {
        let waiting = waiting_for_a_lock(&srv).await;
        if waiting == 0 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "{waiting} still waiting"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    holder.commit().await.unwrap();
    srv.stop().await;
}

/// Let go of `holder` once the final assessment, waiting for the row it
/// holds, has given up on it: before the row deletion that follows waits
/// as long. `false` when the assessment was never seen waiting.
fn release_once_the_assessment_gives_up(
    srv: &TestServer,
    holder: sqlx::Transaction<'static, sqlx::Postgres>,
) -> tokio::task::JoinHandle<bool> {
    let db = srv.state.db.clone();
    tokio::spawn(async move {
        let mut holder = holder;
        let held_by: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *holder)
            .await
            .unwrap();
        // The step's assessment waiting for the holder, not anything
        // else that writes facts (a verifier) or waits for the holder.
        let assessing = "SELECT count(*) FROM pg_stat_activity
                          WHERE datname = current_database() AND wait_event_type = 'Lock'
                            AND starts_with(application_name, $2 || ' ')
                            AND query ILIKE '%segment_facts%'
                            AND $1 = ANY (pg_blocking_pids(pid))";
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let mut seen = false;
        while std::time::Instant::now() < deadline {
            let n: i64 = sqlx::query_scalar(assessing)
                .bind(held_by)
                .bind(deletion::STEP_APPLICATION_NAME)
                .fetch_one(&db)
                .await
                .unwrap();
            if n > 0 {
                seen = true;
            } else if seen {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        holder.commit().await.unwrap();
        seen
    })
}

async fn give_ups(srv: &TestServer, id: i64) -> i32 {
    sqlx::query_scalar("SELECT assessment_give_ups FROM deletions WHERE id = $1")
        .bind(id)
        .fetch_one(&srv.state.db)
        .await
        .unwrap()
}

async fn final_assessment(srv: &TestServer) -> String {
    sqlx::query_scalar(
        "SELECT detail->>'final_assessment' FROM ledger_entries WHERE kind = 'deletion'",
    )
    .fetch_one(&srv.state.db)
    .await
    .unwrap()
}

/// A final assessment that gives up waiting for a lock has not failed:
/// the step fails and is tried again, and the deletion entry does not
/// record a failed assessment.
#[tokio::test(flavor = "multi_thread")]
async fn a_final_assessment_that_gives_up_waiting_is_tried_again_not_recorded_as_failed() {
    let Some(srv) = TestServer::start_with(TestOptions {
        deletion_lock_wait: Duration::from_millis(500),
        ..Default::default()
    })
    .await
    else {
        return;
    };
    let (id, holder) = deletion_held_up(&srv).await;
    // On the old code the row deletion got the row once it was let go
    // and recorded a failed assessment.
    let release = release_once_the_assessment_gives_up(&srv, holder);
    assert!(deletion::run_one(&srv.state).await.unwrap());
    assert!(release.await.unwrap(), "the assessment never waited");
    let (_, d) = Api::viewer(&srv).get(&format!("/v1/deletions/{id}")).await;
    assert_eq!(d["state"], "pending", "{d}");
    assert!(
        d["last_error"]
            .as_str()
            .unwrap_or("")
            .contains("cancelled, gave up waiting or ran out of time"),
        "{d}"
    );
    assert_eq!(give_ups(&srv, id).await, 1);
    due_now(&srv, id).await;
    assert!(deletion::run_one(&srv.state).await.unwrap());
    let (_, d) = Api::viewer(&srv).get(&format!("/v1/deletions/{id}")).await;
    assert_eq!(d["state"], "sweeping", "{d}");
    assert_eq!(final_assessment(&srv).await, "done");
    assert_eq!(give_ups(&srv, id).await, 0);
    srv.stop().await;
}

/// The give-ups count in a row: an assessment that finishes starts the
/// count again, even when the step then fails for another reason.
#[tokio::test(flavor = "multi_thread")]
async fn an_assessment_that_finishes_starts_the_give_ups_again() {
    let Some(srv) = TestServer::start_with(TestOptions {
        deletion_lock_wait: Duration::from_millis(500),
        ..Default::default()
    })
    .await
    else {
        return;
    };
    let (id, holder) = deletion_held_up(&srv).await;
    assert!(deletion::run_one(&srv.state).await.unwrap());
    assert_eq!(give_ups(&srv, id).await, 1);
    holder.rollback().await.unwrap();
    // Now hold what only the row deletion takes: the session's deletion
    // lock (migration 0010).
    let sid: Uuid = sqlx::query_scalar("SELECT session_id FROM deletions WHERE id = $1")
        .bind(id)
        .fetch_one(&srv.state.db)
        .await
        .unwrap();
    let mut holder = srv.state.db.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(session_deletion_key($1))")
        .bind(sid)
        .execute(&mut *holder)
        .await
        .unwrap();
    due_now(&srv, id).await;
    assert!(deletion::run_one(&srv.state).await.unwrap());
    let (_, d) = Api::viewer(&srv).get(&format!("/v1/deletions/{id}")).await;
    assert_eq!(d["state"], "pending", "{d}");
    assert!(
        d["last_error"]
            .as_str()
            .unwrap_or("")
            .contains("lock timeout"),
        "{d}"
    );
    assert_eq!(give_ups(&srv, id).await, 0);
    holder.rollback().await.unwrap();
    srv.stop().await;
}

/// An assessment that always outlasts the step limit does not hold the
/// deletion up for ever either: once steps have been stopped in it as
/// often as allowed, the next step does not start it again and deletes
/// the session as after a failed assessment.
#[tokio::test(flavor = "multi_thread")]
async fn assessments_stopped_at_the_step_limit_as_often_as_allowed_let_the_deletion_go_ahead() {
    let limit = Duration::from_secs(1);
    let Some(srv) = TestServer::start_with(TestOptions {
        deletion_lease: Duration::from_millis(600),
        deletion_step_limit: limit,
        // Past the limit: the limit stops each step, in the assessment.
        deletion_lock_wait: Duration::from_secs(30),
        deletion_assessment_give_ups: 2,
        ..Default::default()
    })
    .await
    else {
        return;
    };
    let (id, holder) = deletion_held_up(&srv).await;
    for n in 1..=2 {
        assert!(deletion::run_one(&srv.state).await.unwrap());
        let (_, d) = Api::viewer(&srv).get(&format!("/v1/deletions/{id}")).await;
        assert_eq!(d["state"], "pending", "{d}");
        assert!(
            d["last_error"]
                .as_str()
                .unwrap_or("")
                .contains("ran out of time"),
            "{d}"
        );
        assert_eq!(give_ups(&srv, id).await, n);
        due_now(&srv, id).await;
    }
    // The row deletion needs the row too; with it free, the assessment
    // would now finish, but it is not started again. This step does the
    // rows and the first sweep, which may take longer than 1 s on a
    // loaded machine: it runs without the tight limit.
    holder.commit().await.unwrap();
    let relaxed = segcap_server::AppState {
        config: std::sync::Arc::new(segcap_server::config::Config {
            deletion_step_limit: Duration::from_secs(60),
            ..(*srv.state.config).clone()
        }),
        ..srv.state.clone()
    };
    assert!(deletion::run_one(&relaxed).await.unwrap());
    let (_, d) = Api::viewer(&srv).get(&format!("/v1/deletions/{id}")).await;
    assert_eq!(d["state"], "sweeping", "{d}");
    assert_eq!(final_assessment(&srv).await, "failed");
    assert_eq!(give_ups(&srv, id).await, 0);
    srv.stop().await;
}

/// A requested deletion always completes: once the final assessment has
/// given up as often as allowed, the session is deleted without it and
/// the deletion entry records `failed`.
#[tokio::test(flavor = "multi_thread")]
async fn a_final_assessment_that_keeps_giving_up_lets_the_deletion_go_ahead() {
    let Some(srv) = TestServer::start_with(TestOptions {
        deletion_lock_wait: Duration::from_millis(500),
        deletion_assessment_give_ups: 3,
        ..Default::default()
    })
    .await
    else {
        return;
    };
    let (id, holder) = deletion_held_up(&srv).await;
    for n in 1..=2 {
        assert!(deletion::run_one(&srv.state).await.unwrap());
        let (_, d) = Api::viewer(&srv).get(&format!("/v1/deletions/{id}")).await;
        assert_eq!(d["state"], "pending", "{d}");
        assert_eq!(give_ups(&srv, id).await, n);
        due_now(&srv, id).await;
    }
    // The third give-up is the last allowed: the rows go anyway, once
    // the row is free.
    let release = release_once_the_assessment_gives_up(&srv, holder);
    assert!(deletion::run_one(&srv.state).await.unwrap());
    assert!(release.await.unwrap(), "the assessment never waited");
    let (_, d) = Api::viewer(&srv).get(&format!("/v1/deletions/{id}")).await;
    assert_eq!(d["state"], "sweeping", "{d}");
    assert_eq!(d["removed"]["sessions"], 1, "{d}");
    assert_eq!(final_assessment(&srv).await, "failed");
    assert_eq!(give_ups(&srv, id).await, 0);
    srv.stop().await;
}

/// A renewal that waits for the deletion's row while the step's own
/// transaction holds it does not stop the step: the step goes on,
/// commits, and the renewal then gets the row. (When the renewal was
/// awaited in the step's place, the step was not polled while it waited
/// and the two waited for each other for good.)
#[tokio::test(flavor = "multi_thread")]
async fn a_renewal_waiting_for_the_step_does_not_hold_the_step_up() {
    let Some(srv) = TestServer::start_with(TestOptions {
        // A renewal every 100 ms.
        deletion_lease: Duration::from_millis(300),
        deletion_lock_wait: Duration::from_secs(30),
        ..Default::default()
    })
    .await
    else {
        return;
    };
    let admin = Api::new(&srv, ADMIN_TOKEN);
    let (_, token) = enroll_earlier(&srv, "A").await;
    let dev = Api::new(&srv, &token);
    let sid = SessionId::new();
    record(&dev, sid, ago(5), 16, 0, &[Input::Human]).await;
    // Assessed already: the final assessment has nothing to append.
    ledger::run_until_idle(&srv.state).await.unwrap();
    let (st, d) = ask(&admin, session_request(sid, false)).await;
    assert_eq!(st, 202, "{d}");
    let id = d["id"].as_i64().unwrap();
    // Hold the lock every ledger append takes. The row deletion's
    // transaction updates the deletion's row and then waits here to
    // append its entry.
    let mut holder = srv.state.db.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(ledger::ENTRY_LOCK)
        .execute(&mut *holder)
        .await
        .unwrap();
    let state = srv.state.clone();
    let step = tokio::spawn(async move { deletion::run_one(&state).await.unwrap() });
    // Until a renewal waits for the row the step holds.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let renewal: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity
              WHERE datname = current_database() AND wait_event_type = 'Lock'
                AND query ILIKE '%lease_until%'",
        )
        .fetch_one(&srv.state.db)
        .await
        .unwrap();
        if renewal > 0 {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "no renewal waited");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    holder.commit().await.unwrap();
    let done = tokio::time::timeout(Duration::from_secs(20), step).await;
    assert!(matches!(done, Ok(Ok(true))), "the step did not finish");
    let (_, d) = Api::viewer(&srv).get(&format!("/v1/deletions/{id}")).await;
    assert_eq!(d["state"], "sweeping", "{d}");
    srv.stop().await;
}

/// Ending a step's connections goes by the step's own name: a backend
/// named for another step, or for anything else, is never ended.
#[tokio::test(flavor = "multi_thread")]
async fn ending_a_steps_connections_ends_no_other_backend() {
    use sqlx::{ConnectOptions, Connection};
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let base = (*srv.state.db.connect_options()).clone();
    let this = deletion::step_application_name(None, "aaaa");
    let other_step = deletion::step_application_name(None, "bbbb");
    let connect = |name: &str| {
        let options = base.clone().application_name(name);
        async move { options.connect().await.unwrap() }
    };
    let mut mine = connect(&this).await;
    let mut theirs = connect(&other_step).await;
    let mut unrelated = connect("segcap").await;
    // The prefix alone is not the name: no backend of another step goes.
    let mut prefix = connect(deletion::STEP_APPLICATION_NAME).await;

    assert_eq!(
        deletion::end_step_connections(&srv.state.db, &this)
            .await
            .unwrap(),
        1
    );
    assert!(sqlx::query("SELECT 1").execute(&mut mine).await.is_err());
    for (what, conn) in [
        ("another step's", &mut theirs),
        ("an unrelated", &mut unrelated),
        ("the bare prefix's", &mut prefix),
    ] {
        sqlx::query("SELECT 1")
            .execute(&mut *conn)
            .await
            .unwrap_or_else(|e| panic!("{what} backend was ended: {e}"));
    }
    for conn in [theirs, unrelated, prefix] {
        conn.close().await.unwrap();
    }
    srv.stop().await;
}

/// A step whose future is dropped in the middle (its task aborted, or a
/// panic unwinding it) stops renewing its lease, so the lease runs out
/// and another worker can take the deletion; and its connections are
/// ended.
#[tokio::test(flavor = "multi_thread")]
async fn a_step_dropped_midway_stops_renewing_its_lease() {
    let lease = Duration::from_millis(300);
    let Some(srv) = TestServer::start_with(TestOptions {
        deletion_lease: lease,
        deletion_lock_wait: Duration::from_secs(30),
        ..Default::default()
    })
    .await
    else {
        return;
    };
    let (id, holder) = deletion_held_up(&srv).await;
    let state = srv.state.clone();
    let step = tokio::spawn(async move { deletion::run_one(&state).await });
    let steps = "SELECT count(*) FROM pg_stat_activity
                  WHERE datname = current_database()
                    AND starts_with(application_name, $1 || ' ')";
    let waiting = |db: sqlx::PgPool| async move {
        let n: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity
              WHERE datname = current_database()
                AND starts_with(application_name, $1 || ' ')
                AND wait_event_type = 'Lock'",
        )
        .bind(deletion::STEP_APPLICATION_NAME)
        .fetch_one(&db)
        .await
        .unwrap();
        n
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while waiting(srv.state.db.clone()).await == 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "the step never waited"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // Renewals are going on: the lease moves.
    let lease_until = || async {
        let t: chrono::DateTime<chrono::Utc> =
            sqlx::query_scalar("SELECT lease_until FROM deletions WHERE id = $1")
                .bind(id)
                .fetch_one(&srv.state.db)
                .await
                .unwrap();
        t
    };
    let before = lease_until().await;
    tokio::time::sleep(lease).await;
    assert!(lease_until().await > before, "no renewal ran");

    step.abort();
    assert!(step.await.unwrap_err().is_cancelled());
    // A renewal already on its way may still land; after that the lease
    // runs out. While renewals go on it never does.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let expired: bool =
            sqlx::query_scalar("SELECT lease_until < now() FROM deletions WHERE id = $1")
                .bind(id)
                .fetch_one(&srv.state.db)
                .await
                .unwrap();
        if expired {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "renewals went on after the step"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // And the dropped step's connections are ended.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let left: i64 = sqlx::query_scalar(steps)
            .bind(deletion::STEP_APPLICATION_NAME)
            .fetch_one(&srv.state.db)
            .await
            .unwrap();
        if left == 0 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "{left} connections left"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    holder.rollback().await.unwrap();
    srv.stop().await;
}

/// A worker keeps its lease for as long as it works and renews it; a
/// worker whose lease ran out stops before it deletes anything more;
/// and two workers at the same objects count each one once.
#[tokio::test(flavor = "multi_thread")]
async fn a_lease_is_renewed_a_lost_one_stops_the_worker_and_counts_stay_exact() {
    let lease = Duration::from_millis(1500);
    let Some(srv) = TestServer::start_with(TestOptions {
        deletion_lease: lease,
        ..Default::default()
    })
    .await
    else {
        return;
    };
    let db = &srv.state.db;
    let admin = Api::new(&srv, ADMIN_TOKEN);
    let (device_id, token) = enroll_earlier(&srv, "A").await;
    let dev = Api::new(&srv, &token);
    let sessions = [SessionId::new(), SessionId::new(), SessionId::new()];
    for (i, sid) in sessions.iter().enumerate() {
        record(
            &dev,
            *sid,
            ago(9 - 2 * i as i64),
            16 + i as u32,
            0,
            &[Input::Human, Input::Human],
        )
        .await;
    }
    // What is there, exactly: every object and its size.
    let mut objects = 0i64;
    let mut bytes = 0i64;
    let mut token = None;
    loop {
        let (page, next) = srv.state.storage.list_objects("", token).await.unwrap();
        for o in page.iter().filter(|o| o.key != MARKER_KEY) {
            objects += 1;
            bytes += o.size as i64;
        }
        match next {
            Some(t) => token = Some(t),
            None => break,
        }
    }
    assert_eq!(objects, 12);
    let (st, d) = ask(
        &admin,
        json!({"scope": "device", "device_id": device_id, "actor": "maria",
               "reason": "left the project", "dry_run": false}),
    )
    .await;
    assert_eq!(st, 202, "{d}");
    let id = d["id"].as_i64().unwrap();
    assert_eq!(d["found"]["stored_bytes"], bytes);

    // One worker takes it. While it renews, nobody else gets it, well
    // past the time the first lease alone would have lasted.
    let first = deletion::claim(&srv.state).await.unwrap().unwrap();
    assert_eq!(first.id, id);
    for _ in 0..4 {
        tokio::time::sleep(lease / 2).await;
        assert!(deletion::claim(&srv.state).await.unwrap().is_none());
        assert!(deletion::renew(&srv.state, &first).await.unwrap());
    }
    // The rows go (this step does not need the lease to be anyone's).
    deletion::rows_step(&srv.state, id).await.unwrap();
    assert_eq!(bucket(&srv).await.len(), objects as usize);

    // It stops renewing. The lease runs out and a second worker takes
    // the deletion; the first one's lease is gone for good.
    // (The deletion now waits for its last sweep; make that due, so that
    // the lease is all that keeps it from being taken.)
    presigned_urls_have_expired(&srv).await;
    // `rows_step` ran outside the worker, so nothing renewed the lease
    // while it did, and on a slow machine it may have taken longer than
    // the lease: renew once more, as the holder would, before checking
    // that the lease is all that keeps others away.
    assert!(deletion::renew(&srv.state, &first).await.unwrap());
    assert!(deletion::claim(&srv.state).await.unwrap().is_none());
    tokio::time::sleep(lease + Duration::from_millis(300)).await;
    let second = deletion::claim(&srv.state).await.unwrap().unwrap();
    assert_eq!(second.id, id);
    assert!(!deletion::renew(&srv.state, &first).await.unwrap());
    // The first worker wakes up and goes on with its sweep: it notices
    // before it deletes a single object.
    let err = deletion::sweep_step_held(&srv.state, &first, false)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("lease"), "{err}");
    assert_eq!(bucket(&srv).await.len(), objects as usize);
    let (_, d) = Api::viewer(&srv).get(&format!("/v1/deletions/{id}")).await;
    assert_eq!(d["removed"]["objects"], 0);

    // Now two workers sweep the same objects at the same time (the
    // second with its lease, and one more that has lost track of whose
    // turn it is). Every object is counted once, every byte once.
    let (a, b, c) = tokio::join!(
        deletion::sweep_step_held(&srv.state, &second, false),
        deletion::sweep_step(&srv.state, id, false),
        deletion::sweep_step(&srv.state, id, false),
    );
    a.unwrap();
    b.unwrap();
    c.unwrap();
    assert!(bucket(&srv).await.is_empty());
    let (_, d) = Api::viewer(&srv).get(&format!("/v1/deletions/{id}")).await;
    assert_eq!(d["removed"]["objects"], objects, "{d}");
    assert_eq!(d["removed"]["bytes"], bytes, "{d}");
    // Sweeping again finds nothing and adds nothing.
    deletion::sweep_step_held(&srv.state, &second, false)
        .await
        .unwrap();
    let (_, d) = Api::viewer(&srv).get(&format!("/v1/deletions/{id}")).await;
    assert_eq!(d["removed"]["objects"], objects);

    // The second worker lets go; the last sweep completes the deletion
    // with the same counts, and the work table is emptied.
    sqlx::query("UPDATE deletions SET lease_until = NULL, lease_token = NULL WHERE id = $1")
        .bind(id)
        .execute(db)
        .await
        .unwrap();
    presigned_urls_have_expired(&srv).await;
    deletion::run_until_idle(&srv.state).await.unwrap();
    let (_, d) = Api::viewer(&srv).get(&format!("/v1/deletions/{id}")).await;
    assert_eq!(d["state"], "completed", "{d}");
    assert_eq!(
        d["removed"],
        json!({"sessions": 3, "segments": 6, "objects": objects, "bytes": bytes,
               "multipart_uploads": 0, "device": true})
    );
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM deletion_objects")
        .fetch_one(db)
        .await
        .unwrap();
    assert_eq!(left, 0);
    srv.stop().await;
}

/// The wait before the last sweep covers everything a recorder could
/// still be doing with a URL it was given before the deletion.
#[tokio::test(flavor = "multi_thread")]
async fn the_last_sweep_waits_out_the_request_timeout_and_the_url_lifetime() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let cfg = &srv.state.config;
    let wait = deletion::sweep_wait(cfg);
    assert_eq!(
        wait,
        cfg.limits.request_timeout + cfg.presign_ttl + deletion::SWEEP_MARGIN
    );
    let admin = Api::new(&srv, ADMIN_TOKEN);
    let (_, token) = enroll_earlier(&srv, "A").await;
    let dev = Api::new(&srv, &token);
    let sid = SessionId::new();
    record(&dev, sid, ago(5), 16, 0, &[Input::Human]).await;
    assert_eq!(ask(&admin, session_request(sid, false)).await.0, 202);
    deletion::run_until_idle(&srv.state).await.unwrap();
    let due_in: f64 = sqlx::query_scalar(
        "SELECT EXTRACT(EPOCH FROM not_before - now())::float8 FROM deletions WHERE state = 'sweeping'",
    )
    .fetch_one(&srv.state.db)
    .await
    .unwrap();
    let want = wait.as_secs_f64();
    assert!(due_in > want - 5.0 && due_in <= want, "{due_in} of {want}");
    srv.stop().await;
}
