//! Ownership, input caps and quotas: every way a device could reach
//! another device's data or make the server do unbounded work.

mod common;

use common::*;
use reqwest::StatusCode;
use segcap_core::model::SessionId;
use segcap_server::config::{Limits, SEGMENT_BYTES_CEILING};
use segcap_server::testing::{TestOptions, TestServer};
use serde_json::{json, Value};

#[tokio::test]
async fn devices_cannot_touch_each_others_sessions() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let (_, ta) = srv.enroll("A").await;
    let (_, tb) = srv.enroll("B").await;
    let a = Api::new(&srv, &ta);
    let b = Api::new(&srv, &tb);
    let sid = SessionId::new();
    a.register(sid).await;
    let p = format!("/v1/sessions/{sid}");
    let (data, info) = segment(sid, 0, 1, 500);
    let events = events_jsonl();

    let denied: Vec<(&str, String, Value)> = vec![
        ("PUT", p.clone(), json!(meta(sid))),
        ("POST", format!("{p}/state"), json!({"state": "stopped"})),
        (
            "POST",
            format!("{p}/events"),
            json!({"kind": "x", "client_event_id": 1}),
        ),
        (
            "POST",
            format!("{p}/events"),
            json!({"kind": "segment_lost", "detail": {"index": 0}, "client_event_id": 2}),
        ),
        (
            "POST",
            format!("{p}/segments/0/uploads"),
            start_body(&info, &events, 5 * MIB),
        ),
        (
            "POST",
            format!("{p}/segments/0/complete"),
            json!({"upload_id": "x", "parts": []}),
        ),
        ("GET", format!("{p}/segments/0"), Value::Null),
    ];
    for (method, path, body) in &denied {
        let m = reqwest::Method::from_bytes(method.as_bytes()).unwrap();
        let body = (!body.is_null()).then(|| body.clone());
        let (st, v) = b.call(m, path, body).await;
        assert_eq!(
            (st, v["error"].as_str()),
            (StatusCode::FORBIDDEN, Some("forbidden")),
            "B {method} {path}"
        );
    }

    // A's upload still works and B's attempts left no trace.
    a.upload(&data, &info, &events).await;
    wait_state(&a, sid, 0, "verified").await;
    let (_, d) = Api::viewer(&srv).get(&p).await;
    assert_eq!(d["state"], "recording");
    assert_eq!(d["events"], json!([]));

    // A heartbeat naming a foreign session updates only the sender.
    let (st, _) = b
        .post(
            "/v1/heartbeat",
            json!({"session_id": sid, "backlog_segments": 9}),
        )
        .await;
    assert_eq!(st, 204);
    let hb: Option<Value> = sqlx::query_scalar("SELECT last_heartbeat FROM sessions WHERE id = $1")
        .bind(sid.0)
        .fetch_one(&srv.state.db)
        .await
        .unwrap();
    assert_eq!(hb, None);
}

