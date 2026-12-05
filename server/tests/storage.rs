//! The storage job: every deletion path, and the properties that keep it
//! from deleting what is still needed. Also storage accounting and the
//! check that an identical re-upload stores nothing twice.

mod common;

use common::*;
use segcap_core::model::SessionId;
use segcap_server::config::{StorageConfig, StorageJobMode};
use segcap_server::jobs;
use segcap_server::lifecycle::{self, Mode, Policy, Reason, RunOutcome, RunStats};
use segcap_server::storage::{
    events_key, segment_key, upload_tag, verified_events_key, verified_segment_key,
};
use segcap_server::testing::{TestOptions, TestServer};
use segcap_server::AppState;
use serde_json::{json, Value};
use std::time::Duration;
use uuid::Uuid;

const HOUR: Duration = Duration::from_secs(3600);
const DAY: Duration = Duration::from_secs(86_400);
/// Older than every threshold of [`policy`].
const ANCIENT: Duration = Duration::from_secs(400 * 86_400);

async fn server() -> Option<TestServer> {
    // No background workers and no periodic storage job: each test runs
    // verification and the job itself.
    TestServer::start_with(TestOptions {
        verify_workers: 0,
        ..Default::default()
    })
    .await
}

/// Thresholds as an operator would set them. No retention.
fn policy() -> Policy {
    Policy {
        orphan_min_age: DAY,
        multipart_max_age: 7 * DAY,
        failed_grace: 3 * DAY,
        retention_video: None,
        retention_events: None,
        max_deletes: 1000,
    }
}

async fn run(srv: &TestServer, mode: Mode, policy: &Policy) -> RunStats {
    match lifecycle::run_now(&srv.state, mode, policy).await.unwrap() {
        RunOutcome::Ran(report) => {
            assert_eq!(report.mode, mode);
            report.stats
        }
        other => panic!("the job did not run: {other:?}"),
    }
}

async fn enforce(srv: &TestServer, policy: &Policy) -> RunStats {
    run(srv, Mode::Enforce, policy).await
}

/// Every key in the bucket, sorted.
async fn bucket(srv: &TestServer) -> Vec<String> {
    let mut keys = Vec::new();
    let mut token = None;
    loop {
        let (page, next) = srv.state.storage.list_objects("", token).await.unwrap();
        keys.extend(page.into_iter().map(|o| o.key));
        match next {
            Some(t) => token = Some(t),
            None => break,
        }
    }
    keys.sort();
    keys
}

async fn exists(srv: &TestServer, key: &str) -> bool {
    srv.state.storage.head_size(key).await.unwrap().is_some()
}

/// (key, upload id) of the multipart uploads in progress.
async fn uploads_in_progress(srv: &TestServer) -> Vec<(String, String)> {
    let (uploads, next) = srv
        .state
        .storage
        .list_multipart_uploads("", None)
        .await
        .unwrap();
    assert!(next.is_none());
    uploads.into_iter().map(|u| (u.key, u.upload_id)).collect()
}

async fn put(srv: &TestServer, key: &str, data: &[u8]) {
    srv.state
        .storage
        .client()
        .put_object()
        .bucket(srv.state.storage.bucket())
        .key(key)
        .body(data.to_vec().into())
        .send()
        .await
        .unwrap();
}

/// Make every object in the bucket look `by` old.
async fn age_bucket(srv: &TestServer, by: Duration) {
    for key in bucket(srv).await {
        srv.age_object(&key, by);
    }
}

/// Make the rows of a session's segments look `days` old.
async fn age_rows(srv: &TestServer, sid: SessionId, days: i32) {
    sqlx::query(
        "UPDATE segments
            SET updated_at = now() - make_interval(days => $2),
                verified_at = CASE WHEN verified_at IS NOT NULL
                                   THEN now() - make_interval(days => $2) END
          WHERE session_id = $1",
    )
    .bind(sid.0)
    .bind(days)
    .execute(&srv.state.db)
    .await
    .unwrap();
}

/// Upload one segment and run its verification. Returns the upload id
/// and the sizes of the segment and events files.
async fn upload_verified(
    srv: &TestServer,
    api: &Api,
    sid: SessionId,
    index: u32,
) -> (String, u64, u64) {
    let (data, info) = segment(sid, index, 2, 2000);
    let events = events_jsonl();
    let start = api.upload(&data, &info, &events).await;
    assert!(jobs::run_one(&srv.state).await.unwrap());
    let (st, v) = api
        .get(&format!("/v1/sessions/{sid}/segments/{index}"))
        .await;
    assert_eq!(st, 200);
    assert_eq!(v["state"], "verified", "{v}");
    (
        start["upload_id"].as_str().unwrap().to_owned(),
        data.len() as u64,
        events.len() as u64,
    )
}

async fn device(srv: &TestServer, name: &str) -> (Uuid, Api) {
    let (id, token) = srv.enroll(name).await;
    (id, Api::new(srv, &token))
}

async fn session(api: &Api) -> SessionId {
    let sid = SessionId(Uuid::new_v4());
    api.register(sid).await;
    sid
}

async fn seg_state(srv: &TestServer, sid: SessionId, index: u32) -> String {
    sqlx::query_scalar("SELECT state FROM segments WHERE session_id = $1 AND idx = $2")
        .bind(sid.0)
        .bind(index as i32)
        .fetch_one(&srv.state.db)
        .await
        .unwrap()
}

/// (action, reason, dry_run, completed) of the audit rows about `key`.
async fn audit_of(srv: &TestServer, key: &str) -> Vec<(String, String, bool, bool)> {
    sqlx::query_as(
        "SELECT action, reason, dry_run, completed_at IS NOT NULL FROM storage_audit
          WHERE object_key = $1 ORDER BY id",
    )
    .bind(key)
    .fetch_all(&srv.state.db)
    .await
    .unwrap()
}

async fn audit_count(srv: &TestServer) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM storage_audit")
        .fetch_one(&srv.state.db)
        .await
        .unwrap()
}

fn deleted(reason: Reason) -> Vec<(String, String, bool, bool)> {
    vec![("delete".into(), reason.as_str().into(), false, true)]
}

// ---- orphans --------------------------------------------------------------

#[tokio::test]
async fn orphan_objects_are_deleted_once_old_and_foreign_keys_never() {
    let Some(srv) = server().await else { return };
    let p = policy();
    // Objects of a session that does not exist, in both key spaces.
    let ghost = SessionId(Uuid::new_v4());
    let orphans = [
        segment_key(ghost, 0),
        events_key(ghost, 0),
        verified_segment_key(ghost, 0, "some-upload"),
        verified_events_key(ghost, 0, "some-upload"),
    ];
    // Keys this server does not write: other prefixes, and names under
    // its prefixes that are not its own.
    let foreign = [
        "backups/2026/dump.sql".to_owned(),
        "uploads/README.txt".to_owned(),
        format!("uploads/{ghost}/notes.txt"),
        format!("uploads/{ghost}/seg_000000.mp4.bak"),
        format!("verified/{ghost}/seg_000000.mp4"),
        format!("verified/{ghost}/not-a-tag/seg_000000.mp4"),
    ];
    for key in orphans.iter().chain(&foreign) {
        put(&srv, key, b"0123456789").await;
    }
    let before = bucket(&srv).await;

    // Just written: nothing is old enough, whatever it is.
    let stats = enforce(&srv, &p).await;
    assert_eq!(stats.removed_total(), 0);
    assert_eq!(stats.young["orphan_upload"].objects, 2);
    assert_eq!(stats.young["orphan_copy"].objects, 2);
    assert_eq!(bucket(&srv).await, before);

    // One hour short of the threshold: still nothing.
    age_bucket(&srv, DAY - HOUR).await;
    assert_eq!(enforce(&srv, &p).await.removed_total(), 0);
    assert_eq!(bucket(&srv).await, before);

    age_bucket(&srv, DAY + HOUR).await;
    let stats = enforce(&srv, &p).await;
    assert_eq!(stats.removed_objects(Reason::OrphanUpload), 2);
    assert_eq!(stats.removed_objects(Reason::OrphanCopy), 2);
    assert_eq!(stats.removed["orphan_upload"].bytes, 20);
    assert_eq!(stats.errors, 0);
    // The foreign keys are all still there, and only they.
    let mut want = foreign.to_vec();
    want.sort();
    assert_eq!(bucket(&srv).await, want);
    // Those under the two prefixes were listed and counted as unknown.
    assert_eq!(stats.unknown.objects, 5);

    // One audit row per deletion, completed.
    assert_eq!(
        audit_of(&srv, &orphans[0]).await,
        deleted(Reason::OrphanUpload)
    );
    assert_eq!(
        audit_of(&srv, &orphans[2]).await,
        deleted(Reason::OrphanCopy)
    );
    assert_eq!(audit_count(&srv).await, 4);
    let (session, idx, bytes): (Uuid, i32, i64) =
        sqlx::query_as("SELECT session_id, idx, bytes FROM storage_audit WHERE object_key = $1")
            .bind(&orphans[1])
            .fetch_one(&srv.state.db)
            .await
            .unwrap();
    assert_eq!((session, idx, bytes), (ghost.0, 0, 10));

    // A run with nothing to do deletes nothing and adds no audit rows.
    assert_eq!(enforce(&srv, &p).await.removed_total(), 0);
    assert_eq!(audit_count(&srv).await, 4);
}

