//! End-to-end tests against the real server, a throwaway Postgres database
//! and an in-process S3 fake. Skipped (with a notice) unless
//! `TEST_DATABASE_URL` is set; under `CI` a missing database fails instead.

mod common;

use common::*;
use reqwest::StatusCode;
use segcap_core::model::{SegmentInfo, SessionId};
use segcap_server::mp4scan::scan;
use segcap_server::storage::{events_key, segment_key, verified_events_key, verified_segment_key};
use segcap_server::testing::{TestServer, ENROLL_KEY};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io::Cursor;

#[tokio::test]
async fn auth_and_enrollment() {
    let Some(srv) = TestServer::start().await else {
        return;
    };

    // Health needs no auth.
    let r = reqwest::get(srv.url("/healthz")).await.unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.text().await.unwrap(), "ok");

    // Wrong enrollment key: 401 with the error shape.
    let bad = Api::new(&srv, "not-the-enroll-key");
    let (st, v) = bad
        .post("/v1/devices", json!({"name": "x", "os_version": "y"}))
        .await;
    assert_eq!(st, 401);
    assert_eq!(v["error"], "unauthorized");
    assert!(v["message"].is_string());

    let (device_id, token) = srv.enroll("DESKTOP-A").await;
    assert!(token.starts_with("sct_"));

    // Only the hash is stored.
    let stored: Vec<u8> = sqlx::query_scalar("SELECT token_hash FROM devices WHERE id = $1")
        .bind(device_id)
        .fetch_one(&srv.state.db)
        .await
        .unwrap();
    assert_eq!(stored, Sha256::digest(token.as_bytes()).to_vec());

    let dev = Api::new(&srv, &token);
    let viewer = Api::viewer(&srv);
    let sid = SessionId::new();
    dev.register(sid).await;
    // Device tokens cannot use viewer routes.
    for path in [
        "/v1/sessions".to_string(),
        "/v1/devices".to_string(),
        format!("/v1/sessions/{sid}"),
        format!("/v1/sessions/{sid}/playlist.m3u8"),
        format!("/v1/sessions/{sid}/segments/0/events"),
        format!("/v1/sessions/{sid}/segments/0/media"),
    ] {
        assert_eq!(dev.get(&path).await.0, 401, "device GET {path}");
    }
    let (st, v) = viewer.get("/v1/devices").await;
    assert_eq!(st, 200);
    assert_eq!(v["devices"][0]["device_id"], device_id.to_string());
    // Viewer cannot write.
    let (_, info) = segment(sid, 0, 1, 100);
    let events = events_jsonl();
    for (path, body) in [
        (format!("/v1/sessions/{sid}"), json!(meta(sid))),
        (
            format!("/v1/sessions/{sid}/segments/0/uploads"),
            start_body(&info, &events, 5 * MIB),
        ),
        (
            format!("/v1/sessions/{sid}/events"),
            json!({"kind": "segment_lost", "detail": {"index": 0}, "client_event_id": 1}),
        ),
        ("/v1/heartbeat".to_string(), json!({})),
    ] {
        let method = if path.ends_with(&sid.to_string()) {
            reqwest::Method::PUT
        } else {
            reqwest::Method::POST
        };
        assert_eq!(
            viewer.call(method, &path, Some(body)).await.0,
            401,
            "viewer write {path}"
        );
    }
    // The enrollment key is not a device token.
    let enroll = Api::new(&srv, ENROLL_KEY);
    let other = SessionId::new();
    assert_eq!(
        enroll
            .put(&format!("/v1/sessions/{other}"), json!(meta(other)))
            .await
            .0,
        401
    );
    // No header at all.
    let r = reqwest::get(srv.url("/v1/sessions")).await.unwrap();
    assert_eq!(r.status(), 401);
    // Bad input to enroll.
    let (st, v) = enroll
        .post("/v1/devices", json!({"name": "", "os_version": "y"}))
        .await;
    assert_eq!(
        (st, v["error"].as_str()),
        (StatusCode::BAD_REQUEST, Some("invalid"))
    );

    // Heartbeat lands on the device and its own session.
    let (st, _) = dev
        .post(
            "/v1/heartbeat",
            json!({"session_id": sid, "backlog_segments": 3, "backlog_bytes": 5,
                   "cpu_percent": 4.2, "gpu_percent": 7.0, "encoder": "enc", "app_version": "0.1.0"}),
        )
        .await;
    assert_eq!(st, 204);
    let (_, v) = viewer.get("/v1/devices").await;
    assert_eq!(v["devices"][0]["last_heartbeat"]["backlog_segments"], 3);
    let (_, d) = viewer.get(&format!("/v1/sessions/{sid}")).await;
    assert_eq!(d["last_heartbeat"]["backlog_bytes"], 5);
    srv.stop().await;
}