#[tokio::test]
async fn indexes_and_sizes_are_validated_before_any_work() {
    let Some(srv) = TestServer::start_with(TestOptions {
        limits: Limits {
            max_segment_bytes: SEGMENT_BYTES_CEILING,
            ..Limits::default()
        },
        ..Default::default()
    })
    .await
    else {
        return;
    };
    let (_, token) = srv.enroll("A").await;
    let dev = Api::new(&srv, &token);
    let sid = SessionId::new();
    dev.register(sid).await;
    let p = format!("/v1/sessions/{sid}");
    let (_, info) = segment(sid, 0, 1, 100);
    let events = events_jsonl();

    // Indexes beyond 999 999 (including ones that do not fit an i32) are
    // rejected on every route, before anything is created.
    for idx in [1_000_000u64, 2_147_483_648, 3_000_000_000, 4_294_967_295] {
        let mut i = info.clone();
        i.index = idx.min(u32::MAX as u64) as u32;
        let (st, v) = dev
            .post(
                &format!("{p}/segments/{idx}/uploads"),
                start_body(&i, &events, 5 * MIB),
            )
            .await;
        assert_eq!(
            (st, v["error"].as_str()),
            (StatusCode::BAD_REQUEST, Some("invalid")),
            "{idx}"
        );
        assert_eq!(dev.get(&format!("{p}/segments/{idx}")).await.0, 400);
        assert_eq!(dev.tombstone(sid, idx, idx as i64).await, 400);
    }
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM segments")
        .fetch_one(&srv.state.db)
        .await
        .unwrap();
    assert_eq!(rows, 0);

    // Sizes over the caps: 413 limit_exceeded.
    let up = format!("{p}/segments/0/uploads");
    let mut big = info.clone();
    big.size_bytes = SEGMENT_BYTES_CEILING + 1;
    let (st, v) = dev
        .post(&up, start_body(&big, &events, 5 * 1024 * MIB))
        .await;
    assert_eq!(
        (st, v["error"].as_str()),
        (StatusCode::PAYLOAD_TOO_LARGE, Some("limit_exceeded"))
    );
    // More than 1000 parts.
    let mut many = info.clone();
    many.size_bytes = SEGMENT_BYTES_CEILING;
    let (st, v) = dev.post(&up, start_body(&many, &events, 5 * MIB)).await;
    assert_eq!(
        (st, v["error"].as_str()),
        (StatusCode::PAYLOAD_TOO_LARGE, Some("limit_exceeded")),
        "{v}"
    );
    let mut body = start_body(&info, &events, 5 * MIB);
    body["events_size_bytes"] = json!(1u64 << 40);
    let (st, v) = dev.post(&up, body).await;
    assert_eq!(
        (st, v["error"].as_str()),
        (StatusCode::PAYLOAD_TOO_LARGE, Some("limit_exceeded"))
    );
    let uploads: i64 = sqlx::query_scalar("SELECT count(*) FROM segments")
        .fetch_one(&srv.state.db)
        .await
        .unwrap();
    assert_eq!(uploads, 0, "rejected starts create nothing");

    // Oversized event details and request bodies.
    let ev = format!("{p}/events");
    let (st, v) = dev
        .post(
            &ev,
            json!({"kind": "k", "detail": {"a": "x".repeat(20 * 1024)}, "client_event_id": 2}),
        )
        .await;
    assert_eq!(
        (st, v["error"].as_str()),
        (StatusCode::PAYLOAD_TOO_LARGE, Some("limit_exceeded"))
    );
    let (st, v) = dev
        .post(
            &ev,
            json!({"kind": "k", "detail": {"a": "x".repeat(300 * 1024)}, "client_event_id": 3}),
        )
        .await;
    assert_eq!(
        (st, v["error"].as_str()),
        (StatusCode::PAYLOAD_TOO_LARGE, Some("limit_exceeded"))
    );
}

#[tokio::test]
async fn verifier_rejects_files_over_the_caps() {
    let Some(srv) = TestServer::start_with(TestOptions {
        limits: Limits {
            max_segment_bytes: 100_000,
            ..Limits::default()
        },
        ..Default::default()
    })
    .await
    else {
        return;
    };
    let (_, token) = srv.enroll("A").await;
    let dev = Api::new(&srv, &token);
    let sid = SessionId::new();
    dev.register(sid).await;

    let (data, info) = segment(sid, 0, 1, 500);
    let start = dev.upload(&data, &info, &events_jsonl()).await;
    assert_eq!(start["already_uploaded"], false);
    wait_state(&dev, sid, 0, "verified").await;

    // A fragment longer than the playlist's target duration: one 13 s
    // fragment (390 samples of 1/30 s).
    let long = segcap_server::mp4scan::synth::simple_segment(1, 390, 10, 0);
    let r = segcap_server::mp4scan::scan(&mut std::io::Cursor::new(&long)).unwrap();
    let info = segcap_core::model::SegmentInfo {
        session_id: sid,
        index: 1,
        start_hns: r.fragments[0].start_hns,
        duration_hns: r.duration_hns(),
        size_bytes: long.len() as u64,
        sha256: sha(&long),
        recovered: false,
    };
    dev.upload(&long, &info, &events_jsonl()).await;
    let v = wait_state(&dev, sid, 1, "failed").await;
    assert_eq!(v["error_code"], "limit_exceeded", "{v}");
}

