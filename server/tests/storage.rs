//! The storage job: every deletion path, and the properties that keep it
//! from deleting what is still needed. Also storage accounting and the
//! check that an identical re-upload stores nothing twice.

mod common;

use common::*;
use segcap_core::model::SessionId;
use segcap_server::config::{AdoptBucket, MarkerState, StorageConfig, StorageJobMode};
use segcap_server::jobs;
use segcap_server::lifecycle::{
    self, Marker, Mode, Policy, Reason, Refusal, RunOutcome, RunStats, MARKER_KEY,
};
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

/// A server whose bucket is not bound to its database yet: no marker.
async fn unbound_server() -> Option<TestServer> {
    // No background workers and no periodic storage job: each test runs
    // verification and the job itself.
    TestServer::start_with(TestOptions {
        verify_workers: 0,
        ..Default::default()
    })
    .await
}

/// A server whose (still empty) bucket carries the marker of its
/// database, as after the first enforcing run of a new deployment.
async fn server() -> Option<TestServer> {
    let srv = unbound_server().await?;
    let id = deployment_id(&srv).await;
    lifecycle::adopt_bucket(&srv.state, id).await.unwrap();
    Some(srv)
}

async fn deployment_id(srv: &TestServer) -> Uuid {
    lifecycle::deployment(&srv.state.db).await.unwrap().id
}

/// Thresholds as an operator would set them, except that the circuit
/// breaker is wide open and objects under `verified/` without a row get
/// the same age threshold as other orphans: most tests here put a
/// handful of objects in a bucket, where one orphan is a large share.
/// The tests of the breaker and of the longer threshold use
/// [`guarded_policy`]. No retention.
fn policy() -> Policy {
    Policy {
        orphan_copy_min_age: DAY,
        max_orphan_copies: u64::MAX,
        max_orphan_copy_percent: 100,
        ..guarded_policy()
    }
}