/// An installation that enrols with a secret of its own and enrols
/// again with it (its token was lost, the app was reinstalled over its
/// data) keeps its device id: its sessions, its configuration and its
/// ledger stay with it. The old token stops working. Another secret, or
/// none, is another device; a device whose data is being deleted is not
/// handed a working token again.
#[tokio::test]
async fn enrolling_again_with_the_installation_secret_keeps_the_device() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let enroll = Api::new(&srv, ENROLL_KEY);
    let secret = "s3cr3t-of-this-installation-0123456789abcdef";
    let (st, first) = enroll
        .post(
            "/v1/devices",
            json!({"name": "DESK", "os_version": "11", "installation_secret": secret}),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED, "{first}");
    assert_eq!(first["reenrolled"], false);
    let id = first["device_id"].as_str().unwrap().to_owned();
    let old = Api::new(&srv, first["token"].as_str().unwrap());
    assert_eq!(old.post("/v1/heartbeat", json!({})).await.0, 204);

    let (st, again) = enroll
        .post(
            "/v1/devices",
            json!({"name": "DESK-2", "os_version": "11 b", "installation_secret": secret}),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{again}");
    assert_eq!(again["reenrolled"], true);
    assert_eq!(again["device_id"], id.as_str());
    assert_ne!(again["token"], first["token"]);
    assert_eq!(old.post("/v1/heartbeat", json!({})).await.0, 401);
    let new = Api::new(&srv, again["token"].as_str().unwrap());
    assert_eq!(new.post("/v1/heartbeat", json!({})).await.0, 204);
    let viewer = Api::viewer(&srv);
    let (_, v) = viewer.get("/v1/devices").await;
    let devices = v["devices"].as_array().unwrap();
    assert_eq!(devices.len(), 1, "{v}");
    assert_eq!(devices[0]["name"], "DESK-2");

    // Another secret, or none: another device.
    let (st, other) = enroll
        .post(
            "/v1/devices",
            json!({"name": "LAP", "os_version": "11",
                   "installation_secret": "another-installation-secret-0123456789"}),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED, "{other}");
    assert_ne!(other["device_id"], id.as_str());
    let (st, none) = enroll
        .post("/v1/devices", json!({"name": "LAP", "os_version": "11"}))
        .await;
    assert_eq!(st, StatusCode::CREATED, "{none}");
    assert_eq!(none["reenrolled"], false);

    // A secret too short to be one, or with spaces, is refused.
    for bad in [
        "short",
        "has spaces in it but is long enough to pass the length",
    ] {
        let (st, v) = enroll
            .post(
                "/v1/devices",
                json!({"name": "x", "os_version": "y", "installation_secret": bad}),
            )
            .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{bad}: {v}");
    }

    // The device's data is being deleted: no new token for it.
    let admin = Api::new(&srv, segcap_server::testing::ADMIN_TOKEN);
    let (st, d) = admin
        .post(
            "/v1/admin/deletions",
            json!({"scope": "device", "device_id": id, "actor": "maria",
                   "reason": "left", "dry_run": false}),
        )
        .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{d}");
    // As the deletion's first step does, before the device row goes.
    sqlx::query("INSERT INTO deleted_devices (device_id, deletion_id) VALUES ($1::uuid, $2)")
        .bind(&id)
        .bind(d["id"].as_i64().unwrap())
        .execute(&srv.state.db)
        .await
        .unwrap();
    let (st, v) = enroll
        .post(
            "/v1/devices",
            json!({"name": "DESK", "os_version": "11", "installation_secret": secret}),
        )
        .await;
    assert_eq!(st, StatusCode::CONFLICT, "{v}");
    assert_eq!(new.post("/v1/heartbeat", json!({})).await.0, 204);

    // Once the device's rows are gone the conflict is over, though the
    // deletion is still sweeping: the same secret makes a new device.
    let deletion = d["id"].as_i64().unwrap();
    segcap_server::deletion::rows_step(&srv.state, deletion)
        .await
        .unwrap();
    let state: String = sqlx::query_scalar("SELECT state FROM deletions WHERE id = $1")
        .bind(deletion)
        .fetch_one(&srv.state.db)
        .await
        .unwrap();
    assert_eq!(state, "sweeping");
    let (st, v) = enroll
        .post(
            "/v1/devices",
            json!({"name": "DESK", "os_version": "11", "installation_secret": secret}),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED, "{v}");
    assert_eq!(v["reenrolled"], false, "{v}");
    assert_ne!(v["device_id"].as_str().unwrap(), id, "{v}");
    srv.stop().await;
}

/// The race a deletion's lock-out and an enrolment of the same
/// installation run: the lock-out has scrambled the device's token and
/// written its tombstone, and not committed yet, when the enrolment
/// comes. The enrolment waits for it, and then must see it: no working
/// token for a device being deleted.
#[tokio::test(flavor = "multi_thread")]
async fn an_enrolment_that_races_a_deletion_lock_out_gets_no_working_token() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let enroll = Api::new(&srv, ENROLL_KEY);
    let secret = "installation-that-is-being-deleted-0123456789";
    let body = json!({"name": "DESK", "os_version": "11", "installation_secret": secret});
    let (st, first) = enroll.post("/v1/devices", body.clone()).await;
    assert_eq!(st, StatusCode::CREATED, "{first}");
    let id: uuid::Uuid = first["device_id"].as_str().unwrap().parse().unwrap();
    let db = &srv.state.db;

    // What the request and the worker's first step write, in one
    // transaction that stays open.
    let mut lock_out = db.begin().await.unwrap();
    let deletion: i64 = sqlx::query_scalar(
        "INSERT INTO deletions (scope, device_id, actor, reason, dry_run, state)
         VALUES ('device', $1, 'maria', 'left', false, 'pending') RETURNING id",
    )
    .bind(id)
    .fetch_one(&mut *lock_out)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE devices SET token_hash = sha256(gen_random_uuid()::text::bytea || token_hash)
          WHERE id = $1",
    )
    .bind(id)
    .execute(&mut *lock_out)
    .await
    .unwrap();
    sqlx::query("INSERT INTO deleted_devices (device_id, deletion_id) VALUES ($1, $2)")
        .bind(id)
        .bind(deletion)
        .execute(&mut *lock_out)
        .await
        .unwrap();

    let again = {
        let enroll = Api::new(&srv, ENROLL_KEY);
        let body = body.clone();
        tokio::spawn(async move { enroll.post("/v1/devices", body).await })
    };
    tokio::time::sleep(std::time::Duration::from_millis(700)).await;
    assert!(
        !again.is_finished(),
        "the enrolment did not wait for the lock-out"
    );
    lock_out.commit().await.unwrap();
    let (st, v) = again.await.unwrap();
    assert_eq!(st, StatusCode::CONFLICT, "{v}");
    // Whatever was answered, no token works for the device.
    for token in [first["token"].as_str(), v["token"].as_str()]
        .into_iter()
        .flatten()
    {
        let dev = Api::new(&srv, token);
        assert_eq!(dev.post("/v1/heartbeat", json!({})).await.0, 401);
    }
    srv.stop().await;
}