#[tokio::test]
async fn per_device_quotas() {
    let Some(srv) = TestServer::start_with(TestOptions {
        limits: Limits {
            max_sessions_per_day: 2,
            max_segments_per_session: 2,
            max_events_per_session: 3,
            ..Limits::default()
        },
        ..Default::default()
    })
    .await
    else {
        return;
    };
    let (_, token) = srv.enroll("A").await;
    let dev = Api::new(&srv, &token);
    let s1 = SessionId::new();
    let s2 = SessionId::new();
    dev.register(s1).await;
    dev.register(s2).await;
    let s3 = SessionId::new();
    let (st, v) = dev
        .put(&format!("/v1/sessions/{s3}"), json!(meta(s3)))
        .await;
    assert_eq!(
        (st, v["error"].as_str()),
        (StatusCode::TOO_MANY_REQUESTS, Some("limit_exceeded"))
    );
    // Retrying an existing registration is not a new session.
    dev.register(s1).await;
    // Another device has its own quota.
    let (_, other) = srv.enroll("B").await;
    Api::new(&srv, &other).register(s3).await;

    // Segment indexes 0 and 1 only.
    let (_, info) = segment(s1, 2, 1, 100);
    let (st, v) = dev
        .post(
            &format!("/v1/sessions/{s1}/segments/2/uploads"),
            start_body(&info, &events_jsonl(), 5 * MIB),
        )
        .await;
    assert_eq!(
        (st, v["error"].as_str()),
        (StatusCode::TOO_MANY_REQUESTS, Some("limit_exceeded"))
    );
    assert_eq!(dev.tombstone(s1, 2, 1).await, 429);

    // Three events per session; retries of stored events still succeed.
    let ev = format!("/v1/sessions/{s1}/events");
    for id in 10..13 {
        let (st, _) = dev
            .post(&ev, json!({"kind": "k", "client_event_id": id}))
            .await;
        assert_eq!(st, 204);
    }
    let (st, v) = dev
        .post(&ev, json!({"kind": "k", "client_event_id": 13}))
        .await;
    assert_eq!(
        (st, v["error"].as_str()),
        (StatusCode::TOO_MANY_REQUESTS, Some("limit_exceeded"))
    );
    let (st, _) = dev
        .post(&ev, json!({"kind": "k", "client_event_id": 12}))
        .await;
    assert_eq!(st, 204);
}

#[tokio::test]
async fn concurrent_starts_share_one_upload() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let (_, token) = srv.enroll("A").await;
    let sid = SessionId::new();
    Api::new(&srv, &token).register(sid).await;
    let (_, info) = segment(sid, 0, 1, 1000);
    let body = start_body(&info, &events_jsonl(), 5 * MIB);
    let path = format!("/v1/sessions/{sid}/segments/0/uploads");
    let tasks: Vec<_> = (0..8)
        .map(|_| {
            let api = Api::new(&srv, &token);
            let (path, body) = (path.clone(), body.clone());
            tokio::spawn(async move { api.post(&path, body).await })
        })
        .collect();
    let mut ids = Vec::new();
    for t in tasks {
        let (st, v) = t.await.unwrap();
        assert_eq!(st, 200, "{v}");
        ids.push(v["upload_id"].as_str().unwrap().to_owned());
    }
    let stored: String =
        sqlx::query_scalar("SELECT upload_id FROM segments WHERE session_id = $1 AND idx = 0")
            .bind(sid.0)
            .fetch_one(&srv.state.db)
            .await
            .unwrap();
    // Everyone ends up with the stored upload.
    assert!(ids.iter().all(|i| *i == stored), "{ids:?} vs {stored}");
}

#[tokio::test]
async fn overload_is_refused_with_503() {
    let Some(srv) = TestServer::start_with(TestOptions {
        limits: Limits {
            max_concurrent_requests: 1,
            ..Limits::default()
        },
        ..Default::default()
    })
    .await
    else {
        return;
    };
    // Hold the only slot.
    let permit = srv
        .state
        .request_slots
        .clone()
        .acquire_owned()
        .await
        .unwrap();
    let (st, v) = Api::viewer(&srv).get("/v1/sessions").await;
    assert_eq!(
        (st, v["error"].as_str()),
        (StatusCode::SERVICE_UNAVAILABLE, Some("unavailable"))
    );
    drop(permit);
    assert_eq!(Api::viewer(&srv).get("/v1/sessions").await.0, 200);
}