/// The thresholds of [`policy`] with the defaults of the settings that
/// guard recordings whose rows are missing.
fn guarded_policy() -> Policy {
    let d = StorageConfig::default();
    Policy {
        orphan_copy_min_age: d.orphan_copy_min_age,
        max_orphan_copies: d.max_orphan_copies,
        max_orphan_copy_percent: d.max_orphan_copy_percent,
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

/// Make the rows of a session's segments look `days` old: last change,
/// verdict, and the moment the watermark passed them.
async fn age_rows(srv: &TestServer, sid: SessionId, days: i32) {
    sqlx::query(
        "UPDATE segments
            SET updated_at = now() - make_interval(days => $2),
                verified_at = CASE WHEN verified_at IS NOT NULL
                                   THEN now() - make_interval(days => $2) END,
                offered_at = CASE WHEN offered_at IS NOT NULL
                                  THEN now() - make_interval(days => $2) END
          WHERE session_id = $1",
    )
    .bind(sid.0)
    .bind(days)
    .execute(&srv.state.db)
    .await
    .unwrap();
    // The session's watermark passed them then, too: it has not moved
    // since.
    sqlx::query(
        "UPDATE sessions SET watermark_at = now() - make_interval(days => $2)
          WHERE id = $1 AND watermark_at IS NOT NULL",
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
    // 0 was verified, and passed by the watermark, 40 days ago; 1, 10
    // days ago. 3 was verified 40 days ago and has been offered to nobody.
    age_rows(&srv, sid, 40).await;
    sqlx::query(
        "UPDATE segments SET verified_at = now() - interval '10 days',
                             offered_at = now() - interval '10 days'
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

    let offered: Vec<bool> = sqlx::query_scalar(
        "SELECT offered_at IS NOT NULL FROM segments WHERE session_id = $1 ORDER BY idx",
    )
    .bind(sid.0)
    .fetch_all(&srv.state.db)
    .await
    .unwrap();
    assert_eq!(offered, [true, true, false]);

    // Video is kept 30 days after it was offered; events have no window.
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
    // The playlist lists the same media segments at the same places,
    // those of the deleted file as gaps: nothing points at it any more.
    let playlist = viewer.playlist(sid).await;
    assert_ne!(playlist, playlist_before);
    assert!(playlist_before.contains("segments/0/media"));
    assert!(!playlist.contains("segments/0/media"));
    assert!(playlist.contains("#EXT-X-GAP\n"));
    assert!(playlist.contains("\nexpired-000000-0.mp4\n"));
    assert!(playlist.contains("segments/1/media"));
    let entries = |text: &str| -> Vec<String> {
        text.lines()
            .filter(|l| l.starts_with("#EXTINF"))
            .map(str::to_owned)
            .collect()
    };
    assert_eq!(entries(&playlist), entries(&playlist_before));
    // The watermark has not moved.
    let (_, wm) = viewer.get(&format!("/v1/sessions/{sid}/watermark")).await;
    assert_eq!(wm["final_through"], 2, "{wm}");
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

    // The hole closes. Segment 3 was verified 40 days ago, but only now
    // is it offered to consumers of the feed, and only now may the
    // recorder prune its own copy: the window starts here. Expiring it
    // in this run would delete the last copy of a recording nobody had
    // the chance to fetch.
    upload_verified(&srv, &api, sid, 2).await;
    let (_, wm) = viewer.get(&format!("/v1/sessions/{sid}/watermark")).await;
    assert_eq!(wm["final_through"], 4, "{wm}");
    let stats = run(&srv, Mode::DryRun, &both).await;
    assert_eq!(stats.eligible_total(), 0, "{stats:?}");
    let stats = enforce(&srv, &both).await;
    assert_eq!(stats.removed_total(), 0, "{stats:?}");
    assert!(exists(&srv, &verified_segment_key(sid, 3, &u3)).await);
    assert!(exists(&srv, &verified_events_key(sid, 3, &u3)).await);
    let ok = viewer
        .get_raw(&format!("/v1/sessions/{sid}/segments/3/media"))
        .await;
    assert_eq!(ok.status(), 302);

    // One day short of the video window since the offer: still there.
    let offered = |days: i32| {
        sqlx::query(
            "UPDATE segments SET offered_at = now() - make_interval(days => $2)
              WHERE session_id = $1 AND idx = 3",
        )
        .bind(sid.0)
        .bind(days)
        .execute(&srv.state.db)
    };
    offered(29).await.unwrap();
    assert_eq!(enforce(&srv, &both).await.removed_total(), 0);
    assert!(exists(&srv, &verified_segment_key(sid, 3, &u3)).await);

    // Past the video window, not yet past the events window.
    offered(31).await.unwrap();
    let stats = enforce(&srv, &both).await;
    assert_eq!(stats.removed_objects(Reason::ExpiredVideo), 1, "{stats:?}");
    assert_eq!(stats.removed_total(), 1);
    assert!(!exists(&srv, &verified_segment_key(sid, 3, &u3)).await);
    assert!(exists(&srv, &verified_events_key(sid, 3, &u3)).await);
    offered(36).await.unwrap();
    let stats = enforce(&srv, &both).await;
    assert_eq!(stats.removed_objects(Reason::ExpiredEvents), 1, "{stats:?}");
    assert_eq!(stats.removed_total(), 1);
}

#[tokio::test]
async fn a_segment_offered_before_the_offer_time_was_recorded_counts_from_the_migration() {
    let Some(srv) = server().await else { return };
    let (_, api) = device(&srv, "a").await;
    let sid = session(&api).await;
    let (u0, _, _) = upload_verified(&srv, &api, sid, 0).await;
    // As a database that was migrated with this segment already inside
    // the watermark: verified long ago, no offer time on record.
    age_rows(&srv, sid, 400).await;
    sqlx::query("UPDATE segments SET offered_at = NULL WHERE session_id = $1")
        .bind(sid.0)
        .execute(&srv.state.db)
        .await
        .unwrap();
    age_bucket(&srv, ANCIENT).await;
    let both = with_retention();
    let key = verified_segment_key(sid, 0, &u0);

    // The migration ran just now. Nobody could know, before it, that a
    // window was running, so the window starts at the migration.
    let stats = enforce(&srv, &both).await;
    assert_eq!(stats.eligible_total(), 0, "{stats:?}");
    assert!(exists(&srv, &key).await);

    let migrated = |days: i32| {
        sqlx::query("UPDATE storage_deployment SET created_at = now() - make_interval(days => $1)")
            .bind(days)
            .execute(&srv.state.db)
    };
    migrated(29).await.unwrap();
    assert_eq!(enforce(&srv, &both).await.removed_total(), 0);
    assert!(exists(&srv, &key).await);

    migrated(31).await.unwrap();
    let stats = enforce(&srv, &both).await;
    assert_eq!(stats.removed_objects(Reason::ExpiredVideo), 1, "{stats:?}");
    assert!(!exists(&srv, &key).await);
}

#[tokio::test]
async fn a_segment_without_an_offer_time_never_counts_from_before_its_sessions_watermark() {
    let Some(srv) = server().await else { return };
    let (_, api) = device(&srv, "a").await;
    let sid = session(&api).await;
    let (u0, _, _) = upload_verified(&srv, &api, sid, 0).await;
    // As after a rollback: a process of the previous version moved the
    // watermark over this segment and recorded no offer time. The
    // migration ran long ago, the verdict is old, the object is old.
    age_rows(&srv, sid, 400).await;
    sqlx::query("UPDATE segments SET offered_at = NULL WHERE session_id = $1")
        .bind(sid.0)
        .execute(&srv.state.db)
        .await
        .unwrap();
    sqlx::query("UPDATE storage_deployment SET created_at = now() - interval '400 days'")
        .execute(&srv.state.db)
        .await
        .unwrap();
    age_bucket(&srv, ANCIENT).await;
    let both = with_retention();
    let key = verified_segment_key(sid, 0, &u0);
    let watermark_moved = |days: i32| {
        sqlx::query(
            "UPDATE sessions SET watermark_at = now() - make_interval(days => $2) WHERE id = $1",
        )
        .bind(sid.0)
        .bind(days)
        .execute(&srv.state.db)
    };

    // The session's watermark moved 29 days ago. The segment was
    // offered then at the earliest, whatever the migration time says:
    // the 30 day window is still running.
    watermark_moved(29).await.unwrap();
    let stats = enforce(&srv, &both).await;
    assert_eq!(stats.eligible_total(), 0, "{stats:?}");
    assert!(exists(&srv, &key).await);

    // A dry run, which is the select alone, agrees.
    let dry = report(&srv, Mode::DryRun, &both).await;
    assert_eq!(dry.stats.eligible_total(), 0, "{:?}", dry.stats);

    watermark_moved(31).await.unwrap();
    let stats = enforce(&srv, &both).await;
    assert_eq!(stats.removed_objects(Reason::ExpiredVideo), 1, "{stats:?}");
    assert!(!exists(&srv, &key).await);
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

// ---- the bucket belongs to one database -------------------------------------------

async fn marker(srv: &TestServer) -> Option<Marker> {
    let bytes = srv.state.storage.get_bytes(MARKER_KEY).await.unwrap()?;
    Some(serde_json::from_slice(&bytes).unwrap())
}

/// Run and return the report whatever mode the run ended up in.
async fn report(srv: &TestServer, mode: Mode, policy: &Policy) -> lifecycle::RunReport {
    match lifecycle::run_now(&srv.state, mode, policy).await.unwrap() {
        RunOutcome::Ran(report) => *report,
        other => panic!("the job did not run: {other:?}"),
    }
}

/// (reason, object key, dry_run) of the `refused` audit rows.
async fn refusals(srv: &TestServer) -> Vec<(String, String, bool)> {
    sqlx::query_as(
        "SELECT reason, object_key, dry_run FROM storage_audit
          WHERE action = 'refused' ORDER BY id",
    )
    .fetch_all(&srv.state.db)
    .await
    .unwrap()
}

/// The state of `srv` with other storage settings, as another instance
/// would run with them.
fn with_storage(srv: &TestServer, storage: StorageConfig) -> AppState {
    let mut config = (*srv.state.config).clone();
    config.storage = storage;
    AppState::new(config, srv.state.db.clone(), srv.state.prober.clone())
}

#[tokio::test]
async fn an_empty_bucket_is_bound_by_the_first_enforcing_run() {
    let Some(srv) = unbound_server().await else {
        return;
    };
    let id = deployment_id(&srv).await;
    // A dry run looks and writes nothing.
    let dry = run(&srv, Mode::DryRun, &guarded_policy()).await;
    assert_eq!(dry.binding, "unmarked_empty");
    assert_eq!(marker(&srv).await, None);

    let stats = enforce(&srv, &guarded_policy()).await;
    assert_eq!(stats.binding, "bound");
    assert!(stats.refusals.is_empty());
    assert_eq!(
        marker(&srv).await,
        Some(Marker {
            deployment_id: id,
            enforce_seq: 1
        })
    );
    // Every enforcing run counts itself in the database and in the marker.
    enforce(&srv, &guarded_policy()).await;
    assert_eq!(marker(&srv).await.unwrap().enforce_seq, 2);
    assert_eq!(
        lifecycle::deployment(&srv.state.db)
            .await
            .unwrap()
            .enforce_seq,
        2
    );
    assert_eq!(
        run(&srv, Mode::DryRun, &guarded_policy()).await.binding,
        "bound"
    );
    assert_eq!(marker(&srv).await.unwrap().enforce_seq, 2);
    // The marker is not an object of either key space: never judged.
    assert!(bucket(&srv).await.is_empty());
    let (_, summary) = Api::viewer(&srv).get("/v1/storage").await;
    assert_eq!(summary["deployment_id"], id.to_string());
    assert_eq!(summary["last_run"]["stats"]["binding"], "bound");
}

#[tokio::test]
async fn a_bucket_with_objects_and_no_marker_is_never_deleted_from() {
    let Some(srv) = unbound_server().await else {
        return;
    };
    // Recordings of another deployment that uses the same bucket, or of
    // this one before its database was replaced: no row knows them.
    let other = SessionId(Uuid::new_v4());
    let keys = [
        segment_key(other, 0),
        verified_events_key(other, 0, "u"),
        verified_segment_key(other, 0, "u"),
    ];
    for key in &keys {
        put(&srv, key, b"a recording").await;
    }
    age_bucket(&srv, ANCIENT).await;

    // Even with the breaker wide open and the short age threshold.
    let r = report(&srv, Mode::Enforce, &policy()).await;
    assert_eq!(r.mode, Mode::DryRun, "refused to enforce");
    assert!(r.stats.refused_by(Refusal::MarkerAbsent), "{:?}", r.stats);
    assert_eq!(r.stats.binding, "marker_absent");
    assert_eq!(r.stats.removed_total(), 0);
    // It still reports what it sees, as any dry run.
    assert_eq!(r.stats.eligible_total(), 3);
    assert_eq!(bucket(&srv).await, keys);
    assert_eq!(marker(&srv).await, None);
    assert_eq!(
        refusals(&srv).await,
        vec![("marker_absent".into(), MARKER_KEY.into(), false)]
    );
    let stored_mode: String =
        sqlx::query_scalar("SELECT mode FROM storage_runs ORDER BY id DESC LIMIT 1")
            .fetch_one(&srv.state.db)
            .await
            .unwrap();
    assert_eq!(stored_mode, "dry_run");
    let text = metrics(&srv).await;
    assert_eq!(
        metric(
            &text,
            "segcap_storage_last_run_refused{cause=\"marker_absent\"}"
        ),
        1.0
    );
    assert_eq!(
        metric(
            &text,
            "segcap_storage_last_run_refused{cause=\"orphan_share\"}"
        ),
        0.0
    );
    let causes = text
        .lines()
        .filter(|l| l.starts_with("segcap_storage_last_run_refused{"))
        .count();
    assert_eq!(causes, Refusal::ALL.len());

    // Every run refuses again, and says so again.
    report(&srv, Mode::Enforce, &policy()).await;
    assert_eq!(refusals(&srv).await.len(), 2);
    assert_eq!(bucket(&srv).await, keys);

    // The operator confirms the bucket is this database's. Naming another
    // database's id confirms nothing.
    let id = deployment_id(&srv).await;
    let enforce_cfg = |adopt| StorageConfig {
        mode: StorageJobMode::Enforce,
        adopt_bucket: Some(AdoptBucket {
            deployment_id: adopt,
            replacing: MarkerState::Absent,
        }),
        orphan_copy_min_age: DAY,
        max_orphan_copies: 1000,
        max_orphan_copy_percent: 100,
        ..StorageConfig::default()
    };
    // (`run_due` keeps the interval: forget the runs above.)
    let forget_runs = || sqlx::query("DELETE FROM storage_runs").execute(&srv.state.db);
    forget_runs().await.unwrap();
    let wrong = with_storage(&srv, enforce_cfg(Uuid::new_v4()));
    let RunOutcome::Ran(r) = lifecycle::run_due(&wrong).await.unwrap() else {
        panic!("the job did not run");
    };
    assert_eq!(r.mode, Mode::DryRun);
    assert!(r.stats.refused_by(Refusal::AdoptMismatch), "{:?}", r.stats);
    assert_eq!(bucket(&srv).await, keys);
    assert_eq!(marker(&srv).await, None);
    assert!(lifecycle::adopt_bucket(&srv.state, Uuid::new_v4())
        .await
        .is_err());

    forget_runs().await.unwrap();
    let right = with_storage(&srv, enforce_cfg(id));
    let RunOutcome::Ran(r) = lifecycle::run_due(&right).await.unwrap() else {
        panic!("the job did not run");
    };
    assert_eq!(r.mode, Mode::Enforce);
    assert_eq!(r.stats.binding, "bound");
    assert_eq!(r.stats.removed_total(), 3, "{:?}", r.stats);
    assert_eq!(marker(&srv).await.unwrap().deployment_id, id);
    assert!(bucket(&srv).await.is_empty());
}

#[tokio::test]
async fn a_bucket_marked_by_another_database_is_never_deleted_from() {
    let Some(srv) = server().await else { return };
    let (_, api) = device(&srv, "a").await;
    let sid = session(&api).await;
    upload_verified(&srv, &api, sid, 0).await;
    let ghost = SessionId(Uuid::new_v4());
    put(&srv, &segment_key(ghost, 0), b"orphan").await;
    age_bucket(&srv, ANCIENT).await;
    age_rows(&srv, sid, 400).await;
    let before = bucket(&srv).await;
    assert_eq!(before.len(), 3);

    // Another deployment took the bucket: its id is in the marker.
    let theirs = Marker {
        deployment_id: Uuid::new_v4(),
        enforce_seq: 7,
    };
    put(&srv, MARKER_KEY, &serde_json::to_vec(&theirs).unwrap()).await;
    for p in [policy(), with_retention()] {
        let r = report(&srv, Mode::Enforce, &p).await;
        assert_eq!(r.mode, Mode::DryRun);
        assert!(r.stats.refused_by(Refusal::MarkerMismatch), "{:?}", r.stats);
        assert_eq!(r.stats.removed_total(), 0);
    }
    assert_eq!(bucket(&srv).await, before);
    // The marker of the other deployment is left alone.
    assert_eq!(marker(&srv).await, Some(theirs));
    let expired: i64 =
        sqlx::query_scalar("SELECT count(*) FROM segments WHERE video_expired_at IS NOT NULL")
            .fetch_one(&srv.state.db)
            .await
            .unwrap();
    assert_eq!(expired, 0, "retention is refused like every other delete");

    // A marker nobody can read is no permission either.
    put(&srv, MARKER_KEY, b"not json").await;
    let r = report(&srv, Mode::Enforce, &policy()).await;
    assert!(
        r.stats.refused_by(Refusal::MarkerUnreadable),
        "{:?}",
        r.stats
    );
    assert_eq!(bucket(&srv).await, before);
}

/// An enforcing instance with `SEGCAP_STORAGE_ADOPT_BUCKET` set.
fn adopting(srv: &TestServer, deployment_id: Uuid, replacing: MarkerState) -> AppState {
    with_storage(
        srv,
        StorageConfig {
            mode: StorageJobMode::Enforce,
            adopt_bucket: Some(AdoptBucket {
                deployment_id,
                replacing,
            }),
            orphan_copy_min_age: DAY,
            max_orphan_copies: 1000,
            max_orphan_copy_percent: 100,
            ..StorageConfig::default()
        },
    )
}

/// One run of the periodic job of `state`, whatever the interval says.
async fn due_run(srv: &TestServer, state: &AppState) -> lifecycle::RunReport {
    sqlx::query("DELETE FROM storage_runs")
        .execute(&srv.state.db)
        .await
        .unwrap();
    match lifecycle::run_due(state).await.unwrap() {
        RunOutcome::Ran(report) => *report,
        other => panic!("the job did not run: {other:?}"),
    }
}

#[tokio::test]
async fn an_adoption_setting_left_in_place_adopts_only_once() {
    let Some(srv) = unbound_server().await else {
        return;
    };
    let (_, api) = device(&srv, "a").await;
    let sid = session(&api).await;
    let (upload_id, _, _) = upload_verified(&srv, &api, sid, 0).await;
    let id = deployment_id(&srv).await;
    let recording = vec![
        verified_events_key(sid, 0, &upload_id),
        verified_segment_key(sid, 0, &upload_id),
    ];
    assert_eq!(bucket(&srv).await, recording);

    // A refused run says what the marker is, which is what the setting
    // has to name.
    let r = report(&srv, Mode::Enforce, &policy()).await;
    assert!(r.stats.refused_by(Refusal::MarkerAbsent));
    assert_eq!(r.stats.marker, "none");
    let detail: String =
        sqlx::query_scalar("SELECT detail FROM storage_audit WHERE action = 'refused'")
            .fetch_one(&srv.state.db)
            .await
            .unwrap();
    assert!(detail.contains("the bucket's marker: none"), "{detail}");

    // Naming the right database but a marker the bucket does not carry
    // adopts nothing.
    let elsewhere = MarkerState::Marker {
        deployment_id: Uuid::new_v4(),
        enforce_seq: 7,
    };
    let r = due_run(&srv, &adopting(&srv, id, elsewhere)).await;
    assert_eq!(r.mode, Mode::DryRun);
    assert!(r.stats.refused_by(Refusal::AdoptMismatch), "{:?}", r.stats);
    assert_eq!(marker(&srv).await, None);

    // The adoption: this database, replacing "no marker".
    let setting = adopting(&srv, id, MarkerState::Absent);
    let r = due_run(&srv, &setting).await;
    assert_eq!(r.mode, Mode::Enforce);
    assert_eq!(r.stats.binding, "bound");
    assert!(!r.stats.adopt_setting_stale);
    let adopted = marker(&srv).await.unwrap();
    assert_eq!(adopted.deployment_id, id);
    let text = metrics(&srv).await;
    assert_eq!(metric(&text, "segcap_storage_adopt_setting_stale"), 0.0);

    // The setting is left in place. Every later run says so, in the
    // run's counters and in a metric; the bucket stays bound the normal
    // way.
    for _ in 0..2 {
        let r = due_run(&srv, &setting).await;
        assert_eq!(r.mode, Mode::Enforce);
        assert_eq!(r.stats.binding, "bound");
        assert!(r.stats.adopt_setting_stale, "{:?}", r.stats);
        let text = metrics(&srv).await;
        assert_eq!(metric(&text, "segcap_storage_adopt_setting_stale"), 1.0);
    }
    // A run without the setting clears the metric.
    let r = report(&srv, Mode::Enforce, &policy()).await;
    assert!(!r.stats.adopt_setting_stale);
    let text = metrics(&srv).await;
    assert_eq!(metric(&text, "segcap_storage_adopt_setting_stale"), 0.0);

    // Then the database is restored from a backup taken before the
    // recording and before those runs. The leftover setting names a
    // state ("no marker") the bucket is not in: it does not adopt again,
    // the marker keeps protecting the recording.
    let seq = marker(&srv).await.unwrap().enforce_seq;
    assert_eq!(
        srv.sql("DELETE FROM sessions WHERE id = $1", sid.0).await,
        1
    );
    sqlx::query("UPDATE storage_deployment SET enforce_seq = 0")
        .execute(&srv.state.db)
        .await
        .unwrap();
    age_bucket(&srv, ANCIENT).await;
    for _ in 0..2 {
        let r = due_run(&srv, &setting).await;
        assert_eq!(r.mode, Mode::DryRun);
        assert!(r.stats.refused_by(Refusal::AdoptMismatch), "{:?}", r.stats);
        assert_eq!(r.stats.marker, format!("{id}:{seq}"));
        assert_eq!(r.stats.removed_total(), 0);
    }
    assert_eq!(bucket(&srv).await, recording);
    assert_eq!(marker(&srv).await.unwrap().enforce_seq, seq);

    // An operator who has looked names the marker as it is now. That
    // adopts, once: the new marker is past the named one for good.
    let named = MarkerState::Marker {
        deployment_id: id,
        enforce_seq: seq,
    };
    let again = adopting(&srv, id, named);
    let r = due_run(&srv, &again).await;
    assert_eq!(r.mode, Mode::Enforce);
    assert_eq!(r.stats.removed_objects(Reason::OrphanCopy), 2);
    let after = marker(&srv).await.unwrap().enforce_seq;
    assert!(after > seq, "{after} > {seq}");
    put(&srv, &verified_segment_key(sid, 1, "u"), b"later").await;
    age_bucket(&srv, ANCIENT).await;
    sqlx::query("UPDATE storage_deployment SET enforce_seq = 0")
        .execute(&srv.state.db)
        .await
        .unwrap();
    let r = due_run(&srv, &again).await;
    assert_eq!(r.mode, Mode::DryRun);
    assert!(r.stats.refused_by(Refusal::AdoptMismatch), "{:?}", r.stats);
    assert_eq!(bucket(&srv).await.len(), 1);
}

/// "No marker" is the one state a bucket can be in twice. A marker that
/// is deleted after the adoption must not let the leftover setting adopt
/// the bucket again.
#[tokio::test]
async fn an_adoption_of_an_unmarked_bucket_is_not_repeated_when_the_marker_is_deleted() {
    let Some(srv) = unbound_server().await else {
        return;
    };
    let id = deployment_id(&srv).await;
    let orphan = segment_key(SessionId(Uuid::new_v4()), 0);
    put(&srv, &orphan, b"orphan").await;
    let setting = adopting(&srv, id, MarkerState::Absent);
    let r = due_run(&srv, &setting).await;
    assert_eq!(r.mode, Mode::Enforce);
    assert_eq!(r.stats.binding, "bound");
    assert_eq!(marker(&srv).await.unwrap().deployment_id, id);

    // The marker goes away; the bucket reads as "no marker" again, and
    // the setting is still there.
    srv.state.storage.try_delete(MARKER_KEY).await.unwrap();
    age_bucket(&srv, ANCIENT).await;
    for _ in 0..2 {
        let r = due_run(&srv, &setting).await;
        assert_eq!(r.mode, Mode::DryRun);
        assert!(r.stats.refused_by(Refusal::AdoptMismatch), "{:?}", r.stats);
        assert_eq!(r.stats.marker, "none");
        assert_eq!(r.stats.removed_total(), 0);
        assert_eq!(marker(&srv).await, None);
        assert_eq!(bucket(&srv).await, vec![orphan.clone()]);
    }
}

#[tokio::test]
async fn a_dry_run_reports_a_leftover_adoption_setting_too() {
    let Some(srv) = server().await else { return };
    let id = deployment_id(&srv).await;
    let mut setting = (*adopting(&srv, id, MarkerState::Absent).config).clone();
    setting.storage.mode = StorageJobMode::DryRun;
    let state = AppState::new(setting, srv.state.db.clone(), srv.state.prober.clone());
    let r = due_run(&srv, &state).await;
    assert_eq!(r.mode, Mode::DryRun);
    assert_eq!(r.stats.binding, "bound");
    assert!(r.stats.adopt_setting_stale);
}

#[tokio::test]
async fn an_unreadable_marker_is_replaced_only_when_the_setting_says_so() {
    let Some(srv) = unbound_server().await else {
        return;
    };
    let id = deployment_id(&srv).await;
    put(&srv, MARKER_KEY, b"not json").await;
    put(&srv, &segment_key(SessionId(Uuid::new_v4()), 0), b"orphan").await;
    age_bucket(&srv, ANCIENT).await;
    // "No marker" is not what the bucket has.
    let r = due_run(&srv, &adopting(&srv, id, MarkerState::Absent)).await;
    assert!(r.stats.refused_by(Refusal::AdoptMismatch), "{:?}", r.stats);
    assert_eq!(r.stats.marker, "unreadable");
    assert_eq!(bucket(&srv).await.len(), 1);
    let r = due_run(&srv, &adopting(&srv, id, MarkerState::Unreadable)).await;
    assert_eq!(r.mode, Mode::Enforce);
    assert_eq!(marker(&srv).await.unwrap().deployment_id, id);
    assert!(bucket(&srv).await.is_empty());
}

#[tokio::test]
async fn a_database_restored_from_an_older_backup_deletes_nothing() {
    let Some(srv) = server().await else { return };
    let (_, api) = device(&srv, "a").await;
    let sid = session(&api).await;
    let (upload_id, _, _) = upload_verified(&srv, &api, sid, 0).await;
    // Two enforcing runs happen; the marker follows.
    enforce(&srv, &policy()).await;
    enforce(&srv, &policy()).await;
    let seq = marker(&srv).await.unwrap().enforce_seq;
    assert_eq!(seq, 3, "one adoption and two runs");

    // The database is restored from a backup taken before the session
    // existed and before those runs: the recording's rows are gone, and
    // so is the count of the runs.
    assert_eq!(
        srv.sql("DELETE FROM sessions WHERE id = $1", sid.0).await,
        1
    );
    sqlx::query("UPDATE storage_deployment SET enforce_seq = 1")
        .execute(&srv.state.db)
        .await
        .unwrap();
    age_bucket(&srv, ANCIENT).await;
    let recording = vec![
        verified_events_key(sid, 0, &upload_id),
        verified_segment_key(sid, 0, &upload_id),
    ];

    // To this database the recording is two orphans, old enough under
    // any threshold. It is not deleted: the bucket has seen runs this
    // database knows nothing of.
    let r = report(&srv, Mode::Enforce, &policy()).await;
    assert_eq!(r.mode, Mode::DryRun);
    assert!(
        r.stats.refused_by(Refusal::DatabaseRewound),
        "{:?}",
        r.stats
    );
    assert_eq!(r.stats.eligible_objects(Reason::OrphanCopy), 2);
    assert_eq!(bucket(&srv).await, recording);
    assert_eq!(marker(&srv).await.unwrap().enforce_seq, seq);
    assert_eq!(
        refusals(&srv).await,
        vec![("database_rewound".into(), MARKER_KEY.into(), false)]
    );

    // After the operator has looked (docs/storage.md, "After a restore")
    // and adopted the bucket again, the job enforces again. With the
    // default thresholds the recording still has its 30 days.
    lifecycle::adopt_bucket(&srv.state, deployment_id(&srv).await)
        .await
        .unwrap();
    age_bucket(&srv, 29 * DAY).await;
    let stats = enforce(&srv, &guarded_policy()).await;
    assert_eq!(stats.binding, "bound");
    assert_eq!(stats.removed_total(), 0);
    assert_eq!(stats.young["orphan_copy"].objects, 2);
    assert_eq!(bucket(&srv).await, recording);
}

// ---- recordings whose rows are missing ---------------------------------------------

#[tokio::test]
async fn row_less_verified_objects_wait_much_longer_than_other_orphans() {
    let Some(srv) = server().await else { return };
    let p = guarded_policy();
    assert_eq!(p.orphan_min_age, DAY);
    assert_eq!(p.orphan_copy_min_age, 30 * DAY);
    let ghost = SessionId(Uuid::new_v4());
    let upload = segment_key(ghost, 0);
    let copies = vec![
        verified_events_key(ghost, 0, "u"),
        verified_segment_key(ghost, 0, "u"),
    ];
    // A copy of an upload the row does not hold is treated the same: to
    // a database restored from before a re-upload, that is what the
    // current recording looks like.
    let (_, api) = device(&srv, "a").await;
    let sid = session(&api).await;
    upload_verified(&srv, &api, sid, 0).await;
    let superseded = verified_segment_key(sid, 0, "an-earlier-upload");
    put(&srv, &upload, b"orphan").await;
    put(&srv, &superseded, b"old copy").await;
    for key in &copies {
        put(&srv, key, b"orphan").await;
    }
    age_rows(&srv, sid, 400).await;

    // Two days: old for an orphan under uploads/, young under verified/.
    age_bucket(&srv, 2 * DAY).await;
    let stats = enforce(&srv, &p).await;
    assert_eq!(stats.removed_objects(Reason::OrphanUpload), 1);
    assert_eq!(stats.removed_total(), 1, "{stats:?}");
    assert_eq!(stats.young["orphan_copy"].objects, 2);
    assert_eq!(stats.young["superseded_copy"].objects, 1);
    assert_eq!(stats.unexplained_copies.objects, 3);
    assert!(!exists(&srv, &upload).await);

    age_bucket(&srv, 29 * DAY).await;
    assert_eq!(enforce(&srv, &p).await.removed_total(), 0);
    for key in copies.iter().chain([&superseded]) {
        assert!(exists(&srv, key).await, "{key}");
    }

    age_bucket(&srv, 31 * DAY).await;
    let stats = enforce(&srv, &p).await;
    assert_eq!(stats.removed_objects(Reason::OrphanCopy), 2, "{stats:?}");
    assert_eq!(stats.removed_objects(Reason::SupersededCopy), 1);
    assert!(stats.refusals.is_empty());
    assert_eq!(bucket(&srv).await.len(), 2, "the served copies");
}

#[tokio::test]
async fn too_many_row_less_verified_objects_and_none_of_them_is_deleted() {
    let Some(srv) = server().await else { return };
    // One real recording with a leftover original, which is garbage on
    // the word of its row, not for the lack of one.
    let (_, api) = device(&srv, "a").await;
    let sid = session(&api).await;
    let (_, size, _) = upload_verified(&srv, &api, sid, 0).await;
    put(&srv, &segment_key(sid, 0), &vec![0u8; size as usize]).await;
    // And what a wrong or emptied database makes of a bucket full of
    // recordings: objects without rows, in both key spaces.
    let mut lost_rows = Vec::new();
    for _ in 0..2 {
        let ghost = SessionId(Uuid::new_v4());
        for index in 0..3 {
            lost_rows.push(verified_segment_key(ghost, index, "u"));
            lost_rows.push(verified_events_key(ghost, index, "u"));
        }
        lost_rows.push(segment_key(ghost, 9));
    }
    for key in &lost_rows {
        put(&srv, key, b"a recording").await;
    }
    age_bucket(&srv, ANCIENT).await;
    age_rows(&srv, sid, 400).await;
    lost_rows.sort();

    // 12 of the 14 objects under verified/ have no row. The default
    // limits (100 objects, 10 percent) call that implausible.
    let p = guarded_policy();
    let dry = run(&srv, Mode::DryRun, &p).await;
    assert!(dry.refused_by(Refusal::OrphanShare), "{dry:?}");
    assert_eq!(dry.refused_objects(Reason::OrphanCopy), 12);
    assert_eq!(dry.eligible_objects(Reason::OrphanCopy), 0);

    let stats = enforce(&srv, &p).await;
    assert_eq!(stats.binding, "bound");
    assert!(stats.refused_by(Refusal::OrphanShare), "{stats:?}");
    assert_eq!(stats.unexplained_copies.objects, 12);
    assert_eq!(stats.refused_objects(Reason::OrphanCopy), 12);
    // Row-less objects under uploads/ are withheld by the same refusal.
    assert_eq!(stats.refused_objects(Reason::OrphanUpload), 2);
    assert_eq!(stats.refused["orphan_copy"].bytes, 12 * 11);
    // What a row vouches for is still cleaned up.
    assert_eq!(stats.removed_objects(Reason::VerifiedOriginal), 1);
    assert_eq!(stats.removed_total(), 1, "{stats:?}");
    let left = bucket(&srv).await;
    for key in &lost_rows {
        assert!(left.contains(key), "{key}");
    }
    assert_eq!(left.len(), lost_rows.len() + 2);
    assert_eq!(
        refusals(&srv).await,
        vec![
            ("orphan_share".into(), "verified/".into(), true),
            ("orphan_share".into(), "verified/".into(), false),
        ]
    );
    let detail: String = sqlx::query_scalar(
        "SELECT detail FROM storage_audit WHERE action = 'refused' AND NOT dry_run",
    )
    .fetch_one(&srv.state.db)
    .await
    .unwrap();
    assert!(detail.starts_with("12 of 14 objects"), "{detail}");
    let text = metrics(&srv).await;
    assert_eq!(
        metric(
            &text,
            "segcap_storage_last_run_refused{cause=\"orphan_share\"}"
        ),
        1.0
    );
    assert_eq!(metric(&text, "segcap_storage_unexplained_copies"), 12.0);
    assert_eq!(metric(&text, "segcap_storage_refused_objects"), 14.0);

    // The count limit alone refuses too, whatever the share.
    let by_count = Policy {
        max_orphan_copies: 11,
        max_orphan_copy_percent: 100,
        ..guarded_policy()
    };
    let stats = enforce(&srv, &by_count).await;
    assert!(stats.refused_by(Refusal::OrphanShare), "{stats:?}");
    assert_eq!(stats.removed_total(), 0);
    assert_eq!(bucket(&srv).await, left);

    // An operator who has checked that these really are garbage raises
    // the limits for a run.
    let raised = Policy {
        max_orphan_copies: 12,
        max_orphan_copy_percent: 100,
        ..guarded_policy()
    };
    let stats = enforce(&srv, &raised).await;
    assert!(stats.refusals.is_empty(), "{stats:?}");
    assert_eq!(stats.removed_objects(Reason::OrphanCopy), 12);
    assert_eq!(stats.removed_objects(Reason::OrphanUpload), 2);
    assert_eq!(bucket(&srv).await.len(), 2);
}

#[tokio::test]
async fn a_few_row_less_verified_objects_are_ordinary_garbage() {
    let Some(srv) = server().await else { return };
    // Ten strays and nothing else: all of verified/, but not more than
    // the share rule ignores (`ORPHAN_SHARE_FLOOR`), and far below the
    // count limit. A verifier that died leaves such things behind.
    assert_eq!(lifecycle::ORPHAN_SHARE_FLOOR, 10);
    let ghost = SessionId(Uuid::new_v4());
    for index in 0..5 {
        put(&srv, &verified_segment_key(ghost, index, "u"), b"stray").await;
        put(&srv, &verified_events_key(ghost, index, "u"), b"stray").await;
    }
    age_bucket(&srv, ANCIENT).await;
    let stats = enforce(&srv, &guarded_policy()).await;
    assert!(stats.refusals.is_empty(), "{stats:?}");
    assert_eq!(stats.removed_objects(Reason::OrphanCopy), 10);
    assert!(bucket(&srv).await.is_empty());
}

// ---- shutdown, and the connections a run needs --------------------------------------

/// Wait until some backend of this database waits for a lock.
async fn lock_wait(db: &sqlx::PgPool) {
    for _ in 0..400 {
        let n: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity
              WHERE datname = current_database() AND wait_event_type = 'Lock'",
        )
        .fetch_one(db)
        .await
        .unwrap();
        if n > 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("nothing ever waited for a lock");
}

#[tokio::test]
async fn a_shutdown_stops_the_run_before_the_next_object() {
    let Some(srv) = server().await else { return };
    // One listing page, one group: five objects of one session that no
    // segment row knows. The session row exists and is held by another
    // transaction, so the first guarded delete waits for it.
    let db = &srv.state.db;
    let (_, api) = device(&srv, "a").await;
    let sid = session(&api).await;
    for index in 0..5 {
        put(&srv, &segment_key(sid, index), b"orphan").await;
    }
    age_bucket(&srv, ANCIENT).await;
    let mut tx = db.begin().await.unwrap();
    sqlx::query("SELECT id FROM sessions WHERE id = $1 FOR UPDATE")
        .bind(sid.0)
        .execute(&mut *tx)
        .await
        .unwrap();

    let shutdown = tokio_util::sync::CancellationToken::new();
    let job = tokio::spawn({
        let state = srv.state.clone();
        let shutdown = shutdown.clone();
        async move { lifecycle::run_until(&state, Mode::Enforce, &policy(), &shutdown).await }
    });
    lock_wait(db).await;
    let before = bucket(&srv).await;
    // The server is told to stop while the job waits for the row. The
    // delete it is in the middle of completes; the next one never starts.
    shutdown.cancel();
    tx.commit().await.unwrap();
    let err = job.await.unwrap().unwrap_err();
    assert!(format!("{err:#}").contains("shutdown"), "{err:#}");
    assert_eq!(before.len(), 5);
    let after = bucket(&srv).await;
    assert_eq!(after.len(), 4, "{after:?}");

    // What it did is on record, the run is closed, the lock is free.
    let (finished, error, stats): (bool, Option<String>, sqlx::types::Json<RunStats>) =
        sqlx::query_as(
            "SELECT finished_at IS NOT NULL, error, stats FROM storage_runs
              ORDER BY id DESC LIMIT 1",
        )
        .fetch_one(db)
        .await
        .unwrap();
    assert!(finished);
    assert!(error.unwrap().contains("shutdown"));
    assert_eq!(stats.0.removed_total(), 1);
    let unfinished: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM storage_audit WHERE action = 'delete' AND completed_at IS NULL",
    )
    .fetch_one(db)
    .await
    .unwrap();
    assert_eq!(unfinished, 0);
    // The next run finishes the work.
    let stats = enforce(&srv, &policy()).await;
    assert_eq!(stats.removed_total(), 4);
    assert!(bucket(&srv).await.is_empty());
}

#[tokio::test]
async fn a_server_does_not_wait_long_for_a_run_that_is_stuck() {
    // The periodic job, enforcing, asked every 200 ms.
    let Some(mut srv) = TestServer::start_with(TestOptions {
        verify_workers: 0,
        storage: StorageConfig {
            mode: StorageJobMode::Enforce,
            interval: Duration::from_millis(200),
            orphan_min_age: DAY,
            ..StorageConfig::default()
        },
        ..Default::default()
    })
    .await
    else {
        return;
    };
    let db = srv.state.db.clone();
    // Its first run binds the empty bucket.
    for _ in 0..400 {
        if srv
            .state
            .storage
            .get_bytes(MARKER_KEY)
            .await
            .unwrap()
            .is_some()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(marker(&srv).await.is_some(), "the periodic job never ran");

    let (_, api) = device(&srv, "a").await;
    let sid = session(&api).await;
    let mut tx = db.begin().await.unwrap();
    sqlx::query("SELECT id FROM sessions WHERE id = $1 FOR UPDATE")
        .bind(sid.0)
        .execute(&mut *tx)
        .await
        .unwrap();
    let key = segment_key(sid, 0);
    put(&srv, &key, b"orphan").await;
    srv.age_object(&key, ANCIENT);
    // A run is now stuck behind the session row, for up to the guard
    // timeout of 20 seconds.
    lock_wait(&db).await;

    let started = std::time::Instant::now();
    let state = srv.state.clone();
    srv.shut_down().await;
    let took = started.elapsed();
    assert!(
        took < segcap_server::STORAGE_JOB_STOP_TIMEOUT + Duration::from_secs(8),
        "shutdown took {took:?}"
    );
    assert!(
        took >= segcap_server::STORAGE_JOB_STOP_TIMEOUT,
        "the run was given its time to stop: {took:?}"
    );
    // The cancelled run deleted nothing and holds nothing.
    tx.commit().await.unwrap();
    assert!(state.storage.head_size(&key).await.unwrap().is_some());
    let mut freed = false;
    for _ in 0..200 {
        let held: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_locks l JOIN pg_database d ON d.oid = l.database
              WHERE l.locktype = 'advisory' AND d.datname = current_database()",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        if held == 0 {
            freed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(freed, "the job lock outlived the cancelled run");
}

#[tokio::test]
async fn a_guarded_delete_needs_one_pool_connection_not_two() {
    let Some(srv) = server().await else { return };
    let (_, api) = device(&srv, "a").await;
    let sid = session(&api).await;
    let (_, size, _) = upload_verified(&srv, &api, sid, 0).await;
    // Every kind of removal: a delete, an abort, an expiry.
    put(&srv, &segment_key(sid, 0), &vec![0u8; size as usize]).await;
    let ghost = SessionId(Uuid::new_v4());
    let upload = srv
        .state
        .storage
        .create_multipart(&segment_key(ghost, 1), "video/mp4")
        .await
        .unwrap();
    srv.age_upload(&upload, ANCIENT);
    age_bucket(&srv, ANCIENT).await;
    age_rows(&srv, sid, 400).await;

    // An instance whose pool has a single connection, as a pool whose
    // other connections are all taken by requests. A run that needed a
    // second one while it holds a session row would wait for it until
    // the acquire timeout, with the row locked all that time.
    let mut state = srv.state.clone();
    state.db = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(Duration::from_secs(3))
        .connect_with((*srv.state.db.connect_options()).clone())
        .await
        .unwrap();
    let started = std::time::Instant::now();
    let RunOutcome::Ran(r) = lifecycle::run_now(&state, Mode::Enforce, &with_retention())
        .await
        .unwrap()
    else {
        panic!("the job did not run");
    };
    assert_eq!(r.stats.errors, 0, "{:?}", r.stats);
    assert_eq!(r.stats.removed_objects(Reason::VerifiedOriginal), 1);
    assert_eq!(r.stats.removed_objects(Reason::UnreferencedMultipart), 1);
    assert_eq!(r.stats.removed_objects(Reason::ExpiredVideo), 1);
    assert_eq!(r.stats.removed_objects(Reason::ExpiredEvents), 1);
    assert!(started.elapsed() < Duration::from_secs(3));
    let unfinished: i64 =
        sqlx::query_scalar("SELECT count(*) FROM storage_audit WHERE completed_at IS NULL")
            .fetch_one(&srv.state.db)
            .await
            .unwrap();
    assert_eq!(unfinished, 0);
    state.db.close().await;
}

// ---- everything at once ----------------------------------------------------------------

/// Real traffic against a job that enforces as fast as it can: devices
/// upload (some uploads fail verification and are sent again), the
/// verify workers run, retention expires video after two seconds, and
/// enforcing runs follow one another without a pause. Whatever the
/// interleaving, a row and the bucket must agree at the end: a file the
/// row says is stored is there, whole; nothing else is.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn uploads_verification_and_enforcing_runs_at_once_lose_nothing() {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::Arc;

    let Some(srv) = TestServer::start_with(TestOptions {
        verify_workers: 2,
        ..Default::default()
    })
    .await
    else {
        return;
    };
    lifecycle::adopt_bucket(&srv.state, deployment_id(&srv).await)
        .await
        .unwrap();
    // Thresholds of seconds, so that the job has work while the traffic
    // runs. Three seconds still cover the only moments in which storage
    // is ahead of the rows (inside one request, inside one verification).
    let secs = Duration::from_secs;
    let p = Policy {
        orphan_min_age: secs(3),
        orphan_copy_min_age: secs(3),
        max_orphan_copies: u64::MAX,
        max_orphan_copy_percent: 100,
        multipart_max_age: DAY,
        failed_grace: secs(3),
        retention_video: Some(secs(2)),
        retention_events: None,
        max_deletes: 100_000,
    };

    const DEVICES: usize = 4;
    const TRAFFIC: Duration = Duration::from_secs(6);
    let mut clients = Vec::new();
    for d in 0..DEVICES {
        let (_, api) = device(&srv, &format!("dev-{d}")).await;
        clients.push(tokio::spawn(async move {
            let sid = session(&api).await;
            let started = std::time::Instant::now();
            let mut index = 0u32;
            while started.elapsed() < TRAFFIC && index < 60 {
                let (data, info) = segment(sid, index, 2, 2000);
                let events = events_jsonl();
                if index % 3 == 1 {
                    // A corrupted upload first; the client sends the
                    // segment again once it is told.
                    let mut bad = data.clone();
                    let last = bad.len() - 1;
                    bad[last] ^= 0xff;
                    api.upload(&bad, &info, &events).await;
                    wait_state(&api, sid, index, "failed").await;
                }
                api.upload(&data, &info, &events).await;
                wait_state(&api, sid, index, "verified").await;
                index += 1;
            }
            (sid, index)
        }));
    }
    let done = Arc::new(AtomicBool::new(false));
    let removed = Arc::new(AtomicU64::new(0));
    let runs = Arc::new(AtomicU64::new(0));
    let job = tokio::spawn({
        let (state, p) = (srv.state.clone(), p.clone());
        let (done, removed, runs) = (done.clone(), removed.clone(), runs.clone());
        async move {
            while !done.load(Ordering::Relaxed) {
                let RunOutcome::Ran(r) = lifecycle::run_now(&state, Mode::Enforce, &p)
                    .await
                    .expect("a run failed")
                else {
                    panic!("the only job loop found the lock taken");
                };
                assert_eq!(r.mode, Mode::Enforce);
                assert_eq!(r.stats.errors, 0, "{:?}", r.stats);
                assert_eq!(r.stats.missing, 0, "{:?}", r.stats);
                assert!(r.stats.refusals.is_empty(), "{:?}", r.stats);
                removed.fetch_add(r.stats.removed_total(), Ordering::Relaxed);
                runs.fetch_add(1, Ordering::Relaxed);
            }
        }
    });
    let mut sessions = Vec::new();
    for c in clients {
        sessions.push(c.await.expect("a client failed"));
    }
    // Let the last garbage and the last windows age, with the job still
    // running, then stop it.
    tokio::time::sleep(Duration::from_millis(3500)).await;
    done.store(true, Ordering::Relaxed);
    job.await.expect("the job loop failed");
    let last = enforce(&srv, &p).await;
    assert_eq!((last.errors, last.missing), (0, 0), "{last:?}");
    let total: u32 = sessions.iter().map(|s| s.1).sum();
    assert!(total >= 8, "only {total} segments were uploaded");
    assert!(runs.load(Ordering::Relaxed) >= 5);
    // Failed copies of the re-sent segments, at least.
    assert!(removed.load(Ordering::Relaxed) > 0);

    // Rows and bucket agree, object by object.
    type Row = (Uuid, i32, String, String, i64, i64, bool, bool);
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT session_id, idx, state, upload_id, size_bytes, events_size,
                video_expired_at IS NOT NULL, events_expired_at IS NOT NULL
           FROM segments ORDER BY session_id, idx",
    )
    .fetch_all(&srv.state.db)
    .await
    .unwrap();
    assert_eq!(rows.len() as u32, total);
    let mut want = Vec::new();
    let (mut live_video, mut expired_video) = (0, 0);
    let viewer = Api::viewer(&srv);
    for (session, idx, state, upload_id, size, events_size, video_gone, events_gone) in rows {
        let (sid, index) = (SessionId(session), idx as u32);
        assert_eq!(state, "verified", "{sid} {index}");
        assert!(!events_gone, "events have no window");
        let events = verified_events_key(sid, index, &upload_id);
        let head = srv.state.storage.head_size(&events).await.unwrap();
        assert_eq!(head, Some(events_size as u64), "{events}");
        want.push(events);
        let video = verified_segment_key(sid, index, &upload_id);
        let head = srv.state.storage.head_size(&video).await.unwrap();
        let media = viewer
            .get_raw(&format!("/v1/sessions/{sid}/segments/{index}/media"))
            .await;
        if video_gone {
            expired_video += 1;
            assert_eq!(head, None, "{video} is marked expired and still there");
            assert_eq!(media.status(), 410);
        } else {
            live_video += 1;
            assert_eq!(head, Some(size as u64), "{video}");
            assert_eq!(media.status(), 302);
            want.push(video);
        }
    }
    // Retention did run during the traffic, and everything it has not
    // reached is intact.
    assert!(
        expired_video > 0,
        "{expired_video} expired, {live_video} live"
    );
    want.sort();
    assert_eq!(bucket(&srv).await, want);
    assert!(uploads_in_progress(&srv).await.is_empty());
    // The accounting agrees with both.
    let (stored, events_stored): (i64, i64) = sqlx::query_as(
        "SELECT COALESCE(sum(size_bytes) FILTER (WHERE video_expired_at IS NULL), 0)::BIGINT,
                COALESCE(sum(events_size), 0)::BIGINT FROM segments",
    )
    .fetch_one(&srv.state.db)
    .await
    .unwrap();
    let (_, usage) = viewer.get("/v1/storage").await;
    assert_eq!(usage["stored"]["video_bytes"], stored);
    assert_eq!(usage["stored"]["events_bytes"], events_stored);
    // Every playlist still renders, with the expired files as gaps.
    for (sid, _) in sessions {
        let playlist = viewer.playlist(sid).await;
        assert!(playlist.contains("#EXTINF"), "{playlist}");
    }
}