#[tokio::test]
async fn objects_of_a_deleted_session_are_orphans() {
    let Some(srv) = server().await else { return };
    let (_, api) = device(&srv, "a").await;
    let sid = session(&api).await;
    let (upload_id, _, _) = upload_verified(&srv, &api, sid, 0).await;
    let keys = [
        verified_segment_key(sid, 0, &upload_id),
        verified_events_key(sid, 0, &upload_id),
    ];
    assert_eq!(bucket(&srv).await, {
        let mut k = keys.to_vec();
        k.sort();
        k
    });
    age_bucket(&srv, ANCIENT).await;
    age_rows(&srv, sid, 400).await;

    // While the session exists its verified copies are kept, however old.
    assert_eq!(enforce(&srv, &policy()).await.removed_total(), 0);
    assert_eq!(bucket(&srv).await.len(), 2);

    // The session is deleted (segments cascade); the accounting trigger
    // must not get in the way.
    assert_eq!(
        srv.sql("DELETE FROM sessions WHERE id = $1", sid.0).await,
        1
    );
    let stats = enforce(&srv, &policy()).await;
    assert_eq!(stats.removed_objects(Reason::OrphanCopy), 2);
    assert!(bucket(&srv).await.is_empty());
    // The audit trail outlives the session.
    assert_eq!(audit_of(&srv, &keys[0]).await, deleted(Reason::OrphanCopy));
}

// ---- in-flight uploads ------------------------------------------------------

#[tokio::test]
async fn an_upload_in_flight_is_never_deleted_however_old_its_objects_are() {
    let Some(srv) = server().await else { return };
    let (_, api) = device(&srv, "a").await;
    let sid = session(&api).await;
    let (data, info) = segment(sid, 0, 2, 2000);
    let events = events_jsonl();
    let base = format!("/v1/sessions/{sid}/segments/0");
    let (st, start) = api
        .post(
            &format!("{base}/uploads"),
            start_body(&info, &events, 5 * MIB),
        )
        .await;
    assert_eq!(st, 200, "{start}");
    // Parts and the events file are in storage; `complete` has not been
    // called. The segment is `pending`.
    let (upload_id, parts) = upload_all(&start, &data, &events).await;
    assert_eq!(seg_state(&srv, sid, 0).await, "pending");
    assert_eq!(bucket(&srv).await, vec![events_key(sid, 0)]);
    assert_eq!(
        uploads_in_progress(&srv).await,
        vec![(segment_key(sid, 0), upload_id.clone())]
    );

    // Storage says everything is ancient, but the client asked about the
    // upload just now (the row is fresh): nothing is touched.
    age_bucket(&srv, ANCIENT).await;
    srv.age_upload(&upload_id, ANCIENT);
    let stats = enforce(&srv, &policy()).await;
    assert_eq!(stats.removed_total(), 0, "{stats:?}");
    assert_eq!(stats.multipart_uploads, 1);

    // The row is old too, but the upload is younger than the multipart
    // age: past the orphan age it is still an upload in flight.
    age_rows(&srv, sid, 400).await;
    srv.age_upload(&upload_id, 2 * DAY);
    let stats = enforce(&srv, &policy()).await;
    assert_eq!(stats.removed_total(), 0, "{stats:?}");
    assert_eq!(bucket(&srv).await, vec![events_key(sid, 0)]);
    assert_eq!(uploads_in_progress(&srv).await.len(), 1);
    assert_eq!(audit_count(&srv).await, 0);

    // And it can still be completed and verified.
    let (st, v) = api
        .post(
            &format!("{base}/complete"),
            json!({"upload_id": upload_id, "parts": parts}),
        )
        .await;
    assert_eq!(st, 202, "{v}");
    // Uploaded, not verified yet: its files are kept at any age.
    age_bucket(&srv, ANCIENT).await;
    age_rows(&srv, sid, 400).await;
    let before = bucket(&srv).await;
    assert_eq!(before, vec![events_key(sid, 0), segment_key(sid, 0)]);
    assert_eq!(enforce(&srv, &policy()).await.removed_total(), 0);
    assert_eq!(bucket(&srv).await, before);
    assert!(jobs::run_one(&srv.state).await.unwrap());
    assert_eq!(seg_state(&srv, sid, 0).await, "verified");
}

#[tokio::test]
async fn a_multipart_upload_nobody_continues_is_aborted_but_its_pending_files_stay() {
    let Some(srv) = server().await else { return };
    let (_, api) = device(&srv, "a").await;
    let sid = session(&api).await;
    let (data, info) = segment(sid, 0, 2, 2000);
    let events = events_jsonl();
    let (st, start) = api
        .post(
            &format!("/v1/sessions/{sid}/segments/0/uploads"),
            start_body(&info, &events, 5 * MIB),
        )
        .await;
    assert_eq!(st, 200, "{start}");
    let (upload_id, _) = upload_all(&start, &data, &events).await;

    // Upload and row both older than the multipart age: the upload bills
    // for parts nobody will complete.
    age_bucket(&srv, ANCIENT).await;
    age_rows(&srv, sid, 8).await;
    srv.age_upload(&upload_id, 8 * DAY);
    let stats = enforce(&srv, &policy()).await;
    assert_eq!(
        stats.removed_objects(Reason::StaleMultipart),
        1,
        "{stats:?}"
    );
    assert_eq!(stats.removed["stale_multipart"].bytes, data.len() as u64);
    assert_eq!(stats.removed_total(), 1);
    assert!(uploads_in_progress(&srv).await.is_empty());
    // The segment is still pending and its events file is still there:
    // the client may start the upload over.
    assert_eq!(seg_state(&srv, sid, 0).await, "pending");
    assert_eq!(bucket(&srv).await, vec![events_key(sid, 0)]);
    let (action, reason, upload, completed): (String, String, String, bool) = sqlx::query_as(
        "SELECT action, reason, upload_id, completed_at IS NOT NULL FROM storage_audit",
    )
    .fetch_one(&srv.state.db)
    .await
    .unwrap();
    assert_eq!(
        (action.as_str(), reason.as_str(), upload, completed),
        ("abort", "stale_multipart", upload_id, true)
    );
}