/// Enrolments of one installation at the same moment make one device:
/// one of them creates it, the others enrol it again, and the last token
/// handed out is the one that works.
#[tokio::test(flavor = "multi_thread")]
async fn simultaneous_enrolments_with_one_secret_make_one_device() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let secret = "one-installation-many-enrolments-0123456789";
    let handles: Vec<_> = (0..8)
        .map(|i| {
            let enroll = Api::new(&srv, ENROLL_KEY);
            tokio::spawn(async move {
                enroll
                    .post(
                        "/v1/devices",
                        json!({"name": format!("DESK-{i}"), "os_version": "11",
                               "installation_secret": secret}),
                    )
                    .await
            })
        })
        .collect();
    let mut created = 0;
    let mut ids = std::collections::HashSet::new();
    let mut tokens = Vec::new();
    for h in handles {
        let (st, v) = h.await.unwrap();
        match st {
            StatusCode::CREATED => created += 1,
            StatusCode::OK => assert_eq!(v["reenrolled"], true, "{v}"),
            other => panic!("{other}: {v}"),
        }
        ids.insert(v["device_id"].as_str().unwrap().to_owned());
        tokens.push(v["token"].as_str().unwrap().to_owned());
    }
    assert_eq!(created, 1);
    assert_eq!(ids.len(), 1, "{ids:?}");
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM devices")
        .fetch_one(&srv.state.db)
        .await
        .unwrap();
    assert_eq!(rows, 1);
    let mut working = 0;
    for t in &tokens {
        if Api::new(&srv, t).post("/v1/heartbeat", json!({})).await.0 == 204 {
            working += 1;
        }
    }
    assert_eq!(working, 1, "exactly the last token handed out works");
    srv.stop().await;
}

#[tokio::test]
async fn enrollment_is_rate_limited() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let bad = Api::new(&srv, "wrong-key");
    let mut statuses = Vec::new();
    for _ in 0..12 {
        statuses.push(
            bad.post("/v1/devices", json!({"name": "x", "os_version": "y"}))
                .await,
        );
    }
    assert_eq!(statuses[0].0, 401);
    let (st, v) = statuses.last().unwrap();
    assert_eq!(*st, 429);
    assert_eq!(v["error"], "rate_limited");
}

#[tokio::test]
async fn session_registration_and_state_transitions() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let (_, t1) = srv.enroll("A").await;
    let a = Api::new(&srv, &t1);
    let sid = SessionId::new();
    let path = format!("/v1/sessions/{sid}");

    let (st, v) = a.put(&path, json!(meta(sid))).await;
    assert_eq!(st, 200);
    assert_eq!(v, json!({"session_id": sid.to_string(), "created": true}));
    let (st, v) = a.put(&path, json!(meta(sid))).await;
    assert_eq!((st, v["created"].as_bool()), (StatusCode::OK, Some(false)));

    // Uppercase path id is canonicalized.
    let upper = format!("/v1/sessions/{}", sid.to_string().to_uppercase());
    let (st, v) = a.put(&upper, json!(meta(sid))).await;
    assert_eq!(
        (st, v["session_id"].as_str()),
        (StatusCode::OK, Some(sid.to_string().as_str()))
    );

    // Path/body mismatch and garbage ids.
    let other = SessionId::new();
    let (st, v) = a
        .put(&format!("/v1/sessions/{other}"), json!(meta(sid)))
        .await;
    assert_eq!(
        (st, v["error"].as_str()),
        (StatusCode::BAD_REQUEST, Some("invalid"))
    );
    let (st, _) = a.put("/v1/sessions/not-a-uuid", json!(meta(sid))).await;
    assert_eq!(st, 400);
    assert_eq!(a.set_state(other, json!({"state": "stopped"})).await, 404);

    // recording -> interrupted, then it is final.
    assert_eq!(a.set_state(sid, json!({"state": "interrupted"})).await, 204);
    assert_eq!(a.set_state(sid, json!({"state": "interrupted"})).await, 204);
    assert_eq!(a.set_state(sid, json!({"state": "recording"})).await, 409);
    assert_eq!(a.set_state(sid, json!({"state": "stopped"})).await, 409);
    assert_eq!(a.set_state(sid, json!({"state": "bogus"})).await, 400);
    let viewer = Api::viewer(&srv);
    let (st, v) = viewer.get("/v1/sessions?limit=10").await;
    assert_eq!(st, 200);
    assert_eq!(v["sessions"][0]["state"], "interrupted");
    assert_eq!(v["sessions"][0]["device_name"], "A");
    assert_eq!(viewer.get("/v1/sessions?limit=0").await.0, 400);

    // segment_count: only with a final state, fixed once set.
    let s2 = SessionId::new();
    a.register(s2).await;
    assert_eq!(
        a.set_state(s2, json!({"state": "recording", "segment_count": 1}))
            .await,
        400
    );
    assert_eq!(
        a.set_state(s2, json!({"state": "stopped", "segment_count": 1}))
            .await,
        204
    );
    assert_eq!(
        a.set_state(s2, json!({"state": "stopped", "segment_count": 2}))
            .await,
        409
    );
    assert_eq!(
        a.set_state(s2, json!({"state": "stopped", "segment_count": 1}))
            .await,
        204
    );
    // Index 1 is beyond the session's end.
    let (_, info) = segment(s2, 1, 1, 100);
    let (st, v) = a
        .post(
            &format!("/v1/sessions/{s2}/segments/1/uploads"),
            start_body(&info, &events_jsonl(), 5 * MIB),
        )
        .await;
    assert_eq!(st, 400, "{v}");
}

