//! Bounded reads, verification priority and recovery, events integrity,
//! stale copy cleanup, readiness and metrics.

mod common;

use common::*;
use segcap_core::model::SessionId;
use segcap_server::config::Limits;
use segcap_server::jobs;
use segcap_server::storage::{segment_key, verified_events_key, verified_segment_key};
use segcap_server::testing::{TestOptions, TestServer};
use segcap_server::verify::{clean_stale_copies, sweep_stale_copies, verify_segment, Verdict};
use serde_json::{json, Value};

/// A segment as the session detail shows it.
async fn seg_view(srv: &TestServer, sid: SessionId, index: u32) -> Value {
    let (st, d) = Api::viewer(srv).get(&format!("/v1/sessions/{sid}")).await;
    assert_eq!(st, 200, "{d}");
    d["segments"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["index"] == index)
        .cloned()
        .unwrap_or_else(|| panic!("segment {index} not in {d}"))
}

async fn put_object(srv: &TestServer, key: &str) {
    let st = &srv.state.storage;
    st.client()
        .put_object()
        .bucket(st.bucket())
        .key(key)
        .body(b"leftover".to_vec().into())
        .send()
        .await
        .unwrap();
}

async fn no_workers() -> Option<TestServer> {
    TestServer::start_with(TestOptions {
        verify_workers: 0,
        ..Default::default()
    })
    .await
}

#[tokio::test]
async fn session_detail_and_events_are_bounded() {
    let Some(srv) = no_workers().await else {
        return;
    };
    let (_, token) = srv.enroll("A").await;
    let dev = Api::new(&srv, &token);
    let viewer = Api::viewer(&srv);
    let sid = SessionId::new();
    dev.register(sid).await;
    sqlx::query(
        "INSERT INTO session_events (session_id, client_event_id, kind, detail)
         SELECT $1, g, 'note', jsonb_build_object('n', g) FROM generate_series(1, 1205) g",
    )
    .bind(sid.0)
    .execute(&srv.state.db)
    .await
    .unwrap();
    sqlx::query("UPDATE sessions SET event_count = 1205 WHERE id = $1")
        .bind(sid.0)
        .execute(&srv.state.db)
        .await
        .unwrap();

    // The detail carries the newest 1000, oldest first, and the total.
    let (st, d) = viewer.get(&format!("/v1/sessions/{sid}")).await;
    assert_eq!(st, 200);
    let events = d["events"].as_array().unwrap();
    assert_eq!(events.len(), 1000);
    assert_eq!(d["events_total"], 1205);
    assert_eq!(events[0]["client_event_id"], 206);
    assert_eq!(events[999]["client_event_id"], 1205);

    // The paged route reaches all of them, newest first, without repeats.
    let path = format!("/v1/sessions/{sid}/events");
    let mut seen = Vec::new();
    let mut before: Option<i64> = None;
    loop {
        let q = match before {
            Some(b) => format!("{path}?limit=500&before={b}"),
            None => format!("{path}?limit=500"),
        };
        let (st, v) = viewer.get(&q).await;
        assert_eq!(st, 200, "{v}");
        for e in v["events"].as_array().unwrap() {
            seen.push(e["client_event_id"].as_i64().unwrap());
        }
        match v["next_before"].as_i64() {
            Some(b) => before = Some(b),
            None => break,
        }
    }
    assert_eq!(seen, (1..=1205).rev().collect::<Vec<i64>>());
    let (_, v) = viewer.get(&path).await;
    assert_eq!(v["events"].as_array().unwrap().len(), 200);
    for q in ["?limit=0", "?limit=1001"] {
        assert_eq!(viewer.get(&format!("{path}{q}")).await.0, 400);
    }
    assert_eq!(dev.get(&path).await.0, 401);
    assert_eq!(
        viewer
            .get(&format!("/v1/sessions/{}/events", SessionId::new()))
            .await
            .0,
        404
    );
    srv.stop().await;
}