#[tokio::test]
async fn a_multipart_upload_no_segment_refers_to_is_aborted_once_old() {
    let Some(srv) = server().await else { return };
    let (_, api) = device(&srv, "a").await;
    let sid = session(&api).await;
    let storage = &srv.state.storage;
    // What a crashed upload start leaves behind: an upload in storage,
    // no row.
    let key = segment_key(sid, 7);
    let orphan = storage.create_multipart(&key, "video/mp4").await.unwrap();
    // And an upload of a session that does not exist.
    let ghost_key = segment_key(SessionId(Uuid::new_v4()), 0);
    let ghost = storage
        .create_multipart(&ghost_key, "video/mp4")
        .await
        .unwrap();
    // And one under a key that is not a segment file: never touched.
    let foreign = storage
        .create_multipart("uploads/something-else.bin", "video/mp4")
        .await
        .unwrap();

    // Fresh: a start request may be between storage and the database.
    let stats = enforce(&srv, &policy()).await;
    assert_eq!(stats.removed_total(), 0);
    assert_eq!(stats.young["unreferenced_multipart"].objects, 2);
    assert_eq!(uploads_in_progress(&srv).await.len(), 3);

    for id in [&orphan, &ghost, &foreign] {
        srv.age_upload(id, DAY + HOUR);
    }
    let stats = enforce(&srv, &policy()).await;
    assert_eq!(stats.removed_objects(Reason::UnreferencedMultipart), 2);
    assert_eq!(
        uploads_in_progress(&srv).await,
        vec![("uploads/something-else.bin".to_owned(), foreign)]
    );
}

// ---- verified ---------------------------------------------------------------

#[tokio::test]
async fn a_verified_segment_keeps_its_copies_and_loses_a_leftover_original() {
    let Some(srv) = server().await else { return };
    let (_, api) = device(&srv, "a").await;
    let sid = session(&api).await;
    let (upload_id, size, events_size) = upload_verified(&srv, &api, sid, 0).await;
    let copies = vec![
        verified_events_key(sid, 0, &upload_id),
        verified_segment_key(sid, 0, &upload_id),
    ];
    // The verifier deletes the originals itself.
    assert_eq!(bucket(&srv).await, copies);

    // As if those deletes had failed: the originals are back.
    put(&srv, &segment_key(sid, 0), &vec![0u8; size as usize]).await;
    put(&srv, &events_key(sid, 0), &vec![0u8; events_size as usize]).await;
    // And copies of an upload this segment held before.
    let stale = [
        verified_segment_key(sid, 0, "an-earlier-upload"),
        verified_events_key(sid, 0, "an-earlier-upload"),
    ];
    for key in &stale {
        put(&srv, key, b"old").await;
    }

    // Old objects, fresh verdict: the originals wait.
    age_bucket(&srv, ANCIENT).await;
    let stats = enforce(&srv, &policy()).await;
    assert_eq!(stats.removed_objects(Reason::VerifiedOriginal), 0);
    assert_eq!(stats.young["verified_original"].objects, 2);
    // The superseded copies only need to be old themselves.
    assert_eq!(stats.removed_objects(Reason::SupersededCopy), 2);
    assert_eq!(bucket(&srv).await.len(), 4);

    age_rows(&srv, sid, 400).await;
    let stats = enforce(&srv, &policy()).await;
    assert_eq!(stats.removed_objects(Reason::VerifiedOriginal), 2);
    assert_eq!(stats.removed_total(), 2);
    assert_eq!(bucket(&srv).await, copies);
    assert_eq!(
        audit_of(&srv, &segment_key(sid, 0)).await,
        deleted(Reason::VerifiedOriginal)
    );

    // What is served is untouched and still served.
    let viewer = Api::viewer(&srv);
    let media = viewer
        .get_raw(&format!("/v1/sessions/{sid}/segments/0/media"))
        .await;
    assert_eq!(media.status(), 302);
    let location = media.headers()["location"].to_str().unwrap().to_owned();
    let body = reqwest::get(location).await.unwrap().bytes().await.unwrap();
    assert_eq!(body.len() as u64, size);
    let (st, events) = viewer
        .get(&format!("/v1/sessions/{sid}/segments/0/events"))
        .await;
    assert_eq!(st, 200);
    assert_eq!(events.as_array().unwrap().len(), 2);
    assert_eq!(stats.missing, 0);
}

#[tokio::test]
async fn an_original_is_kept_while_its_verified_copy_is_not_in_the_bucket() {
    let Some(srv) = server().await else { return };
    let (_, api) = device(&srv, "a").await;
    let sid = session(&api).await;
    let (upload_id, size, _) = upload_verified(&srv, &api, sid, 0).await;
    // The original is back, and the served copy is gone (deleted behind
    // the server's back): the original is now the only copy of the video.
    put(&srv, &segment_key(sid, 0), &vec![0u8; size as usize]).await;
    let copy = verified_segment_key(sid, 0, &upload_id);
    srv.state.storage.try_delete(&copy).await.unwrap();
    age_bucket(&srv, ANCIENT).await;
    age_rows(&srv, sid, 400).await;

    let stats = enforce(&srv, &policy()).await;
    assert_eq!(stats.removed_total(), 0, "{stats:?}");
    assert_eq!(stats.rechecked_kept, 1);
    assert!(exists(&srv, &segment_key(sid, 0)).await);
    // The missing copy is reported, once, and nothing is changed for it.
    assert_eq!(stats.missing, 1);
    assert_eq!(
        audit_of(&srv, &copy).await,
        vec![("missing".into(), "missing_video".into(), false, false)]
    );
    assert_eq!(seg_state(&srv, sid, 0).await, "verified");
    let stats = enforce(&srv, &policy()).await;
    assert_eq!(stats.missing, 1);
    assert_eq!(audit_of(&srv, &copy).await.len(), 1);
}

#[tokio::test]
async fn a_session_whose_objects_all_vanished_is_reported_missing() {
    let Some(srv) = server().await else { return };
    let (_, api) = device(&srv, "a").await;
    let sid = session(&api).await;
    let (upload_id, _, _) = upload_verified(&srv, &api, sid, 0).await;
    for key in bucket(&srv).await {
        srv.state.storage.try_delete(&key).await.unwrap();
    }
    // A verdict younger than the orphan age is not judged: the listing
    // may be older than the verdict.
    assert_eq!(enforce(&srv, &policy()).await.missing, 0);
    age_rows(&srv, sid, 2).await;
    let stats = enforce(&srv, &policy()).await;
    assert_eq!(stats.missing, 2);
    assert_eq!(stats.removed_total(), 0);
    assert_eq!(
        audit_of(&srv, &verified_events_key(sid, 0, &upload_id)).await,
        vec![("missing".into(), "missing_events".into(), false, false)]
    );
}

// ---- failed and lost -------------------------------------------------------