#[tokio::test]
async fn multipart_upload_verify_and_serve() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let (_, token) = srv.enroll("A").await;
    let dev = Api::new(&srv, &token);
    let viewer = Api::viewer(&srv);
    let sid = SessionId::new();
    dev.register(sid).await;

    // ~12.6 MB: three 5 MiB parts, the last one short.
    let (data, info) = segment(sid, 0, 3, 70_000);
    assert!(data.len() as u64 > 10 * MIB);
    let events = events_jsonl();
    let up = format!("/v1/sessions/{sid}/segments/0/uploads");

    let (st, start) = dev.post(&up, start_body(&info, &events, 5 * MIB)).await;
    assert_eq!(st, 200, "{start}");
    assert_eq!(start["already_uploaded"], false);
    let parts = start["video_parts"].as_array().unwrap();
    assert_eq!(parts.len(), 3);
    assert_eq!(parts[2]["offset"], 10 * MIB);
    assert_eq!(parts[2]["size"], data.len() as u64 - 10 * MIB);

    // Content-Length is signed into every URL: any other size is refused.
    let (st, _) = try_put(parts[0]["url"].as_str().unwrap(), vec![0u8; 1000]).await;
    assert!(st.is_client_error(), "short part accepted: {st}");
    let (st, _) = try_put(start["events_url"].as_str().unwrap(), vec![b'x'; 10_000]).await;
    assert!(st.is_client_error(), "oversized events accepted: {st}");

    // Upload only the first part, then "crash" and resume with a different
    // part_size: the server keeps the stored layout and upload id.
    let p1 = &parts[0];
    let etag1 = put_bytes(
        p1["url"].as_str().unwrap(),
        data[..5 * MIB as usize].to_vec(),
    )
    .await;
    let (st, resumed) = dev.post(&up, start_body(&info, &events, 8 * MIB)).await;
    assert_eq!(st, 200);
    assert_eq!(resumed["upload_id"], start["upload_id"]);
    assert_eq!(resumed["video_parts"].as_array().unwrap().len(), 3);
    assert_eq!(resumed["video_parts"][1]["offset"], 5 * MIB);

    let mut part_list = vec![json!({"part_number": 1, "etag": etag1})];
    for p in &resumed["video_parts"].as_array().unwrap()[1..] {
        let off = p["offset"].as_u64().unwrap() as usize;
        let size = p["size"].as_u64().unwrap() as usize;
        let etag = put_bytes(p["url"].as_str().unwrap(), data[off..off + size].to_vec()).await;
        part_list.push(json!({"part_number": p["part_number"], "etag": etag}));
    }
    let complete = format!("/v1/sessions/{sid}/segments/0/complete");
    let upload_id = resumed["upload_id"].as_str().unwrap();

    // complete before the events file exists is rejected.
    let (st, v) = dev
        .post(
            &complete,
            json!({"upload_id": upload_id, "parts": part_list}),
        )
        .await;
    assert_eq!(
        (st, v["error"].as_str()),
        (StatusCode::BAD_REQUEST, Some("invalid"))
    );
    let events_url = resumed["events_url"].as_str().unwrap().to_owned();
    put_bytes(&events_url, events.clone()).await;

    // Missing a part, or a stale upload id.
    let (st, _) = dev
        .post(
            &complete,
            json!({"upload_id": upload_id, "parts": &part_list[..2]}),
        )
        .await;
    assert_eq!(st, 400);
    let (st, v) = dev
        .post(&complete, json!({"upload_id": "stale", "parts": part_list}))
        .await;
    assert_eq!(
        (st, v["error"].as_str()),
        (StatusCode::NOT_FOUND, Some("upload_expired"))
    );

    // Parts in any order.
    part_list.reverse();
    let (st, v) = dev
        .post(
            &complete,
            json!({"upload_id": upload_id, "parts": part_list}),
        )
        .await;
    assert_eq!(st, 202, "{v}");
    assert_eq!(v["state"], "uploaded");

    let v = wait_state(&dev, sid, 0, "verified").await;
    assert_eq!(v["error"], Value::Null);
    assert_eq!(v["error_code"], Value::Null);

    // Verified copies exist; the uploaded originals are gone.
    let storage = &srv.state.storage;
    let s = sid;
    assert_eq!(
        storage
            .head_size(&verified_segment_key(s, 0, upload_id))
            .await
            .unwrap(),
        Some(data.len() as u64)
    );
    assert!(storage
        .head_size(&verified_events_key(s, 0, upload_id))
        .await
        .unwrap()
        .is_some());
    // The verifier commits its verdict first and deletes the originals right
    // after, so "verified" can be read a moment before they are gone.
    for key in [segment_key(s, 0), events_key(s, 0)] {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while storage.head_size(&key).await.unwrap().is_some() {
            assert!(
                std::time::Instant::now() < deadline,
                "the uploaded original {key} is still there 10 s after the verdict"
            );
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    }

    // An old presigned URL can still write to the upload key, but nothing
    // is served from there.
    let forged = br#"{"forged":true}"#.to_vec();
    let mut padded = forged.clone();
    padded.resize(events.len(), b' ');
    put_bytes(&events_url, padded).await;

    // complete and start are idempotent afterwards.
    let (st, v) = dev
        .post(&complete, json!({"upload_id": "whatever", "parts": []}))
        .await;
    assert_eq!(
        (st, v["state"].as_str()),
        (StatusCode::ACCEPTED, Some("verified"))
    );
    let (st, v) = dev.post(&up, start_body(&info, &events, 5 * MIB)).await;
    assert_eq!(st, 200);
    assert_eq!(v["already_uploaded"], true);
    assert_eq!(v["video_parts"], json!([]));
    // A different file for the same index conflicts.
    let mut other = info.clone();
    other.sha256 = sha(b"something else");
    let (st, v) = dev.post(&up, start_body(&other, &events, 5 * MIB)).await;
    assert_eq!(
        (st, v["error"].as_str()),
        (StatusCode::CONFLICT, Some("conflict"))
    );
    // So does a different events file once the bytes are in.
    let (st, _) = dev
        .post(&up, start_body(&info, b"other events\n", 5 * MIB))
        .await;
    assert_eq!(st, 409);
    // A tombstone for a segment the server holds is ignored.
    assert_eq!(dev.tombstone(sid, 0, 9).await, 204);
    let (_, v) = dev.get(&format!("/v1/sessions/{sid}/segments/0")).await;
    assert_eq!(v["state"], "verified");

    // The events route serves the verified copy as a JSON array.
    let (st, v) = viewer
        .get(&format!("/v1/sessions/{sid}/segments/0/events"))
        .await;
    assert_eq!(st, 200);
    assert_eq!(v.as_array().unwrap().len(), 2, "{v}");
    assert_eq!(v[1]["type"], "key");

    // Playlist while recording: EVENT, constant header, no ENDLIST.
    let r = viewer
        .get_raw(&format!("/v1/sessions/{sid}/playlist.m3u8"))
        .await;
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()["content-type"], "application/vnd.apple.mpegurl");
    assert_eq!(r.headers()["cache-control"], "no-store");
    let m3u8 = r.text().await.unwrap();
    assert!(!m3u8.contains("#EXT-X-ENDLIST"));
    let report = scan(&mut Cursor::new(&data)).unwrap();
    let lines: Vec<&str> = m3u8.lines().collect();
    assert_eq!(
        &lines[..5],
        &[
            "#EXTM3U",
            "#EXT-X-VERSION:7",
            "#EXT-X-TARGETDURATION:12",
            "#EXT-X-MEDIA-SEQUENCE:0",
            "#EXT-X-PLAYLIST-TYPE:EVENT",
        ]
    );
    assert_eq!(
        lines[5],
        format!(
            "#EXT-X-MAP:URI=\"segments/0/media\",BYTERANGE=\"{}@0\"",
            report.init_len
        )
    );
    for (i, f) in report.fragments.iter().enumerate() {
        assert_eq!(lines[6 + i * 3], "#EXTINF:2.000000,");
        assert_eq!(
            lines[7 + i * 3],
            format!("#EXT-X-BYTERANGE:{}@{}", f.len, f.offset)
        );
        assert_eq!(lines[8 + i * 3], "segments/0/media");
    }
    assert_eq!(lines.len(), 6 + 3 * report.fragments.len());
    // Polls are byte-identical: no expiring URLs in the playlist.
    assert_eq!(viewer.playlist(sid).await, m3u8);

    // The media route redirects to a fresh presigned URL of the verified
    // copy, which serves the byte ranges the playlist names.
    let r = viewer
        .get_raw(&format!("/v1/sessions/{sid}/segments/0/media"))
        .await;
    assert_eq!(r.status(), 302);
    assert_eq!(r.headers()["cache-control"], "no-store");
    let location = r.headers()["location"].to_str().unwrap().to_owned();
    assert!(location.contains("verified/"), "{location}");
    let f = &report.fragments[1];
    let r = reqwest::Client::new()
        .get(&location)
        .header(
            "range",
            format!("bytes={}-{}", f.offset, f.offset + f.len - 1),
        )
        .send()
        .await
        .unwrap();
    assert!(r.status().is_success(), "{}", r.status());
    let body = r.bytes().await.unwrap();
    assert_eq!(
        &body[..],
        &data[f.offset as usize..(f.offset + f.len) as usize]
    );
    // Unknown or unverified segments have no media.
    assert_eq!(
        viewer
            .get(&format!("/v1/sessions/{sid}/segments/1/media"))
            .await
            .0,
        404
    );

    // Stop the session with its segment count: ENDLIST appears.
    assert_eq!(
        dev.set_state(sid, json!({"state": "stopped", "segment_count": 1}))
            .await,
        204
    );
    let text = viewer.playlist(sid).await;
    assert_eq!(text, format!("{m3u8}#EXT-X-ENDLIST\n"));

    // Session detail.
    let (st, d) = viewer.get(&format!("/v1/sessions/{sid}")).await;
    assert_eq!(st, 200);
    assert_eq!(d["state"], "stopped");
    assert_eq!(d["segments"][0]["state"], "verified");
    assert_eq!(d["segments"][0]["fragment_count"], 3);
    assert_eq!(d["segments"][0]["width"], 1920);
    assert_eq!(d["meta"]["fps"], 30);
    assert_eq!(d["segment_counts"]["verified"], 1);
    assert_eq!(d["verified_duration_hns"], info.duration_hns);
    assert!(d["playlist_url"]
        .as_str()
        .unwrap()
        .ends_with("/playlist.m3u8"));
    srv.stop().await;
}