/// The device list and a session's segment rows are paged: no response
/// grows with the fleet or with the length of a session.
/// A page of devices behind a cursor starts its index scan at the cursor
/// instead of reading the index from the top and skipping: the cursor is
/// the index condition on `devices_created`, not a filter.
#[tokio::test]
async fn a_device_page_behind_a_cursor_starts_at_the_cursor() {
    let Some(srv) = no_workers().await else {
        return;
    };
    for i in 0..5 {
        srv.enroll(&format!("D{i}")).await;
    }
    let mut tx = srv.state.db.begin().await.unwrap();
    // Five rows fit in one heap page, where any plan is as good as any
    // other. Ask for the plan the planner picks for a table of size.
    for off in ["enable_seqscan", "enable_sort", "enable_bitmapscan"] {
        sqlx::query(sqlx::AssertSqlSafe(format!("SET LOCAL {off} = off")))
            .execute(&mut *tx)
            .await
            .unwrap();
    }
    let explain = |with_cursor: bool| {
        format!(
            "EXPLAIN {}",
            segcap_server::api::read::devices_page_sql(with_cursor)
        )
    };
    let behind: Vec<(String,)> = sqlx::query_as(sqlx::AssertSqlSafe(explain(true)))
        .bind(chrono::Utc::now())
        .bind(uuid::Uuid::now_v7())
        .bind(3i64)
        .fetch_all(&mut *tx)
        .await
        .unwrap();
    let plan = behind
        .iter()
        .map(|l| l.0.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(plan.contains("devices_created"), "{plan}");
    let cond = plan
        .lines()
        .find(|l| l.contains("Index Cond:"))
        .unwrap_or_else(|| panic!("the cursor is not an index condition:\n{plan}"));
    assert!(cond.contains("ROW(created_at, id) <"), "{plan}");
    assert!(!plan.contains("Filter:"), "{plan}");

    let first: Vec<(String,)> = sqlx::query_as(sqlx::AssertSqlSafe(explain(false)))
        .bind(3i64)
        .fetch_all(&mut *tx)
        .await
        .unwrap();
    let plan = first
        .iter()
        .map(|l| l.0.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(plan.contains("devices_created"), "{plan}");
    assert!(!plan.contains("Sort"), "{plan}");
    tx.rollback().await.unwrap();
    srv.stop().await;
}

#[tokio::test]
async fn devices_and_segment_rows_are_paged() {
    let Some(srv) = no_workers().await else {
        return;
    };
    let viewer = Api::viewer(&srv);
    let mut tokens = Vec::new();
    for i in 0..5 {
        tokens.push(srv.enroll(&format!("D{i}")).await);
    }
    // Two of them have been seen; the others never.
    let dev = Api::new(&srv, &tokens[3].1);
    let other = Api::new(&srv, &tokens[1].1);
    let sid = SessionId::new();
    dev.register(sid).await;
    other.register(SessionId::new()).await;

    let mut names = Vec::new();
    let mut after: Option<String> = None;
    let mut pages = 0;
    loop {
        let q = match &after {
            Some(a) => format!("/v1/devices?limit=2&after={a}"),
            None => "/v1/devices?limit=2".to_owned(),
        };
        let (st, v) = viewer.get(&q).await;
        assert_eq!(st, 200, "{v}");
        let page = v["devices"].as_array().unwrap();
        assert!(page.len() <= 2);
        for d in page {
            assert!(d["watermark"]["sessions_behind"].is_i64(), "{d}");
            names.push(d["name"].as_str().unwrap().to_owned());
        }
        pages += 1;
        match v["next_after"].as_str() {
            Some(a) => after = Some(a.to_owned()),
            None => break,
        }
        // Heartbeats that arrive between two page requests move nothing:
        // no device is listed twice or left out. (Paged on `last_seen_at`,
        // D0 would jump ahead of the cursor here and never be listed.)
        if pages == 1 {
            let late = Api::new(&srv, &tokens[0].1);
            assert_eq!(late.post("/v1/heartbeat", json!({})).await.0, 204);
        }
    }
    assert_eq!(pages, 3);
    // Most recently enrolled first: the order is on what never changes
    // for a device, not on when it was last seen.
    assert_eq!(names, ["D4", "D3", "D2", "D1", "D0"]);
    let (_, v) = viewer.get("/v1/devices").await;
    assert_eq!(v["devices"].as_array().unwrap().len(), 5);
    assert!(v["next_after"].is_null());
    for q in ["?limit=0", "?limit=501", "?after=nonsense", "?after=1.2.3"] {
        assert_eq!(viewer.get(&format!("/v1/devices{q}")).await.0, 400, "{q}");
    }

    // 1203 segment rows.
    sqlx::query(
        "INSERT INTO segments (session_id, idx, state, sha256, size_bytes)
         SELECT $1, g, 'pending', repeat('ab', 32), 1000 + g FROM generate_series(0, 1202) g",
    )
    .bind(sid.0)
    .execute(&srv.state.db)
    .await
    .unwrap();
    let (st, d) = viewer.get(&format!("/v1/sessions/{sid}")).await;
    assert_eq!(st, 200);
    let embedded = d["segments"].as_array().unwrap();
    assert_eq!(embedded.len(), 500);
    assert_eq!(embedded[499]["index"], 499);
    assert_eq!(d["segments_next_from"], 500);
    assert_eq!(d["segment_counts"]["total"], 1203);

    // The paged route reaches every row, in order, for the viewer and
    // for the device that owns the session.
    let path = format!("/v1/sessions/{sid}/segments");
    for api in [&viewer, &dev] {
        let mut seen = Vec::new();
        let mut from = Some(0u64);
        while let Some(f) = from {
            let (st, v) = api.get(&format!("{path}?from={f}&limit=400")).await;
            assert_eq!(st, 200, "{v}");
            assert_eq!(v["session_id"], sid.to_string());
            assert_eq!(v["device_id"], tokens[3].0.to_string());
            let page = v["segments"].as_array().unwrap();
            assert!(page.len() <= 400);
            for s in page {
                assert_eq!(s["state"], "pending");
                assert_eq!(s["sha256"], "ab".repeat(32));
                // No events file registered for these rows.
                assert!(s["events_sha256"].is_null() && s["events_size"].is_null());
                seen.push(s["index"].as_u64().unwrap());
            }
            from = v["next_from"].as_u64();
        }
        assert_eq!(seen, (0..1203).collect::<Vec<u64>>());
    }
    let (_, v) = viewer.get(&path).await;
    assert_eq!(v["segments"].as_array().unwrap().len(), 200);
    assert_eq!(v["next_from"], 200);
    let (_, v) = viewer.get(&format!("{path}?from=1200")).await;
    assert_eq!(v["segments"].as_array().unwrap().len(), 3);
    assert!(v["next_from"].is_null());
    for q in ["?limit=0", "?limit=1001", "?from=1000000"] {
        assert_eq!(viewer.get(&format!("{path}{q}")).await.0, 400, "{q}");
    }
    assert_eq!(other.get(&path).await.0, 403, "another device's session");
    assert_eq!(
        viewer
            .get(&format!("/v1/sessions/{}/segments", SessionId::new()))
            .await
            .0,
        404
    );
    srv.stop().await;
}

#[tokio::test]
async fn playlist_pages_start_at_a_verified_segment() {
    let Some(srv) = no_workers().await else {
        return;
    };
    let (_, token) = srv.enroll("A").await;
    let dev = Api::new(&srv, &token);
    let viewer = Api::viewer(&srv);
    let sid = SessionId::new();
    dev.register(sid).await;
    for i in [0u32, 1, 3, 4] {
        let (data, info) = segment(sid, i, 2, 300);
        dev.upload(&data, &info, &events_jsonl()).await;
        assert_eq!(
            verify_segment(&srv.state, sid.0, i).await.unwrap(),
            Verdict::Verified
        );
    }
    assert_eq!(dev.tombstone(sid, 2, 1).await, 204);
    let path = format!("/v1/sessions/{sid}/playlist.m3u8");
    let whole = viewer.get_raw(&path).await;
    assert_eq!(whole.status(), 200);
    assert!(whole.headers().get("x-segcap-next-from").is_none());
    let whole = whole.text().await.unwrap();
    // Eight fragments and one gap entry for the lost segment.
    assert_eq!(whole.matches("#EXTINF").count(), 9);
    assert_eq!(whole.matches("#EXT-X-GAP").count(), 1);

    // A later page is a playlist of its own that starts at that segment.
    let page = viewer.get_raw(&format!("{path}?from=3")).await;
    assert_eq!(page.status(), 200);
    let page = page.text().await.unwrap();
    assert_eq!(page.matches("#EXTINF").count(), 4);
    assert!(page.contains("#EXT-X-MAP"));
    assert!(!page.contains("#EXT-X-GAP"), "{page}");
    // Every media line of the page is in the whole playlist too.
    for line in page.lines().filter(|l| l.starts_with("#EXT-X-BYTERANGE")) {
        assert!(whole.contains(line));
    }
    // A lost or unknown index cannot start a page.
    for q in ["?from=2", "?from=9", "?from=x"] {
        assert_eq!(
            viewer.get_raw(&format!("{path}{q}")).await.status(),
            400,
            "{q}"
        );
    }
    srv.stop().await;
}

#[tokio::test]
async fn live_sessions_verify_first_and_devices_take_turns() {
    let Some(srv) = no_workers().await else {
        return;
    };
    let (_, ta) = srv.enroll("A").await;
    let (_, tb) = srv.enroll("B").await;
    let (a, b) = (Api::new(&srv, &ta), Api::new(&srv, &tb));
    let (old_a, live_a, live_b) = (SessionId::new(), SessionId::new(), SessionId::new());
    for (api, sid) in [(&a, old_a), (&a, live_a), (&b, live_b)] {
        api.register(sid).await;
    }
    assert_eq!(a.set_state(old_a, json!({"state": "stopped"})).await, 204);
    // A's backlog first, then a burst from A's live session, then B's.
    for (api, sid, indexes) in [
        (&a, old_a, vec![0u32, 1]),
        (&a, live_a, vec![0, 1, 2]),
        (&b, live_b, vec![0, 1]),
    ] {
        for i in indexes {
            let (data, info) = segment(sid, i, 1, 300);
            api.upload(&data, &info, &events_jsonl()).await;
        }
    }
    let mut order = Vec::new();
    while let Some(job) = jobs::claim(&srv.state.db).await.unwrap() {
        let p: jobs::VerifyPayload = serde_json::from_value(job.payload.clone()).unwrap();
        order.push((p.session_id, p.index));
    }
    let name = |s: uuid::Uuid| match s {
        s if s == old_a.0 => "old_a",
        s if s == live_a.0 => "live_a",
        _ => "live_b",
    };
    let got: Vec<(&str, u32)> = order.iter().map(|&(s, i)| (name(s), i)).collect();
    // Live work before the backlog; within live, the two devices alternate
    // even though A queued everything first.
    assert_eq!(
        got,
        vec![
            ("live_a", 0),
            ("live_b", 0),
            ("live_a", 1),
            ("live_b", 1),
            ("live_a", 2),
            ("old_a", 0),
            ("old_a", 1),
        ]
    );
    srv.stop().await;
}

#[tokio::test]
async fn verifies_from_the_copy_when_the_original_is_gone() {
    let Some(srv) = no_workers().await else {
        return;
    };
    let (_, token) = srv.enroll("A").await;
    let dev = Api::new(&srv, &token);
    let sid = SessionId::new();
    dev.register(sid).await;
    let (data, info) = segment(sid, 0, 1, 300);
    let start = dev.upload(&data, &info, &events_jsonl()).await;
    let upload_id = start["upload_id"].as_str().unwrap();
    assert_eq!(
        verify_segment(&srv.state, sid.0, 0).await.unwrap(),
        Verdict::Verified
    );
    // A verifier that copied everything and then died before recording
    // its verdict, after which the original was removed: the row is still
    // `uploaded`, only the copies exist.
    sqlx::query("UPDATE segments SET state = 'uploaded', verified_at = NULL WHERE session_id = $1")
        .bind(sid.0)
        .execute(&srv.state.db)
        .await
        .unwrap();
    let st = &srv.state.storage;
    st.try_delete(&segment_key(sid, 0)).await.unwrap();
    st.try_delete(&segcap_server::storage::events_key(sid, 0))
        .await
        .unwrap();
    assert!(st.head_size(&segment_key(sid, 0)).await.unwrap().is_none());
    assert!(st
        .head_size(&verified_segment_key(sid, 0, upload_id))
        .await
        .unwrap()
        .is_some());
    assert_eq!(
        verify_segment(&srv.state, sid.0, 0).await.unwrap(),
        Verdict::Verified
    );
    let v = seg_view(&srv, sid, 0).await;
    assert_eq!(v["state"], "verified");
    assert_eq!(v["events_count"], 2);
    srv.stop().await;
}

#[tokio::test]
async fn tombstones_are_exempt_from_the_events_quota() {
    let Some(srv) = TestServer::start_with(TestOptions {
        verify_workers: 0,
        limits: Limits {
            max_events_per_session: 3,
            ..Default::default()
        },
        ..Default::default()
    })
    .await
    else {
        return;
    };
    let (_, token) = srv.enroll("A").await;
    let dev = Api::new(&srv, &token);
    let viewer = Api::viewer(&srv);
    let sid = SessionId::new();
    dev.register(sid).await;
    let path = format!("/v1/sessions/{sid}/events");
    for i in 1..=3 {
        let (st, _) = dev
            .post(
                &path,
                json!({"kind": "note", "detail": {}, "client_event_id": i}),
            )
            .await;
        assert_eq!(st, 204);
    }
    let (st, v) = dev
        .post(
            &path,
            json!({"kind": "note", "detail": {}, "client_event_id": 4}),
        )
        .await;
    assert_eq!(st, 429, "{v}");
    // The tombstone still lands, twice over, and moves the watermark.
    assert_eq!(dev.tombstone(sid, 0, 5).await, 204);
    assert_eq!(dev.tombstone(sid, 0, 5).await, 204);
    assert_eq!(dev.tombstone(sid, 1, 6).await, 204);
    let (_, w) = viewer.get(&format!("/v1/sessions/{sid}/watermark")).await;
    assert_eq!(w["final_through"], 2);
    assert_eq!(w["lost_in_prefix"], 2);
    // The log itself stayed within the quota.
    let (_, d) = viewer.get(&format!("/v1/sessions/{sid}")).await;
    assert_eq!(d["events_total"], 3);
    srv.stop().await;
}

async fn upload_with(dev: &Api, sid: SessionId, index: u32, events: &[u8], extra: Value) -> Value {
    let (data, info) = segment(sid, index, 1, 300);
    let base = format!("/v1/sessions/{sid}/segments/{index}");
    let mut body = start_body(&info, events, 5 * 1024 * 1024);
    for (k, v) in extra.as_object().unwrap() {
        body[k] = v.clone();
    }
    let (st, start) = dev.post(&format!("{base}/uploads"), body).await;
    if st != 200 {
        return json!({"status": st.as_u16(), "body": start});
    }
    let (upload_id, parts) = upload_all(&start, &data, events).await;
    let (st, v) = dev
        .post(
            &format!("{base}/complete"),
            json!({"upload_id": upload_id, "parts": parts}),
        )
        .await;
    assert_eq!(st, 202, "{v}");
    start
}

#[tokio::test]
async fn events_integrity_is_recorded_not_guessed() {
    let Some(srv) = no_workers().await else {
        return;
    };
    let (_, token) = srv.enroll("A").await;
    let dev = Api::new(&srv, &token);
    let sid = SessionId::new();
    dev.register(sid).await;
    let good = events_jsonl();
    let torn = b"{\"t_hns\":1,\"type\":\"key\"}\n{\"t_hns\":2,\"ty".to_vec();
    let cases: Vec<(Vec<u8>, Value, i64, &str)> = vec![
        // An old client: the verifier counts, and calls it ok.
        (good.clone(), json!({}), 2, "ok"),
        (
            good.clone(),
            json!({"events_count": 2, "events_status": "ok"}),
            2,
            "ok",
        ),
        // No events file was ever written: said so, not an empty "ok".
        (
            Vec::new(),
            json!({"events_count": 0, "events_status": "missing"}),
            0,
            "missing",
        ),
        (
            Vec::new(),
            json!({"events_count": 0, "events_status": "paused"}),
            0,
            "paused",
        ),
        (
            good.clone(),
            json!({"events_count": 2, "events_status": "dropped:7"}),
            2,
            "dropped:7",
        ),
        // The count the recorder journaled does not match the bytes.
        (
            good.clone(),
            json!({"events_count": 3, "events_status": "ok"}),
            2,
            "count_mismatch",
        ),
        // A torn last line: the video is kept, the damage is named.
        (torn, json!({"events_count": 1}), 1, "invalid:1"),
    ];
    for (i, (events, extra, count, status)) in cases.iter().enumerate() {
        let i = i as u32;
        upload_with(&dev, sid, i, events, extra.clone()).await;
        assert_eq!(
            verify_segment(&srv.state, sid.0, i).await.unwrap(),
            Verdict::Verified,
            "case {i}"
        );
        let v = seg_view(&srv, sid, i).await;
        assert_eq!(v["events_count"], *count, "case {i}: {v}");
        assert_eq!(v["events_status"], *status, "case {i}: {v}");
        // The row names the very bytes that were verified, in the detail
        // and in the range read a device confirms its local file with.
        assert_eq!(v["events_sha256"], sha(events), "case {i}: {v}");
        assert_eq!(v["events_size"], events.len(), "case {i}: {v}");
        let (st, page) = dev
            .get(&format!("/v1/sessions/{sid}/segments?from={i}&limit=1"))
            .await;
        assert_eq!(st, 200, "{page}");
        let row = &page["segments"][0];
        assert_eq!(row["index"], i);
        assert_eq!(row["events_sha256"], sha(events), "case {i}: {row}");
        assert_eq!(row["events_size"], events.len(), "case {i}: {row}");
        assert_eq!(row["events_status"], *status, "case {i}: {row}");
        assert_eq!(row["events_count"], *count, "case {i}: {row}");
    }
    // A client cannot claim the verifier's own words.
    for bad in ["invalid:1", "count_mismatch", "fine"] {
        let r = upload_with(&dev, sid, 20, &good, json!({"events_status": bad})).await;
        assert_eq!(r["status"], 400, "{bad}: {r}");
    }
    srv.stop().await;
}

#[tokio::test]
async fn copies_of_replaced_uploads_are_deleted() {
    let Some(srv) = no_workers().await else {
        return;
    };
    let (_, token) = srv.enroll("A").await;
    let dev = Api::new(&srv, &token);
    let sid = SessionId::new();
    dev.register(sid).await;
    let st = &srv.state.storage;

    // First upload: the bytes do not match what was declared.
    let (data, mut info) = segment(sid, 0, 1, 300);
    let good_sha = info.sha256.clone();
    info.sha256 = sha(b"something else");
    let first = dev.upload(&data, &info, &events_jsonl()).await;
    let first_id = first["upload_id"].as_str().unwrap().to_owned();
    assert!(matches!(
        verify_segment(&srv.state, sid.0, 0).await.unwrap(),
        Verdict::Failed(_)
    ));
    // Leftovers of that upload under verified/, as a verifier that lost a
    // race would leave them.
    let (old_v, old_e) = (
        verified_segment_key(sid, 0, &first_id),
        verified_events_key(sid, 0, &first_id),
    );
    put_object(&srv, &old_v).await;
    put_object(&srv, &old_e).await;

    // The client uploads again; the row now holds a new upload id and
    // remembers the old one.
    info.sha256 = good_sha;
    let second = dev.upload(&data, &info, &events_jsonl()).await;
    let second_id = second["upload_id"].as_str().unwrap().to_owned();
    assert_ne!(first_id, second_id);
    let stale: Vec<String> =
        sqlx::query_scalar("SELECT stale_uploads FROM segments WHERE session_id = $1")
            .bind(sid.0)
            .fetch_one(&srv.state.db)
            .await
            .unwrap();
    assert_eq!(stale, vec![first_id.clone()]);

    // Verification of the new upload cleans up behind itself.
    assert_eq!(
        verify_segment(&srv.state, sid.0, 0).await.unwrap(),
        Verdict::Verified
    );
    assert!(st.head_size(&old_v).await.unwrap().is_none());
    assert!(st.head_size(&old_e).await.unwrap().is_none());
    assert!(st
        .head_size(&verified_segment_key(sid, 0, &second_id))
        .await
        .unwrap()
        .is_some());
    let stale: Vec<String> =
        sqlx::query_scalar("SELECT stale_uploads FROM segments WHERE session_id = $1")
            .bind(sid.0)
            .fetch_one(&srv.state.db)
            .await
            .unwrap();
    assert!(stale.is_empty());

    // The sweep finds what an interrupted cleanup left, and never touches
    // the copies being served.
    put_object(&srv, &old_v).await;
    sqlx::query("UPDATE segments SET stale_uploads = $2 WHERE session_id = $1")
        .bind(sid.0)
        .bind(vec![first_id.clone(), second_id.clone()])
        .execute(&srv.state.db)
        .await
        .unwrap();
    assert_eq!(sweep_stale_copies(&srv.state, 64).await.unwrap(), 1);
    assert!(st.head_size(&old_v).await.unwrap().is_none());
    assert!(st
        .head_size(&verified_segment_key(sid, 0, &second_id))
        .await
        .unwrap()
        .is_some());
    assert_eq!(sweep_stale_copies(&srv.state, 64).await.unwrap(), 0);
    assert_eq!(clean_stale_copies(&srv.state, sid.0, 0).await.unwrap(), 0);
    // The recording still plays.
    let viewer = Api::viewer(&srv);
    assert!(viewer.playlist(sid).await.contains("#EXTINF"));
    srv.stop().await;
}

#[tokio::test]
async fn readiness_and_metrics() {
    let Some(srv) = TestServer::start_with(TestOptions {
        verify_workers: 0,
        metrics_token: Some("metrics-token-0123456789".into()),
        ..Default::default()
    })
    .await
    else {
        return;
    };
    let (_, token) = srv.enroll("A").await;
    let dev = Api::new(&srv, &token);
    let viewer = Api::viewer(&srv);
    // Readiness needs no token and checks the database and the bucket.
    let r = reqwest::get(format!("{}/readyz", srv.base_url))
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let v: Value = r.json().await.unwrap();
    assert_eq!(v, json!({"ready": true, "postgres": "ok", "bucket": "ok"}));

    let sid = SessionId::new();
    dev.register(sid).await;
    let (data, info) = segment(sid, 0, 1, 300);
    dev.upload(&data, &info, &events_jsonl()).await;
    let (data, mut info) = segment(sid, 1, 1, 300);
    info.sha256 = sha(b"not this");
    dev.upload(&data, &info, &events_jsonl()).await;

    let metrics = |token: Option<&'static str>| {
        let url = format!("{}/metrics", srv.base_url);
        async move {
            let mut req = reqwest::Client::new().get(url);
            if let Some(t) = token {
                req = req.bearer_auth(t);
            }
            let r = req.send().await.unwrap();
            (r.status().as_u16(), r.text().await.unwrap())
        }
    };
    assert_eq!(metrics(None).await.0, 401);
    assert_eq!(metrics(Some("wrong")).await.0, 401);
    let (st, _) = {
        let url = format!("{}/metrics", srv.base_url);
        let r = reqwest::Client::new()
            .get(url)
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        (r.status().as_u16(), ())
    };
    assert_eq!(st, 401, "a device token is not enough");
    let (st, text) = metrics(Some("metrics-token-0123456789")).await;
    assert_eq!(st, 200);
    assert!(text.contains("segcap_verify_queue_depth 2\n"), "{text}");
    assert!(text.contains("segcap_segments_verified_total 0\n"));

    assert_eq!(
        verify_segment(&srv.state, sid.0, 0).await.unwrap(),
        Verdict::Verified
    );
    assert!(matches!(
        verify_segment(&srv.state, sid.0, 1).await.unwrap(),
        Verdict::Failed(_)
    ));
    assert_eq!(viewer.get("/v1/sessions").await.0, 200);
    let url = format!("{}/metrics", srv.base_url);
    let text = reqwest::Client::new()
        .get(url)
        .bearer_auth(&viewer.token)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    for want in [
        "segcap_segments_verified_total 1\n",
        "segcap_segments_failed_total{code=\"checksum_mismatch\"} 1\n",
        "segcap_segments_failed_total{code=\"malformed\"} 0\n",
        "segcap_watermark_advances_total 1\n",
        "segcap_verify_queue_oldest_age_seconds ",
        "segcap_http_requests_total{method=\"GET\",route=\"/v1/sessions\",status=\"200\"} 1\n",
        "segcap_http_requests_total{method=\"POST\",route=\"/v1/sessions/{session_id}/segments/{index}/complete\",status=\"202\"} 2\n",
        "# TYPE segcap_http_requests_total counter\n",
    ] {
        assert!(text.contains(want), "missing {want:?} in:\n{text}");
    }
    // No request path with ids in it leaks into the labels.
    assert!(!text.contains(&sid.to_string()));
    srv.stop().await;
}