/// Upload a segment whose bytes do not match the registered SHA-256 and
/// let verification reject it.
async fn upload_failed(srv: &TestServer, api: &Api, sid: SessionId, index: u32) -> String {
    let (mut data, info) = segment(sid, index, 2, 2000);
    let last = data.len() - 1;
    data[last] ^= 0xff;
    let start = api.upload(&data, &info, &events_jsonl()).await;
    assert!(jobs::run_one(&srv.state).await.unwrap());
    assert_eq!(seg_state(srv, sid, index).await, "failed");
    start["upload_id"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn files_of_a_failed_segment_go_after_the_grace_period() {
    let Some(srv) = server().await else { return };
    let (_, api) = device(&srv, "a").await;
    let sid = session(&api).await;
    let upload_id = upload_failed(&srv, &api, sid, 0).await;
    // The rejected originals stay in `uploads/`; the verifier removed
    // its copies. Put one back, as if that removal had failed.
    let originals = vec![events_key(sid, 0), segment_key(sid, 0)];
    assert_eq!(bucket(&srv).await, originals);
    let copy = verified_segment_key(sid, 0, &upload_id);
    put(&srv, &copy, b"rejected").await;

    // Inside the grace period (3 days): kept for inspection.
    age_bucket(&srv, 2 * DAY).await;
    age_rows(&srv, sid, 2).await;
    let stats = enforce(&srv, &policy()).await;
    assert_eq!(stats.removed_objects(Reason::FailedOriginal), 0);
    assert_eq!(stats.young["failed_original"].objects, 2);
    // The copy of a rejected upload has no grace period beyond the
    // orphan age.
    assert_eq!(stats.removed_objects(Reason::FailedCopy), 1);
    assert_eq!(bucket(&srv).await, originals);

    // Old objects but a recent verdict: kept.
    age_bucket(&srv, ANCIENT).await;
    assert_eq!(enforce(&srv, &policy()).await.removed_total(), 0);

    age_rows(&srv, sid, 4).await;
    let stats = enforce(&srv, &policy()).await;
    assert_eq!(stats.removed_objects(Reason::FailedOriginal), 2);
    assert!(bucket(&srv).await.is_empty());
    assert_eq!(seg_state(&srv, sid, 0).await, "failed");
    assert_eq!(audit_of(&srv, &copy).await, deleted(Reason::FailedCopy));

    // The client can still replace the segment with a good upload.
    upload_verified(&srv, &api, sid, 0).await;
    assert_eq!(bucket(&srv).await.len(), 2);
}

#[tokio::test]
async fn a_failed_segment_being_uploaded_again_keeps_its_files() {
    let Some(srv) = server().await else { return };
    let (_, api) = device(&srv, "a").await;
    let sid = session(&api).await;
    upload_failed(&srv, &api, sid, 0).await;
    // The client starts over and has put the new events file; the old
    // segment object is still under the same key.
    let (data, info) = segment(sid, 0, 2, 2000);
    let events = events_jsonl();
    let base = format!("/v1/sessions/{sid}/segments/0");
    let (st, start) = api
        .post(
            &format!("{base}/uploads"),
            start_body(&info, &events, 5 * MIB),
        )
        .await;
    assert_eq!(st, 200, "{start}");
    let (upload_id, parts) = upload_all(&start, &data, &events).await;
    assert_eq!(seg_state(&srv, sid, 0).await, "pending");

    age_bucket(&srv, ANCIENT).await;
    age_rows(&srv, sid, 5).await;
    let before = bucket(&srv).await;
    assert_eq!(before.len(), 2);
    let stats = enforce(&srv, &policy()).await;
    assert_eq!(stats.removed_total(), 0, "{stats:?}");
    assert_eq!(bucket(&srv).await, before);

    let (st, v) = api
        .post(
            &format!("{base}/complete"),
            json!({"upload_id": upload_id, "parts": parts}),
        )
        .await;
    assert_eq!(st, 202, "{v}");
    assert!(jobs::run_one(&srv.state).await.unwrap());
    assert_eq!(seg_state(&srv, sid, 0).await, "verified");
}

#[tokio::test]
async fn files_of_a_lost_segment_are_deleted() {
    let Some(srv) = server().await else { return };
    let (_, api) = device(&srv, "a").await;
    let sid = session(&api).await;
    let (data, info) = segment(sid, 0, 2, 2000);
    let events = events_jsonl();
    let (st, start) = api
        .post(
            &format!("/v1/sessions/{sid}/segments/0/uploads"),
            start_body(&info, &events, 5 * MIB),
        )
        .await;
    assert_eq!(st, 200, "{start}");
    upload_all(&start, &data, &events).await;
    // The client gives the segment up.
    assert_eq!(api.tombstone(sid, 0, 1).await, 204);
    assert_eq!(seg_state(&srv, sid, 0).await, "lost");
    // The tombstone aborted the multipart upload; the events file stays.
    assert!(uploads_in_progress(&srv).await.is_empty());
    assert_eq!(bucket(&srv).await, vec![events_key(sid, 0)]);
    // A copy from an upload the row once held.
    let copy = verified_segment_key(sid, 0, "an-earlier-upload");
    put(&srv, &copy, b"old").await;

    assert_eq!(enforce(&srv, &policy()).await.removed_total(), 0);
    age_bucket(&srv, 2 * DAY).await;
    // Old objects, but the tombstone is recent.
    let stats = enforce(&srv, &policy()).await;
    assert_eq!(stats.removed_objects(Reason::LostOriginal), 0);
    assert_eq!(stats.removed_objects(Reason::SupersededCopy), 1);
    age_rows(&srv, sid, 2).await;
    let stats = enforce(&srv, &policy()).await;
    assert_eq!(stats.removed_objects(Reason::LostOriginal), 1);
    assert!(bucket(&srv).await.is_empty());
    assert_eq!(seg_state(&srv, sid, 0).await, "lost");
    assert_eq!(
        audit_of(&srv, &events_key(sid, 0)).await,
        deleted(Reason::LostOriginal)
    );
}

// ---- the decision is made again under the row lock ------------------------------

#[tokio::test]
async fn a_segment_that_changes_before_the_delete_keeps_its_files() {
    let Some(srv) = server().await else { return };
    let (_, api) = device(&srv, "a").await;
    let sid = session(&api).await;
    upload_failed(&srv, &api, sid, 0).await;
    age_bucket(&srv, ANCIENT).await;
    age_rows(&srv, sid, 400).await;
    let before = bucket(&srv).await;
    assert_eq!(before.len(), 2);

    // Another transaction holds the session row, as an upload start or a
    // verifier would. The job lists the files as garbage of a failed
    // segment, then has to wait for the row before it may delete.
    let db = &srv.state.db;
    let mut tx = db.begin().await.unwrap();
    sqlx::query("SELECT id FROM sessions WHERE id = $1 FOR UPDATE")
        .bind(sid.0)
        .execute(&mut *tx)
        .await
        .unwrap();
    let state = srv.state.clone();
    let job =
        tokio::spawn(async move { lifecycle::run_now(&state, Mode::Enforce, &policy()).await });
    let mut waiting = false;
    for _ in 0..400 {
        let n: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity
              WHERE datname = current_database() AND wait_event_type = 'Lock'",
        )
        .fetch_one(db)
        .await
        .unwrap();
        if n > 0 {
            waiting = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(waiting, "the job never waited for the session row");
    // Meanwhile the segment stops being garbage: the client started over.
    sqlx::query("UPDATE segments SET state = 'pending' WHERE session_id = $1")
        .bind(sid.0)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    let RunOutcome::Ran(report) = job.await.unwrap().unwrap() else {
        panic!("the job did not run");
    };
    assert_eq!(report.stats.eligible_objects(Reason::FailedOriginal), 2);
    assert_eq!(report.stats.rechecked_kept, 2);
    assert_eq!(report.stats.removed_total(), 0);
    assert_eq!(bucket(&srv).await, before);
    assert_eq!(audit_count(&srv).await, 0);
}

// ---- dry run ----------------------------------------------------------------

/// Garbage of every kind, and a verified segment old enough for
/// retention. Returns the session with the verified segments.
async fn litter(srv: &TestServer, api: &Api) -> SessionId {
    let ghost = SessionId(Uuid::new_v4());
    put(srv, &segment_key(ghost, 0), b"orphan").await;
    put(srv, &verified_segment_key(ghost, 0, "u"), b"orphan").await;
    let storage = &srv.state.storage;
    let upload = storage
        .create_multipart(&segment_key(ghost, 1), "video/mp4")
        .await
        .unwrap();
    srv.age_upload(&upload, ANCIENT);

    let sid = session(api).await;
    let (_, size, _) = upload_verified(srv, api, sid, 0).await;
    put(srv, &segment_key(sid, 0), &vec![0u8; size as usize]).await;
    put(
        srv,
        &verified_events_key(sid, 0, "an-earlier-upload"),
        b"old",
    )
    .await;
    upload_failed(srv, api, sid, 1).await;
    age_bucket(srv, ANCIENT).await;
    age_rows(srv, sid, 400).await;
    sid
}

fn with_retention() -> Policy {
    Policy {
        retention_video: Some(30 * DAY),
        retention_events: Some(90 * DAY),
        ..policy()
    }
}

#[tokio::test]
async fn a_dry_run_deletes_nothing_and_says_what_it_would_delete() {
    let Some(srv) = server().await else { return };
    let (_, api) = device(&srv, "a").await;
    let sid = litter(&srv, &api).await;
    let before = bucket(&srv).await;
    let uploads_before = uploads_in_progress(&srv).await;
    let expired = "SELECT count(*) FROM segments
                    WHERE video_expired_at IS NOT NULL OR events_expired_at IS NOT NULL";
    let p = with_retention();

    let dry = run(&srv, Mode::DryRun, &p).await;
    // Nothing changed anywhere.
    assert_eq!(bucket(&srv).await, before);
    assert_eq!(uploads_in_progress(&srv).await, uploads_before);
    let n: i64 = sqlx::query_scalar(expired)
        .fetch_one(&srv.state.db)
        .await
        .unwrap();
    assert_eq!(n, 0);
    assert!(dry.removed.is_empty(), "{dry:?}");
    assert_eq!(dry.errors, 0);
    // But everything was found.
    for (reason, objects) in [
        (Reason::OrphanUpload, 1),
        (Reason::OrphanCopy, 1),
        (Reason::UnreferencedMultipart, 1),
        (Reason::VerifiedOriginal, 1),
        (Reason::SupersededCopy, 1),
        (Reason::FailedOriginal, 2),
        (Reason::ExpiredVideo, 1),
        (Reason::ExpiredEvents, 1),
    ] {
        assert_eq!(dry.eligible_objects(reason), objects, "{reason:?}");
    }
    assert_eq!(dry.eligible_total(), 9);
    // Every finding is on record as a dry run, none as done.
    let rows: Vec<(bool, bool)> =
        sqlx::query_as("SELECT dry_run, completed_at IS NOT NULL FROM storage_audit")
            .fetch_all(&srv.state.db)
            .await
            .unwrap();
    assert_eq!(rows.len(), 9);
    assert!(rows.iter().all(|r| *r == (true, false)));
    // The viewer still gets the segment.
    let viewer = Api::viewer(&srv);
    let media = viewer
        .get_raw(&format!("/v1/sessions/{sid}/segments/0/media"))
        .await;
    assert_eq!(media.status(), 302);

    // A second dry run finds the same and records nothing twice.
    let again = run(&srv, Mode::DryRun, &p).await;
    assert_eq!(again.eligible, dry.eligible);
    assert_eq!(bucket(&srv).await, before);
    assert_eq!(audit_count(&srv).await, 9);

    // Enforce then removes exactly what the dry run announced.
    let done = enforce(&srv, &p).await;
    assert_eq!(done.eligible, dry.eligible);
    assert_eq!(done.removed_total(), 9);
    assert_eq!(done.removed, done.eligible);
    assert!(uploads_in_progress(&srv).await.is_empty());
    assert!(bucket(&srv).await.is_empty());
}

// ---- retention -----------------------------------------------------------------

#[tokio::test]
async fn without_a_retention_window_nothing_verified_is_ever_deleted() {
    let Some(srv) = server().await else { return };
    let (_, api) = device(&srv, "a").await;
    let sid = session(&api).await;
    for index in 0..3 {
        upload_verified(&srv, &api, sid, index).await;
    }
    // Ten years on.
    age_bucket(&srv, 3650 * DAY).await;
    age_rows(&srv, sid, 3650).await;
    let before = bucket(&srv).await;
    assert_eq!(before.len(), 6);

    // The default configuration has no window.
    let default = Policy::from(&StorageConfig::default());
    assert_eq!(default.retention_video, None);
    assert_eq!(default.retention_events, None);
    for p in [default, policy()] {
        for mode in [Mode::DryRun, Mode::Enforce] {
            let stats = run(&srv, mode, &p).await;
            assert_eq!(stats.eligible_total(), 0, "{stats:?}");
            assert_eq!(stats.removed_total(), 0);
        }
    }
    assert_eq!(bucket(&srv).await, before);
    let expired: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM segments
          WHERE video_expired_at IS NOT NULL OR events_expired_at IS NOT NULL",
    )
    .fetch_one(&srv.state.db)
    .await
    .unwrap();
    assert_eq!(expired, 0);
    assert_eq!(audit_count(&srv).await, 0);
}

#[tokio::test]
async fn retention_expires_old_verified_segments_inside_the_watermark_only() {
    let Some(srv) = server().await else { return };
    let (_, api) = device(&srv, "a").await;
    let viewer = Api::viewer(&srv);
    let sid = session(&api).await;
    // 0 and 1 are inside the processed watermark. 3 is verified but
    // behind the hole at 2, so no consumer has been offered it yet.
    let (u0, size, events_size) = upload_verified(&srv, &api, sid, 0).await;
    let (u1, _, _) = upload_verified(&srv, &api, sid, 1).await;
    let (u3, _, _) = upload_verified(&srv, &api, sid, 3).await;
    let through: i32 = sqlx::query_scalar("SELECT final_through FROM sessions WHERE id = $1")
        .bind(sid.0)
        .fetch_one(&srv.state.db)
        .await
        .unwrap();
    assert_eq!(through, 2);
    // 0 and 3 were verified 40 days ago, 1 was verified 10 days ago.
    age_rows(&srv, sid, 40).await;
    sqlx::query(
        "UPDATE segments SET verified_at = now() - interval '10 days'
          WHERE session_id = $1 AND idx = 1",
    )
    .bind(sid.0)
    .execute(&srv.state.db)
    .await
    .unwrap();
    age_bucket(&srv, 40 * DAY).await;
    let playlist_before = viewer.playlist(sid).await;
    let (_, usage) = viewer.get("/v1/storage").await;
    assert_eq!(usage["stored"]["video_bytes"], 3 * size);
    assert_eq!(usage["stored"]["events_bytes"], 3 * events_size);

    // Video is kept 30 days after verification; events have no window.
    let video_only = Policy {
        retention_video: Some(30 * DAY),
        ..policy()
    };
    let stats = enforce(&srv, &video_only).await;
    assert_eq!(stats.removed_objects(Reason::ExpiredVideo), 1, "{stats:?}");
    assert_eq!(stats.removed["expired_video"].bytes, size);
    assert_eq!(stats.removed_total(), 1);
    let gone = verified_segment_key(sid, 0, &u0);
    assert!(!exists(&srv, &gone).await);
    // Its events file, the younger segment and the one outside the
    // watermark are all still there.
    for key in [
        verified_events_key(sid, 0, &u0),
        verified_segment_key(sid, 1, &u1),
        verified_events_key(sid, 1, &u1),
        verified_segment_key(sid, 3, &u3),
        verified_events_key(sid, 3, &u3),
    ] {
        assert!(exists(&srv, &key).await, "{key}");
    }
    assert_eq!(audit_of(&srv, &gone).await, deleted(Reason::ExpiredVideo));

    // The row is still verified; it says when the file went.
    let (_, segs) = viewer.get(&format!("/v1/sessions/{sid}/segments")).await;
    let segs = segs["segments"].as_array().unwrap();
    assert_eq!(segs[0]["state"], "verified");
    assert!(segs[0]["video_expired_at"].is_string(), "{}", segs[0]);
    assert!(segs[0]["events_expired_at"].is_null());
    assert!(segs[1]["video_expired_at"].is_null());
    // The media route says so too, instead of redirecting to nothing.
    let (st, body) = viewer
        .get(&format!("/v1/sessions/{sid}/segments/0/media"))
        .await;
    assert_eq!(st, 410, "{body}");
    assert_eq!(body["error"], "gone");
    let (st, _) = viewer
        .get(&format!("/v1/sessions/{sid}/segments/0/events"))
        .await;
    assert_eq!(st, 200);
    let ok = viewer
        .get_raw(&format!("/v1/sessions/{sid}/segments/1/media"))
        .await;
    assert_eq!(ok.status(), 302);
    // The playlist is what it was, and the watermark has not moved.
    assert_eq!(viewer.playlist(sid).await, playlist_before);
    // Accounting follows.
    let (_, usage) = viewer.get("/v1/storage").await;
    assert_eq!(usage["stored"]["video_bytes"], 2 * size);
    assert_eq!(usage["stored"]["events_bytes"], 3 * events_size);
    assert_eq!(usage["stored"]["segments"], 2);

    // Running again changes nothing more, and the expired segment is not
    // reported missing.
    let stats = enforce(&srv, &video_only).await;
    assert_eq!(stats.removed_total(), 0);
    assert_eq!(stats.missing, 0);

    // Now events get a window as well.
    let both = Policy {
        retention_events: Some(35 * DAY),
        ..video_only
    };
    let stats = enforce(&srv, &both).await;
    assert_eq!(stats.removed_objects(Reason::ExpiredEvents), 1);
    assert_eq!(stats.removed_total(), 1);
    let (st, body) = viewer
        .get(&format!("/v1/sessions/{sid}/segments/0/events"))
        .await;
    assert_eq!(st, 410, "{body}");
    assert_eq!(bucket(&srv).await.len(), 4);

    // The hole closes: segment 3 is now inside the watermark and old
    // enough, so the next run expires it.
    upload_verified(&srv, &api, sid, 2).await;
    let stats = enforce(&srv, &both).await;
    assert_eq!(stats.removed_objects(Reason::ExpiredVideo), 1);
    assert_eq!(stats.removed_objects(Reason::ExpiredEvents), 1);
    assert!(!exists(&srv, &verified_segment_key(sid, 3, &u3)).await);
}

#[tokio::test]
async fn an_expired_object_whose_delete_failed_is_removed_by_a_later_run() {
    let Some(srv) = server().await else { return };
    let (_, api) = device(&srv, "a").await;
    let sid = session(&api).await;
    let (upload_id, size, _) = upload_verified(&srv, &api, sid, 0).await;
    age_rows(&srv, sid, 40).await;
    // As after an expiry whose delete did not go through: the row is
    // marked, the object is still there.
    sqlx::query("UPDATE segments SET video_expired_at = now() WHERE session_id = $1")
        .bind(sid.0)
        .execute(&srv.state.db)
        .await
        .unwrap();
    age_bucket(&srv, 40 * DAY).await;
    // No retention window is needed for this: the row already says the
    // file is expired.
    let stats = enforce(&srv, &policy()).await;
    assert_eq!(stats.removed_objects(Reason::ExpiredVideo), 1);
    assert_eq!(stats.removed["expired_video"].bytes, size);
    assert_eq!(
        bucket(&srv).await,
        vec![verified_events_key(sid, 0, &upload_id)]
    );
}

// ---- one run at a time ---------------------------------------------------------------

#[tokio::test]
async fn two_instances_never_run_at_once_and_never_twice_per_interval() {
    let Some(srv) = server().await else { return };
    let ghost = SessionId(Uuid::new_v4());
    put(&srv, &segment_key(ghost, 0), b"orphan").await;
    age_bucket(&srv, ANCIENT).await;
    let db = &srv.state.db;
    let runs = "SELECT count(*) FROM storage_runs";

    // Another instance is in the middle of a run: it holds the job lock.
    let mut other = db.acquire().await.unwrap();
    let got: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
        .bind(lifecycle::LOCK_KEY)
        .fetch_one(&mut *other)
        .await
        .unwrap();
    assert!(got);
    let outcome = lifecycle::run_now(&srv.state, Mode::Enforce, &policy())
        .await
        .unwrap();
    assert_eq!(outcome, RunOutcome::Busy);
    assert!(exists(&srv, &segment_key(ghost, 0)).await);
    let n: i64 = sqlx::query_scalar(runs).fetch_one(db).await.unwrap();
    assert_eq!(n, 0);
    let released: bool = sqlx::query_scalar("SELECT pg_advisory_unlock($1)")
        .bind(lifecycle::LOCK_KEY)
        .fetch_one(&mut *other)
        .await
        .unwrap();
    assert!(released);
    drop(other);

    // Two instances (two states on the same database and bucket) find
    // the job due at the same moment, several times over.
    let second = AppState::new(
        (*srv.state.config).clone(),
        db.clone(),
        srv.state.prober.clone(),
    );
    let p = policy();
    let (a, b) = tokio::join!(
        lifecycle::run_if_due(&srv.state, Mode::Enforce, &p, HOUR),
        lifecycle::run_if_due(&second, Mode::Enforce, &p, HOUR),
    );
    let outcomes = [a.unwrap(), b.unwrap()];
    let ran: Vec<_> = outcomes
        .iter()
        .filter(|o| matches!(o, RunOutcome::Ran(_)))
        .collect();
    assert_eq!(ran.len(), 1, "{outcomes:?}");
    assert!(outcomes
        .iter()
        .any(|o| matches!(o, RunOutcome::Busy | RunOutcome::NotDue)));
    let n: i64 = sqlx::query_scalar(runs).fetch_one(db).await.unwrap();
    assert_eq!(n, 1);
    assert!(!exists(&srv, &segment_key(ghost, 0)).await);
    assert_eq!(audit_count(&srv).await, 1);

    // Within the interval neither instance runs again.
    for state in [&srv.state, &second] {
        let outcome = lifecycle::run_if_due(state, Mode::Enforce, &p, HOUR)
            .await
            .unwrap();
        assert_eq!(outcome, RunOutcome::NotDue);
    }
    let n: i64 = sqlx::query_scalar(runs).fetch_one(db).await.unwrap();
    assert_eq!(n, 1);

    // Once the interval has passed, exactly one of them does.
    sqlx::query("UPDATE storage_runs SET started_at = started_at - interval '2 hours'")
        .execute(db)
        .await
        .unwrap();
    let (a, b) = tokio::join!(
        lifecycle::run_if_due(&second, Mode::Enforce, &p, HOUR),
        lifecycle::run_if_due(&srv.state, Mode::Enforce, &p, HOUR),
    );
    let ran = [a.unwrap(), b.unwrap()]
        .iter()
        .filter(|o| matches!(o, RunOutcome::Ran(_)))
        .count();
    assert_eq!(ran, 1);
    let n: i64 = sqlx::query_scalar(runs).fetch_one(db).await.unwrap();
    assert_eq!(n, 2);
    // The lock is free again after every run.
    let held: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_locks l JOIN pg_database d ON d.oid = l.database
          WHERE l.locktype = 'advisory' AND d.datname = current_database()",
    )
    .fetch_one(db)
    .await
    .unwrap();
    assert_eq!(held, 0);
}

#[tokio::test]
async fn the_job_is_off_when_configured_off_and_dry_by_default() {
    // The test harness turns the periodic job off.
    let Some(srv) = server().await else { return };
    put(&srv, &segment_key(SessionId(Uuid::new_v4()), 0), b"orphan").await;
    age_bucket(&srv, ANCIENT).await;
    assert_eq!(srv.state.config.storage.mode, StorageJobMode::Off);
    assert_eq!(
        lifecycle::run_due(&srv.state).await.unwrap(),
        RunOutcome::Off
    );
    assert_eq!(bucket(&srv).await.len(), 1);

    // A server with the default storage settings only looks.
    assert_eq!(StorageConfig::default().mode, StorageJobMode::DryRun);
    let mut config = (*srv.state.config).clone();
    config.storage = StorageConfig::default();
    let default = AppState::new(config, srv.state.db.clone(), srv.state.prober.clone());
    let RunOutcome::Ran(report) = lifecycle::run_due(&default).await.unwrap() else {
        panic!("the job did not run");
    };
    assert_eq!(report.mode, Mode::DryRun);
    assert_eq!(report.stats.eligible_objects(Reason::OrphanUpload), 1);
    assert_eq!(report.stats.removed_total(), 0);
    assert_eq!(bucket(&srv).await.len(), 1);
}

#[tokio::test]
async fn a_run_removes_at_most_its_cap() {
    let Some(srv) = server().await else { return };
    let ghost = SessionId(Uuid::new_v4());
    for index in 0..5 {
        put(&srv, &segment_key(ghost, index), b"orphan").await;
    }
    age_bucket(&srv, ANCIENT).await;
    let capped = Policy {
        max_deletes: 2,
        ..policy()
    };
    let stats = enforce(&srv, &capped).await;
    assert_eq!(stats.removed_total(), 2);
    assert!(stats.limit_reached);
    assert_eq!(bucket(&srv).await.len(), 3);
    let stats = enforce(&srv, &capped).await;
    assert_eq!(stats.removed_total(), 2);
    assert_eq!(bucket(&srv).await.len(), 1);
    let stats = enforce(&srv, &capped).await;
    assert_eq!(stats.removed_total(), 1);
    assert!(!stats.limit_reached);
    assert!(bucket(&srv).await.is_empty());
}

// ---- duplicate bytes -------------------------------------------------------

#[tokio::test]
async fn an_identical_reupload_stores_nothing_twice() {
    let Some(srv) = server().await else { return };
    let (_, api) = device(&srv, "a").await;
    let sid = session(&api).await;
    let (data, info) = segment(sid, 0, 2, 2000);
    let events = events_jsonl();
    let path = format!("/v1/sessions/{sid}/segments/0/uploads");

    // Asking twice before anything is uploaded resumes the one upload.
    let (_, first) = api.post(&path, start_body(&info, &events, 5 * MIB)).await;
    let (_, second) = api.post(&path, start_body(&info, &events, 5 * MIB)).await;
    assert_eq!(first["upload_id"], second["upload_id"]);
    assert_eq!(uploads_in_progress(&srv).await.len(), 1);

    let (upload_id, parts) = upload_all(&first, &data, &events).await;
    let (st, _) = api
        .post(
            &format!("/v1/sessions/{sid}/segments/0/complete"),
            json!({"upload_id": upload_id, "parts": parts}),
        )
        .await;
    assert_eq!(st, 202);
    assert!(uploads_in_progress(&srv).await.is_empty());

    // Uploaded, not verified yet: the same file again is refused work.
    let stored = bucket(&srv).await;
    assert_eq!(stored, vec![events_key(sid, 0), segment_key(sid, 0)]);
    let (st, again) = api.post(&path, start_body(&info, &events, 5 * MIB)).await;
    assert_eq!(st, 200);
    assert_eq!(again["already_uploaded"], true);
    assert_eq!(again["video_parts"].as_array().unwrap().len(), 0);
    assert_eq!(bucket(&srv).await, stored);
    assert!(uploads_in_progress(&srv).await.is_empty());

    // Verified: one copy of each file, the originals are gone.
    assert!(jobs::run_one(&srv.state).await.unwrap());
    let stored = bucket(&srv).await;
    assert_eq!(
        stored,
        vec![
            verified_events_key(sid, 0, &upload_id),
            verified_segment_key(sid, 0, &upload_id)
        ]
    );
    assert!(stored[0].contains(&upload_tag(&upload_id)));
    for _ in 0..3 {
        let (st, again) = api.post(&path, start_body(&info, &events, 5 * MIB)).await;
        assert_eq!(st, 200);
        assert_eq!(again["already_uploaded"], true);
        assert_eq!(again["events_url"], "");
    }
    assert_eq!(bucket(&srv).await, stored);
    assert!(uploads_in_progress(&srv).await.is_empty());
    // Accounting counts the bytes once.
    let (_, usage) = Api::viewer(&srv).get("/v1/storage").await;
    assert_eq!(usage["stored"]["video_bytes"], data.len());
    assert_eq!(usage["stored"]["events_bytes"], events.len());
    // And the job agrees with the listing: nothing to reclaim.
    let stats = run(&srv, Mode::DryRun, &policy()).await;
    assert_eq!(stats.verified_video.bytes, data.len() as u64);
    assert_eq!(stats.verified_events.bytes, events.len() as u64);
    assert_eq!(stats.uploads.objects, 0);
    assert_eq!(stats.eligible_total(), 0);
}

// ---- accounting ---------------------------------------------------------------

async fn metrics(srv: &TestServer) -> String {
    srv.state.usage_cache.invalidate();
    let resp = Api::viewer(srv).get_raw("/metrics").await;
    assert_eq!(resp.status(), 200);
    resp.text().await.unwrap()
}

fn metric(text: &str, series: &str) -> f64 {
    text.lines()
        .find_map(|l| l.strip_prefix(series)?.strip_prefix(' ')?.parse().ok())
        .unwrap_or_else(|| panic!("no series {series} in:\n{text}"))
}

#[tokio::test]
async fn stored_bytes_are_accounted_per_session_and_device() {
    let Some(srv) = TestServer::start_with(TestOptions {
        verify_workers: 0,
        storage: StorageConfig {
            mode: StorageJobMode::Off,
            price_per_gb_month: Some(0.02),
            ..StorageConfig::default()
        },
        ..Default::default()
    })
    .await
    else {
        return;
    };
    let viewer = Api::viewer(&srv);
    let (dev_a, api_a) = device(&srv, "a").await;
    let (dev_b, api_b) = device(&srv, "b").await;
    let (dev_c, _) = device(&srv, "c").await;
    let a1 = session(&api_a).await;
    let a2 = session(&api_a).await;
    let b1 = session(&api_b).await;

    // Nothing stored yet.
    let (st, usage) = viewer.get("/v1/storage").await;
    assert_eq!(st, 200, "{usage}");
    assert_eq!(usage["stored"]["total_bytes"], 0);
    assert_eq!(usage["cost"]["estimated_monthly"], 0.0);
    assert!(usage["last_run"].is_null());

    let (_, size, events_size) = upload_verified(&srv, &api_a, a1, 0).await;
    upload_verified(&srv, &api_a, a1, 1).await;
    upload_verified(&srv, &api_a, a2, 0).await;
    upload_verified(&srv, &api_b, b1, 0).await;
    // Not verified: a failed segment, an upload awaiting verification
    // and a tombstone count for nothing.
    upload_failed(&srv, &api_b, b1, 1).await;
    let (data, info) = segment(b1, 2, 2, 2000);
    api_b.upload(&data, &info, &events_jsonl()).await;
    assert_eq!(api_b.tombstone(b1, 3, 1).await, 204);
    let each = size + events_size;

    let (_, usage) = viewer.get("/v1/storage").await;
    assert_eq!(usage["stored"]["video_bytes"], 4 * size);
    assert_eq!(usage["stored"]["events_bytes"], 4 * events_size);
    assert_eq!(usage["stored"]["derived_bytes"], 0);
    assert_eq!(usage["stored"]["total_bytes"], 4 * each);
    assert_eq!(usage["stored"]["segments"], 4);
    assert_eq!(usage["cost"]["price_per_gb_month"], 0.02);
    assert_eq!(usage["cost"]["bytes_per_gb"], 1e9);
    let want = (4 * each) as f64 / 1e9 * 0.02;
    let got = usage["cost"]["estimated_monthly"].as_f64().unwrap();
    assert!((got - want).abs() < 1e-12, "{got} != {want}");
    assert_eq!(usage["job"]["mode"], "off");
    assert!(usage["job"]["retention_video_days"].is_null());
    assert!(usage["job"]["retention_events_days"].is_null());

    // The per-session counters are exactly what the segment rows add up to.
    let (counted, summed): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT sum(stored_video_bytes + stored_events_bytes) FROM sessions)::BIGINT,
                (SELECT sum(size_bytes + events_size) FROM segments
                  WHERE state = 'verified')::BIGINT",
    )
    .fetch_one(&srv.state.db)
    .await
    .unwrap();
    assert_eq!(counted, summed);
    assert_eq!(counted as u64, 4 * each);

    // Per device, every device listed, by id.
    let (st, page) = viewer.get("/v1/storage/devices").await;
    assert_eq!(st, 200, "{page}");
    let devices = page["devices"].as_array().unwrap();
    assert_eq!(devices.len(), 3);
    let of = |id: Uuid| -> &Value {
        devices
            .iter()
            .find(|d| d["device_id"] == id.to_string())
            .unwrap()
    };
    assert_eq!(of(dev_a)["total_bytes"], 3 * each);
    assert_eq!(of(dev_a)["video_bytes"], 3 * size);
    assert_eq!(of(dev_a)["events_bytes"], 3 * events_size);
    assert_eq!(of(dev_a)["segments"], 3);
    assert_eq!(of(dev_a)["sessions"], 2);
    assert_eq!(of(dev_b)["total_bytes"], each);
    assert_eq!(of(dev_b)["segments"], 1);
    assert_eq!(of(dev_c)["total_bytes"], 0);
    assert_eq!(of(dev_c)["sessions"], 0);
    // Paged by id.
    let (_, first) = viewer.get("/v1/storage/devices?limit=2").await;
    assert_eq!(first["devices"].as_array().unwrap().len(), 2);
    let after = first["next_after"].as_str().unwrap();
    let (_, rest) = viewer
        .get(&format!("/v1/storage/devices?limit=2&after={after}"))
        .await;
    assert_eq!(rest["devices"].as_array().unwrap().len(), 1);
    assert!(rest["next_after"].is_null());
    let (st, _) = viewer.get("/v1/storage/devices?limit=0").await;
    assert_eq!(st, 400);

    // Per session.
    let (st, page) = viewer
        .get(&format!("/v1/storage/sessions?device_id={dev_a}"))
        .await;
    assert_eq!(st, 200, "{page}");
    let sessions = page["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 2);
    let of = |id: SessionId| -> &Value {
        sessions
            .iter()
            .find(|s| s["session_id"] == id.to_string())
            .unwrap()
    };
    assert_eq!(of(a1)["total_bytes"], 2 * each);
    assert_eq!(of(a1)["segments"], 2);
    assert_eq!(of(a2)["video_bytes"], size);
    assert_eq!(of(a2)["events_bytes"], events_size);
    let (_, all) = viewer.get("/v1/storage/sessions").await;
    assert_eq!(all["sessions"].as_array().unwrap().len(), 3);

    // A device token does not open these routes.
    let (st, _) = api_a.get("/v1/storage").await;
    assert_eq!(st, 401);
    let (st, _) = api_a.get("/v1/storage/audit").await;
    assert_eq!(st, 401);

    // The same numbers in /metrics.
    let text = metrics(&srv).await;
    assert_eq!(
        metric(&text, "segcap_storage_stored_bytes{kind=\"video\"}"),
        (4 * size) as f64
    );
    assert_eq!(
        metric(&text, "segcap_storage_stored_bytes{kind=\"events\"}"),
        (4 * events_size) as f64
    );
    assert_eq!(
        metric(&text, "segcap_storage_stored_bytes{kind=\"derived\"}"),
        0.0
    );
    assert_eq!(metric(&text, "segcap_storage_stored_segments"), 4.0);
    assert_eq!(
        metric(
            &text,
            &format!("segcap_storage_device_stored_bytes{{device_id=\"{dev_a}\"}}")
        ),
        (3 * each) as f64
    );
    assert_eq!(
        metric(
            &text,
            "segcap_storage_device_stored_bytes{device_id=\"other\"}"
        ),
        0.0
    );
    assert_eq!(metric(&text, "segcap_storage_price_per_gb_month"), 0.02);
    let cost = metric(&text, "segcap_storage_estimated_monthly_cost");
    assert!((cost - want).abs() < 1e-6, "{cost}");
    assert_eq!(metric(&text, "segcap_storage_job_mode{mode=\"off\"}"), 1.0);
    assert_eq!(
        metric(&text, "segcap_storage_last_run_timestamp_seconds"),
        0.0
    );

    // After a run, the bucket as it was listed is reported too.
    let stats = run(&srv, Mode::DryRun, &policy()).await;
    let text = metrics(&srv).await;
    assert_eq!(
        metric(
            &text,
            "segcap_storage_bucket_bytes{class=\"verified_video\"}"
        ),
        (4 * size) as f64
    );
    assert_eq!(
        metric(&text, "segcap_storage_bucket_objects{class=\"uploads\"}"),
        stats.uploads.objects as f64
    );
    // The failed and the unverified segment each left two files there.
    assert_eq!(stats.uploads.objects, 4);
    assert!(metric(&text, "segcap_storage_last_run_timestamp_seconds") > 0.0);
    assert_eq!(metric(&text, "segcap_storage_missing_objects"), 0.0);
    let (_, usage) = viewer.get("/v1/storage").await;
    assert_eq!(usage["last_run"]["mode"], "dry_run");
    assert_eq!(usage["last_run"]["stats"]["verified_video"]["objects"], 4);
}