#[tokio::test]
async fn checksum_mismatch_fails_then_reupload_succeeds() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let (_, token) = srv.enroll("A").await;
    let dev = Api::new(&srv, &token);
    let sid = SessionId::new();
    dev.register(sid).await;

    let (data, info) = segment(sid, 0, 2, 1000);
    let events = events_jsonl();
    let up = format!("/v1/sessions/{sid}/segments/0/uploads");
    let complete = format!("/v1/sessions/{sid}/segments/0/complete");

    // Upload bytes that differ from what the client hashed (bit flip in
    // the last fragment's payload).
    let mut corrupt = data.clone();
    let n = corrupt.len();
    corrupt[n - 10] ^= 0xff;
    let (st, start) = dev.post(&up, start_body(&info, &events, 5 * MIB)).await;
    assert_eq!(st, 200);
    let (upload_id, parts) = upload_all(&start, &corrupt, &events).await;
    let (st, _) = dev
        .post(&complete, json!({"upload_id": upload_id, "parts": parts}))
        .await;
    assert_eq!(st, 202);
    let v = wait_state(&dev, sid, 0, "failed").await;
    assert_eq!(v["error_code"], "checksum_mismatch", "{v}");
    assert!(v["error"].as_str().unwrap().contains("video sha256"), "{v}");
    // The rejected copy is not kept.
    assert!(srv
        .state
        .storage
        .head_size(&verified_segment_key(sid, 0, &upload_id))
        .await
        .unwrap()
        .is_none());
    let rejected = upload_id.clone();
    // complete on a failed segment asks for a new upload.
    let (st, _) = dev
        .post(&complete, json!({"upload_id": upload_id, "parts": parts}))
        .await;
    assert_eq!(st, 409);

    // A new start after `failed` begins a fresh upload, and may replace the
    // events registration too.
    let events2 = b"{\"t_hns\":1,\"type\":\"key\"}\n".to_vec();
    let (st, again) = dev.post(&up, start_body(&info, &events2, 5 * MIB)).await;
    assert_eq!(st, 200);
    assert_ne!(again["upload_id"], start["upload_id"]);
    let (upload_id, parts) = upload_all(&again, &data, &events2).await;
    let (st, _) = dev
        .post(&complete, json!({"upload_id": upload_id, "parts": parts}))
        .await;
    assert_eq!(st, 202);
    let v = wait_state(&dev, sid, 0, "verified").await;
    assert_eq!(v["error_code"], Value::Null);

    // Verified copies are kept per upload, so cleaning up after the
    // rejected upload, however late, cannot remove the accepted one.
    let storage = &srv.state.storage;
    assert_ne!(
        verified_segment_key(sid, 0, &rejected),
        verified_segment_key(sid, 0, &upload_id)
    );
    segcap_server::verify::delete_verified_copies(&srv.state, sid, 0, &rejected).await;
    assert_eq!(
        storage
            .head_size(&verified_segment_key(sid, 0, &upload_id))
            .await
            .unwrap(),
        Some(data.len() as u64)
    );
    assert!(storage
        .head_size(&verified_events_key(sid, 0, &upload_id))
        .await
        .unwrap()
        .is_some());
    // A verdict for the rejected upload no longer applies to the row.
    let stale = segcap_server::verify::mark_failed(
        &srv.state.db,
        sid.0,
        0,
        Some(&rejected),
        segcap_server::verify::FailCode::Malformed,
        "stale",
    )
    .await
    .unwrap();
    assert_eq!(stale, None);
    let viewer = Api::viewer(&srv);
    let resp = viewer
        .get_raw(&format!("/v1/sessions/{sid}/segments/0/media"))
        .await;
    assert_eq!(resp.status(), StatusCode::FOUND);
}