#[tokio::test]
async fn device_series_in_metrics_are_bounded() {
    let Some(srv) = server().await else { return };
    let db = &srv.state.db;
    // 25 devices with one session each, device n storing n MB.
    for n in 1..=25i64 {
        // Straight into the table: enrollment is rate limited.
        let dev = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO devices (id, name, os_version, token_hash) VALUES ($1, 'd', 'os', $2)",
        )
        .bind(dev)
        .bind(dev.as_bytes().to_vec())
        .execute(db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO sessions (id, device_id, meta, started_at, width, height, fps,
                                   video_codec, encoder_name, hardware_encoder,
                                   segment_target_hns, stored_video_bytes, stored_segments)
             VALUES ($1, $2, '{}', now(), 1, 1, 1, 'h264', 'x', false, 1, $3, 1)",
        )
        .bind(Uuid::new_v4())
        .bind(dev)
        .bind(n * 1_000_000)
        .execute(db)
        .await
        .unwrap();
    }
    let text = metrics(&srv).await;
    let series: Vec<&str> = text
        .lines()
        .filter(|l| l.starts_with("segcap_storage_device_stored_bytes{"))
        .collect();
    assert_eq!(series.len(), 11, "{series:?}");
    let sum: f64 = series
        .iter()
        .map(|l| l.rsplit(' ').next().unwrap().parse::<f64>().unwrap())
        .sum();
    assert_eq!(sum, (1..=25).sum::<i64>() as f64 * 1e6);
    // The ten largest have their own series; the other fifteen are one.
    assert_eq!(
        metric(
            &text,
            "segcap_storage_device_stored_bytes{device_id=\"other\"}"
        ),
        (1..=15).sum::<i64>() as f64 * 1e6
    );
    // Reasons are a fixed set of labels, present before anything ran.
    let reasons = text
        .lines()
        .filter(|l| l.starts_with("segcap_storage_reclaimable_bytes{"))
        .count();
    assert_eq!(reasons, Reason::ALL.len());
}