#[tokio::test]
async fn pending_registration_can_be_replaced() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let (_, token) = srv.enroll("A").await;
    let dev = Api::new(&srv, &token);
    let sid = SessionId::new();
    dev.register(sid).await;
    let (data, info) = segment(sid, 0, 1, 1000);
    let up = format!("/v1/sessions/{sid}/segments/0/uploads");

    let (st, first) = dev
        .post(&up, start_body(&info, &events_jsonl(), 5 * MIB))
        .await;
    assert_eq!(st, 200);
    // Same video, new events file: the multipart upload is kept.
    let events2 = b"{\"t_hns\":5}\n".to_vec();
    let (st, second) = dev.post(&up, start_body(&info, &events2, 5 * MIB)).await;
    assert_eq!(st, 200, "{second}");
    assert_eq!(second["upload_id"], first["upload_id"]);
    let (upload_id, parts) = upload_all(&second, &data, &events2).await;
    let (st, _) = dev
        .post(
            &format!("/v1/sessions/{sid}/segments/0/complete"),
            json!({"upload_id": upload_id, "parts": parts}),
        )
        .await;
    assert_eq!(st, 202);
    wait_state(&dev, sid, 0, "verified").await;
}

#[tokio::test]
async fn events_file_mismatch_and_bad_container_fail() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let (_, token) = srv.enroll("A").await;
    let dev = Api::new(&srv, &token);
    let sid = SessionId::new();
    dev.register(sid).await;
    let events = events_jsonl();

    // Segment 0: events file content differs from its declared hash.
    let (data, info) = segment(sid, 0, 1, 500);
    let (_, start) = dev
        .post(
            &format!("/v1/sessions/{sid}/segments/0/uploads"),
            start_body(&info, &events, 5 * MIB),
        )
        .await;
    let mut other_events = events.clone();
    other_events[5] = b'9';
    let (upload_id, parts) = upload_all(&start, &data, &other_events).await;
    dev.post(
        &format!("/v1/sessions/{sid}/segments/0/complete"),
        json!({"upload_id": upload_id, "parts": parts}),
    )
    .await;
    let v = wait_state(&dev, sid, 0, "failed").await;
    assert_eq!(v["error_code"], "checksum_mismatch");
    assert!(
        v["error"].as_str().unwrap().contains("events sha256"),
        "{v}"
    );

    // Segment 1: correct hashes but not an fMP4.
    let junk = vec![7u8; 4096];
    let info = SegmentInfo {
        session_id: sid,
        index: 1,
        start_hns: 0,
        duration_hns: 0,
        size_bytes: junk.len() as u64,
        sha256: sha(&junk),
        recovered: false,
    };
    dev.upload(&junk, &info, &events).await;
    let v = wait_state(&dev, sid, 1, "failed").await;
    assert_eq!(v["error_code"], "malformed");
    assert!(v["error"].as_str().unwrap().contains("probe failed"), "{v}");

    // Segment 2: a valid file whose timing disagrees with its info.
    let (data, mut info) = segment(sid, 2, 1, 500);
    info.duration_hns += 10_000_000;
    dev.upload(&data, &info, &events).await;
    let v = wait_state(&dev, sid, 2, "failed").await;
    assert_eq!(v["error_code"], "malformed");
}

#[tokio::test]
async fn upload_request_validation() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let (_, token) = srv.enroll("A").await;
    let dev = Api::new(&srv, &token);
    let sid = SessionId::new();
    dev.register(sid).await;
    let (_, info) = segment(sid, 0, 1, 100);
    let events = events_jsonl();
    let up = format!("/v1/sessions/{sid}/segments/0/uploads");

    let (st, v) = dev.post(&up, start_body(&info, &events, MIB)).await;
    assert_eq!(
        (st, v["error"].as_str()),
        (StatusCode::BAD_REQUEST, Some("invalid"))
    );
    let mut wrong = info.clone();
    wrong.index = 1;
    assert_eq!(
        dev.post(&up, start_body(&wrong, &events, 5 * MIB)).await.0,
        400
    );
    let mut wrong = info.clone();
    wrong.sha256 = "xyz".into();
    assert_eq!(
        dev.post(&up, start_body(&wrong, &events, 5 * MIB)).await.0,
        400
    );
    let (st, _) = dev.post(&up, json!({"info": info})).await;
    assert_eq!(st, 400);
    // Times over the caps: 1 hour of duration, 10 years of start.
    use segcap_server::verify::{MAX_SEGMENT_DURATION_HNS, MAX_START_HNS};
    for (start, duration) in [
        (0, MAX_SEGMENT_DURATION_HNS + 1),
        (0, 9_000_000_000_000_000_000),
        (0, i64::MAX),
        (MAX_START_HNS + 1, 0),
        (i64::MAX, 0),
        (-1, 0),
        (0, -1),
    ] {
        let mut wrong = info.clone();
        wrong.start_hns = start;
        wrong.duration_hns = duration;
        let (st, v) = dev.post(&up, start_body(&wrong, &events, 5 * MIB)).await;
        assert_eq!(
            (st, v["error"].as_str()),
            (StatusCode::BAD_REQUEST, Some("invalid")),
            "start {start} duration {duration}: {v}"
        );
    }
    // Nothing was registered by the rejected requests.
    let (st, _) = dev.get(&format!("/v1/sessions/{sid}/segments/0")).await;
    assert_eq!(st, 404);
    // The caps themselves are accepted.
    let mut edge = info.clone();
    edge.start_hns = MAX_START_HNS;
    edge.duration_hns = MAX_SEGMENT_DURATION_HNS;
    let (st, v) = dev.post(&up, start_body(&edge, &events, 5 * MIB)).await;
    assert_eq!(st, 200, "{v}");
    // Unknown session.
    let other = SessionId::new();
    let mut i2 = info.clone();
    i2.session_id = other;
    let (st, v) = dev
        .post(
            &format!("/v1/sessions/{other}/segments/0/uploads"),
            start_body(&i2, &events, 5 * MIB),
        )
        .await;
    assert_eq!(
        (st, v["error"].as_str()),
        (StatusCode::NOT_FOUND, Some("not_found"))
    );
    // complete without a start.
    let (st, _) = dev
        .post(
            &format!("/v1/sessions/{sid}/segments/5/complete"),
            json!({"upload_id": "x", "parts": []}),
        )
        .await;
    assert_eq!(st, 404);
    // Unknown route keeps the error shape.
    let (st, v) = dev.get("/v1/nope").await;
    assert_eq!(
        (st, v["error"].as_str()),
        (StatusCode::NOT_FOUND, Some("not_found"))
    );
}

#[tokio::test]
async fn events_are_idempotent_and_segment_lost_is_a_tombstone() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let (_, token) = srv.enroll("A").await;
    let dev = Api::new(&srv, &token);
    let viewer = Api::viewer(&srv);
    let sid = SessionId::new();
    dev.register(sid).await;
    let ev = format!("/v1/sessions/{sid}/events");

    for _ in 0..3 {
        let (st, _) = dev
            .post(&ev, json!({"kind": "crash_recovered", "detail": {"segments": 2}, "client_event_id": 42}))
            .await;
        assert_eq!(st, 204);
    }
    let (st, _) = dev
        .post(&ev, json!({"kind": "segment_lost", "detail": {"index": 0, "reason": "disk full"}, "client_event_id": 43}))
        .await;
    assert_eq!(st, 204);
    // segment_lost without an index is invalid.
    let (st, _) = dev
        .post(
            &ev,
            json!({"kind": "segment_lost", "detail": {}, "client_event_id": 44}),
        )
        .await;
    assert_eq!(st, 400);

    let (_, d) = viewer.get(&format!("/v1/sessions/{sid}")).await;
    let events = d["events"].as_array().unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["client_event_id"], 42);
    assert_eq!(events[0]["detail"]["segments"], 2);

    let v = wait_state(&dev, sid, 0, "lost").await;
    assert_eq!(v["error"], "disk full");
    // Uploading a lost segment conflicts.
    let (_, info) = segment(sid, 0, 1, 100);
    let (st, _) = dev
        .post(
            &format!("/v1/sessions/{sid}/segments/0/uploads"),
            start_body(&info, &events_jsonl(), 5 * MIB),
        )
        .await;
    assert_eq!(st, 409);
    // Nothing is listed until a verified segment follows the gap.
    assert!(!viewer.playlist(sid).await.contains("#EXT-X-GAP"));

    // A tombstone for a pending segment aborts its multipart upload.
    let (_, info2) = segment(sid, 2, 1, 100);
    let (st, start2) = dev
        .post(
            &format!("/v1/sessions/{sid}/segments/2/uploads"),
            start_body(&info2, &events_jsonl(), 5 * MIB),
        )
        .await;
    assert_eq!(st, 200);
    let upload2 = start2["upload_id"].as_str().unwrap();
    assert!(srv
        .state
        .storage
        .upload_alive(&segment_key(sid, 2), upload2)
        .await
        .unwrap());
    assert_eq!(dev.tombstone(sid, 2, 50).await, 204);
    wait_state(&dev, sid, 2, "lost").await;
    let (st, _) = try_put(start2["video_parts"][0]["url"].as_str().unwrap(), {
        let mut v = vec![0u8; info2.size_bytes as usize];
        v[0] = 1;
        v
    })
    .await;
    assert!(
        !st.is_success(),
        "part accepted after the upload was aborted"
    );

    // Segment 1 verified after a lost segment 0: the leading gap appears,
    // with segment 1's map declared before it.
    let (data, info) = segment(sid, 1, 2, 500);
    dev.upload(&data, &info, &events_jsonl()).await;
    wait_state(&dev, sid, 1, "verified").await;
    let text = viewer.playlist(sid).await;
    let map = text.find("#EXT-X-MAP:URI=\"segments/1/media\"").unwrap();
    let gap = text.find("#EXT-X-GAP\n#EXTINF:4.000000,").unwrap();
    assert!(map < gap, "{text}");
    assert_eq!(text.matches("#EXT-X-GAP").count(), 1, "{text}");
    assert!(!text.contains("#EXT-X-DISCONTINUITY"));
    let gap_hns: Option<i64> =
        sqlx::query_scalar("SELECT gap_hns FROM segments WHERE session_id = $1 AND idx = 0")
            .bind(sid.0)
            .fetch_one(&srv.state.db)
            .await
            .unwrap();
    assert_eq!(gap_hns, Some(40_000_000), "gap fixed at first publication");

    // Segment 2 is a trailing gap: listed once the session ends.
    assert_eq!(
        dev.set_state(sid, json!({"state": "stopped", "segment_count": 3}))
            .await,
        204
    );
    let done = viewer.playlist(sid).await;
    assert!(done.starts_with(&text), "append-only\n{text}\n{done}");
    assert!(
        done.ends_with("gap-000002-0.mp4\n#EXT-X-ENDLIST\n"),
        "{done}"
    );
}