#[tokio::test]
async fn the_audit_trail_is_readable_and_paged() {
    let Some(srv) = server().await else { return };
    let ghost = SessionId(Uuid::new_v4());
    for index in 0..3 {
        put(&srv, &segment_key(ghost, index), b"orphan").await;
    }
    age_bucket(&srv, ANCIENT).await;
    enforce(&srv, &policy()).await;
    let viewer = Api::viewer(&srv);
    let (st, page) = viewer.get("/v1/storage/audit?limit=2").await;
    assert_eq!(st, 200, "{page}");
    let entries = page["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 2);
    let e = &entries[0];
    assert_eq!(e["action"], "delete");
    assert_eq!(e["reason"], "orphan_upload");
    assert_eq!(e["object_key"], segment_key(ghost, 2));
    assert_eq!(e["bytes"], 6);
    assert_eq!(e["dry_run"], false);
    assert!(e["completed_at"].is_string());
    assert_eq!(e["session_id"], ghost.to_string());
    let before = page["next_before"].as_i64().unwrap();
    let (_, rest) = viewer
        .get(&format!("/v1/storage/audit?before={before}"))
        .await;
    assert_eq!(rest["entries"].as_array().unwrap().len(), 1);
    assert!(rest["next_before"].is_null());
    let (_, none) = viewer
        .get(&format!("/v1/storage/audit?session_id={}", Uuid::new_v4()))
        .await;
    assert!(none["entries"].as_array().unwrap().is_empty());
}