/// Rows written before the duration cap existed (or by any other path) may
/// hold absurd durations. The playlist must stay small and answer at once.
#[tokio::test]
async fn playlist_is_bounded_whatever_the_stored_durations() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let (_, token) = srv.enroll("A").await;
    let dev = Api::new(&srv, &token);
    let viewer = Api::viewer(&srv);
    let sid = SessionId::new();
    dev.register(sid).await;
    let events = events_jsonl();

    // Segment 0 verified; 1 and 2 registered, then lost.
    let (data, info) = segment(sid, 0, 1, 500);
    dev.upload(&data, &info, &events).await;
    wait_state(&dev, sid, 0, "verified").await;
    for i in 1..=2u32 {
        let (_, info) = segment(sid, i, 1, 500);
        let (st, v) = dev
            .post(
                &format!("/v1/sessions/{sid}/segments/{i}/uploads"),
                start_body(&info, &events, 5 * MIB),
            )
            .await;
        assert_eq!(st, 200, "{v}");
    }
    sqlx::query("UPDATE segments SET duration_hns = $2 WHERE session_id = $1 AND idx = 1")
        .bind(sid.0)
        .bind(i64::MAX)
        .execute(&srv.state.db)
        .await
        .unwrap();
    sqlx::query("UPDATE segments SET duration_hns = $2 WHERE session_id = $1 AND idx = 2")
        .bind(sid.0)
        .bind(9_000_000_000_000_000_000i64)
        .execute(&srv.state.db)
        .await
        .unwrap();
    assert_eq!(dev.tombstone(sid, 1, 1).await, 204);
    assert_eq!(dev.tombstone(sid, 2, 2).await, 204);
    assert_eq!(
        dev.set_state(sid, json!({"state": "stopped", "segment_count": 3}))
            .await,
        204
    );

    let t = std::time::Instant::now();
    let text = viewer.playlist(sid).await;
    assert!(t.elapsed() < std::time::Duration::from_secs(5));
    assert!(text.len() < 64 * 1024, "{} bytes", text.len());
    assert!(text.ends_with("#EXT-X-ENDLIST\n"));
    // One hour each: 360 pieces of 10 s.
    assert_eq!(text.matches("#EXT-X-GAP").count(), 720);
    let gaps: Vec<(i32, Option<i64>)> =
        sqlx::query_as("SELECT idx, gap_hns FROM segments WHERE session_id = $1 ORDER BY idx")
            .bind(sid.0)
            .fetch_all(&srv.state.db)
            .await
            .unwrap();
    let hour = segcap_server::playlist::MAX_GAP_HNS;
    assert_eq!(gaps, vec![(0, None), (1, Some(hour)), (2, Some(hour))]);
    assert_eq!(viewer.playlist(sid).await, text, "stable once published");
}

/// hls.js sends `Range` (and the bearer token) on fragment requests, so the
/// preflight must allow both.
#[tokio::test]
async fn cors_preflight_allows_range() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let sid = SessionId::new();
    let resp = reqwest::Client::new()
        .request(
            reqwest::Method::OPTIONS,
            srv.url(&format!("/v1/sessions/{sid}/segments/0/media")),
        )
        .header("origin", "https://dashboard.example")
        .header("access-control-request-method", "GET")
        .header("access-control-request-headers", "authorization,range")
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success(), "{}", resp.status());
    let allowed = resp.headers()["access-control-allow-headers"]
        .to_str()
        .unwrap()
        .to_ascii_lowercase();
    assert!(allowed.contains("range"), "{allowed}");
    assert!(allowed.contains("authorization"), "{allowed}");
}

#[tokio::test]
async fn starting_an_upload_while_storage_is_unreachable_is_503_with_retry_after() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let (_, token) = srv.enroll("A").await;
    let dev = Api::new(&srv, &token);
    let sid = SessionId::new();
    dev.register(sid).await;
    let events = events_jsonl();
    // Segment 0 gets a multipart upload while storage is up, so that its
    // second start is a resume (which asks storage whether the upload is
    // still alive); segment 1 is new (which asks storage for an upload).
    let (_, info0) = segment(sid, 0, 1, 1_000);
    let (_, info1) = segment(sid, 1, 1, 1_000);
    let up0 = format!("/v1/sessions/{sid}/segments/0/uploads");
    let up1 = format!("/v1/sessions/{sid}/segments/1/uploads");
    let (st, v) = dev.post(&up0, start_body(&info0, &events, 5 * MIB)).await;
    assert_eq!(st, 200, "{v}");

    srv.cut_storage();
    for (up, info) in [(&up0, &info0), (&up1, &info1)] {
        let resp = dev
            .http
            .post(format!("{}{up}", dev.base))
            .bearer_auth(&dev.token)
            .json(&start_body(info, &events, 5 * MIB))
            .send()
            .await
            .expect("request");
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE, "{up}");
        let retry_after: u32 = resp.headers()[reqwest::header::RETRY_AFTER]
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!(retry_after > 0);
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["error"], "unavailable", "{body}");
    }
}
