//! The processed watermark: advancing, long polling, the feed, auth.

mod common;

use common::*;
use reqwest::StatusCode;
use segcap_core::model::SessionId;
use segcap_server::jobs;
use segcap_server::testing::{TestOptions, TestServer};
use segcap_server::verify::{verify_segment, Verdict};
use segcap_server::watermark;
use segcap_server::AppState;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

async fn no_workers() -> Option<TestServer> {
    TestServer::start_with(TestOptions {
        verify_workers: 0,
        ..Default::default()
    })
    .await
}

/// Register a session and upload segments `indexes` (one 2 s fragment
/// each), leaving them `uploaded`.
async fn upload_segments(dev: &Api, sid: SessionId, indexes: &[u32]) {
    for &i in indexes {
        let (data, info) = segment(sid, i, 1, 300);
        dev.upload(&data, &info, &events_jsonl()).await;
    }
}

async fn wm(api: &Api, sid: SessionId) -> Value {
    let (st, v) = api.get(&format!("/v1/sessions/{sid}/watermark")).await;
    assert_eq!(st, 200, "{v}");
    v
}

async fn verify(srv: &TestServer, sid: SessionId, index: u32) {
    assert_eq!(
        verify_segment(&srv.state, sid.0, index).await.unwrap(),
        Verdict::Verified,
        "segment {index}"
    );
}

const SEG_HNS: i64 = 20_000_000;

#[tokio::test]
async fn advances_only_over_a_contiguous_final_prefix() {
    let Some(srv) = no_workers().await else {
        return;
    };
    let (device_id, token) = srv.enroll("A").await;
    let dev = Api::new(&srv, &token);
    let viewer = Api::viewer(&srv);
    let sid = SessionId::new();
    dev.register(sid).await;

    // Nothing yet: blocked on index 0, which the server has never seen.
    let v = wm(&viewer, sid).await;
    assert_eq!(v["final_through"], 0);
    assert_eq!(v["watermark_hns"], 0);
    assert_eq!(v["advanced_at"], Value::Null);
    assert_eq!(v["complete"], false);
    assert_eq!(v["device_id"], device_id.to_string());
    assert_eq!(v["blocked_on"]["index"], 0);
    assert_eq!(v["blocked_on"]["state"], "absent");
    assert_eq!(v["blocked_on"]["since"], Value::Null);

    upload_segments(&dev, sid, &[0, 1, 2, 3, 4, 5]).await;
    let v = wm(&viewer, sid).await;
    assert_eq!(v["blocked_on"]["state"], "uploaded");
    assert!(v["blocked_on"]["since"].is_string());

    for i in 0..4 {
        verify(&srv, sid, i).await;
        let v = wm(&viewer, sid).await;
        assert_eq!(v["final_through"], i + 1);
        assert_eq!(v["watermark_hns"], i64::from(i + 1) * SEG_HNS);
    }
    let before = wm(&viewer, sid).await;

    // 5 verifies before 4: the watermark does not move, and says why.
    verify(&srv, sid, 5).await;
    let v = wm(&viewer, sid).await;
    assert_eq!(v["final_through"], 4);
    assert_eq!(v["watermark_hns"], 4 * SEG_HNS);
    assert_eq!(v["advanced_at"], before["advanced_at"]);
    assert_eq!(v["blocked_on"]["index"], 4);
    assert_eq!(v["blocked_on"]["state"], "uploaded");

    // 4 arrives: the watermark jumps over both.
    verify(&srv, sid, 4).await;
    let v = wm(&viewer, sid).await;
    assert_eq!(v["final_through"], 6);
    assert_eq!(v["lost_in_prefix"], 0);
    assert_eq!(v["watermark_hns"], 6 * SEG_HNS);
    assert_ne!(v["advanced_at"], before["advanced_at"]);
    assert_eq!(v["state"], "recording");
    assert_eq!(v["complete"], false);
    assert_eq!(v["blocked_on"]["index"], 6);
    assert_eq!(v["blocked_on"]["state"], "absent");

    // Complete only once the session ended and declared its count.
    assert_eq!(dev.set_state(sid, json!({"state": "stopped"})).await, 204);
    let v = wm(&viewer, sid).await;
    assert_eq!(v["complete"], false);
    assert_eq!(
        dev.set_state(sid, json!({"state": "stopped", "segment_count": 6}))
            .await,
        204
    );
    let v = wm(&viewer, sid).await;
    assert_eq!(v["complete"], true);
    assert_eq!(v["segment_count"], 6);
    assert_eq!(v["blocked_on"], Value::Null);

    // The same numbers are in the session summary, the detail and the
    // device list.
    let (_, list) = viewer.get("/v1/sessions").await;
    let s = &list["sessions"][0];
    assert_eq!(s["final_through"], 6);
    assert_eq!(s["watermark_hns"], 6 * SEG_HNS);
    assert_eq!(s["lost_in_prefix"], 0);
    assert_eq!(s["stale"], false);
    assert_eq!(s["watermark_at"], v["advanced_at"]);
    let (_, d) = viewer.get(&format!("/v1/sessions/{sid}")).await;
    assert_eq!(d["final_through"], 6);
    let (_, devices) = viewer.get("/v1/devices").await;
    let w = &devices["devices"][0]["watermark"];
    assert_eq!(w["sessions_behind"], 0);
    assert_eq!(w["oldest_incomplete"], Value::Null);
    assert_eq!(w["lag_seconds"], 0.0);
    srv.stop().await;
}

#[tokio::test]
async fn tombstones_and_burial_move_or_block_the_watermark() {
    let Some(srv) = no_workers().await else {
        return;
    };
    let (_, token) = srv.enroll("A").await;
    let dev = Api::new(&srv, &token);
    let viewer = Api::viewer(&srv);
    let sid = SessionId::new();
    dev.register(sid).await;

    // 0 verified, 1 never arrives, 2 and 3 verified behind it.
    upload_segments(&dev, sid, &[0, 2, 3, 4]).await;
    for i in [0, 2, 3] {
        verify(&srv, sid, i).await;
    }
    let v = wm(&viewer, sid).await;
    assert_eq!(v["final_through"], 1);
    assert_eq!(v["blocked_on"]["index"], 1);
    assert_eq!(v["blocked_on"]["state"], "absent");

    // The tombstone for 1 is final: the watermark moves over 1, 2 and 3 in
    // the tombstone's own transaction.
    assert_eq!(dev.tombstone(sid, 1, 1).await, 204);
    let v = wm(&viewer, sid).await;
    assert_eq!(v["final_through"], 4);
    assert_eq!(v["lost_in_prefix"], 1);
    assert_eq!(v["watermark_hns"], 4 * SEG_HNS);
    let moved_at = v["advanced_at"].clone();
    // A repeated tombstone changes nothing.
    assert_eq!(dev.tombstone(sid, 1, 1).await, 204);
    assert_eq!(dev.tombstone(sid, 1, 2).await, 204);
    assert_eq!(wm(&viewer, sid).await["advanced_at"], moved_at);

    // Segment 4's verification keeps crashing its worker until the job is
    // buried: `failed` is not final, so the watermark stays and names the
    // blocker with its error code.
    let db = &srv.state.db;
    // The segments verified by hand above still have their queued jobs.
    sqlx::query("DELETE FROM jobs WHERE (payload->>'index')::INT <> 4")
        .execute(db)
        .await
        .unwrap();
    for _ in 0..5 {
        let job = jobs::claim(db).await.unwrap().expect("claimable");
        sqlx::query("UPDATE jobs SET locked_until = now() - interval '1 second' WHERE id = $1")
            .bind(job.id)
            .execute(db)
            .await
            .unwrap();
    }
    assert_eq!(jobs::bury_crashed(&srv.state).await.unwrap(), 1);
    let v = wm(&viewer, sid).await;
    assert_eq!(v["final_through"], 4);
    assert_eq!(v["blocked_on"]["index"], 4);
    assert_eq!(v["blocked_on"]["state"], "failed");
    assert_eq!(v["blocked_on"]["error_code"], "malformed");
    assert_eq!(v["advanced_at"], moved_at);

    // The client gives the segment up: a trailing tombstone ends the wait.
    assert_eq!(dev.tombstone(sid, 4, 3).await, 204);
    let v = wm(&viewer, sid).await;
    assert_eq!(v["final_through"], 5);
    assert_eq!(v["lost_in_prefix"], 2);
    // Still the end of the last verified segment (3), not of a lost one.
    assert_eq!(v["watermark_hns"], 4 * SEG_HNS);

    // A tombstone the server ignores (the bytes are in) moves nothing.
    upload_segments(&dev, sid, &[5]).await;
    assert_eq!(dev.tombstone(sid, 5, 4).await, 204);
    let v = wm(&viewer, sid).await;
    assert_eq!(v["final_through"], 5);
    assert_eq!(v["blocked_on"]["state"], "uploaded");
    srv.stop().await;
}

#[tokio::test]
async fn monotonic_and_complete_under_concurrent_verifiers() {
    // Part 1: verdicts for every segment land at the same time, straight
    // through `verify_segment`. Without the session lock two neighbours
    // could each miss the other's row and leave the watermark short.
    let Some(srv) = no_workers().await else {
        return;
    };
    let (_, token) = srv.enroll("A").await;
    let dev = Api::new(&srv, &token);
    let viewer = Api::viewer(&srv);
    let sid = SessionId::new();
    dev.register(sid).await;
    let n = 16u32;
    upload_segments(&dev, sid, &(0..n).collect::<Vec<_>>()).await;
    let tasks: Vec<_> = (0..n)
        .rev()
        .map(|i| {
            let state = srv.state.clone();
            tokio::spawn(async move { verify_segment(&state, sid.0, i).await.unwrap() })
        })
        .collect();
    for t in tasks {
        assert_eq!(t.await.unwrap(), Verdict::Verified);
    }
    let v = wm(&viewer, sid).await;
    assert_eq!(v["final_through"], n);
    assert_eq!(v["watermark_hns"], i64::from(n) * SEG_HNS);
    srv.stop().await;

    // Part 2: several real workers, segments uploaded out of order, and a
    // reader that must never see the watermark go backwards.
    let Some(srv) = TestServer::start_with(TestOptions {
        verify_workers: 4,
        ..Default::default()
    })
    .await
    else {
        return;
    };
    let (_, token) = srv.enroll("B").await;
    let dev = Arc::new(Api::new(&srv, &token));
    let viewer = Api::viewer(&srv);
    let sid = SessionId::new();
    dev.register(sid).await;
    let n = 24u32;
    // Interleaved from both ends: 23, 0, 22, 1, ...
    let order: Vec<u32> = (0..n / 2).flat_map(|i| [n - 1 - i, i]).collect();
    let uploader = tokio::spawn({
        let dev = dev.clone();
        async move { upload_segments(&dev, sid, &order).await }
    });
    let deadline = Instant::now() + Duration::from_secs(60);
    let (mut last_ft, mut last_hns, mut last_at) = (0u64, 0i64, String::new());
    loop {
        let v = wm(&viewer, sid).await;
        let ft = v["final_through"].as_u64().unwrap();
        let hns = v["watermark_hns"].as_i64().unwrap();
        let at = v["advanced_at"].as_str().unwrap_or("").to_owned();
        assert!(ft >= last_ft, "final_through went back: {last_ft} -> {ft}");
        assert!(hns >= last_hns, "watermark_hns went back");
        assert!(at >= last_at, "advanced_at went back");
        if ft > last_ft {
            assert_ne!(at, last_at, "advanced without a new advanced_at");
        }
        (last_ft, last_hns, last_at) = (ft, hns, at);
        if ft == u64::from(n) {
            break;
        }
        assert!(Instant::now() < deadline, "stuck at {ft} of {n}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    uploader.await.unwrap();
    assert_eq!(last_hns, i64::from(n) * SEG_HNS);
    // The stored value agrees with a recount from the segment rows.
    let verified: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM segments WHERE session_id = $1 AND state = 'verified'",
    )
    .bind(sid.0)
    .fetch_one(&srv.state.db)
    .await
    .unwrap();
    assert_eq!(verified, i64::from(n));
    srv.stop().await;
}

#[tokio::test]
async fn long_poll_wakes_on_advance_and_times_out_cleanly() {
    let Some(srv) = no_workers().await else {
        return;
    };
    let (_, token) = srv.enroll("A").await;
    let dev = Api::new(&srv, &token);
    let viewer = Arc::new(Api::viewer(&srv));
    let sid = SessionId::new();
    dev.register(sid).await;
    upload_segments(&dev, sid, &[0, 1]).await;
    let path = format!("/v1/sessions/{sid}/watermark");

    // Already past `after`: answers at once.
    verify(&srv, sid, 0).await;
    let t = Instant::now();
    let (st, v) = viewer.get(&format!("{path}?after=0&wait=20")).await;
    assert_eq!(st, 200);
    assert_eq!(v["final_through"], 1);
    assert!(t.elapsed() < Duration::from_secs(3));

    // Nothing happens: the wait runs out and the current view comes back.
    let t = Instant::now();
    let (st, v) = viewer.get(&format!("{path}?after=1&wait=1")).await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["final_through"], 1);
    let took = t.elapsed();
    assert!(
        took >= Duration::from_millis(900) && took < Duration::from_secs(4),
        "{took:?}"
    );
    // No pool connection is held while waiting: with more waiters than
    // the pool has connections, everyone is served and the database stays
    // usable.
    let waiters: Vec<_> = (0..12)
        .map(|_| {
            let viewer = viewer.clone();
            let path = path.clone();
            tokio::spawn(async move { viewer.get(&format!("{path}?after=1&wait=20")).await })
        })
        .collect();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let one: i32 = sqlx::query_scalar("SELECT 1")
        .fetch_one(&srv.state.db)
        .await
        .unwrap();
    assert_eq!(one, 1);
    for w in &waiters {
        assert!(!w.is_finished(), "a waiter answered before any advance");
    }
    // The advance wakes all of them, well before their 20 s are up.
    let t = Instant::now();
    verify(&srv, sid, 1).await;
    for w in waiters {
        let (st, v) = w.await.unwrap();
        assert_eq!(st, 200, "{v}");
        assert_eq!(v["final_through"], 2);
    }
    assert!(t.elapsed() < Duration::from_secs(4), "{:?}", t.elapsed());

    // A change that is not an advance wakes a waiter too: the session ends.
    let waiter = tokio::spawn({
        let viewer = viewer.clone();
        let path = path.clone();
        async move { viewer.get(&format!("{path}?after=2&wait=20")).await }
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    let t = Instant::now();
    assert_eq!(
        dev.set_state(sid, json!({"state": "stopped", "segment_count": 2}))
            .await,
        204
    );
    let (st, v) = waiter.await.unwrap();
    assert_eq!(st, 200);
    assert_eq!(v["complete"], true);
    assert!(t.elapsed() < Duration::from_secs(4));
    // A complete session never waits.
    let t = Instant::now();
    let (_, v) = viewer.get(&format!("{path}?after=2&wait=20")).await;
    assert_eq!(v["complete"], true);
    assert!(t.elapsed() < Duration::from_secs(3));

    // ETag: unchanged view, 304 with no body; changed header value, 200.
    let r = viewer.get_raw(&path).await;
    assert_eq!(r.status(), 200);
    let etag = r.headers()["etag"].to_str().unwrap().to_owned();
    assert!(etag.starts_with("\"wm-"));
    let r = viewer
        .http
        .get(format!("{}{path}", viewer.base))
        .bearer_auth(&viewer.token)
        .header("if-none-match", &etag)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 304);
    assert_eq!(r.headers()["etag"].to_str().unwrap(), etag);
    assert!(r.text().await.unwrap().is_empty());
    let r = viewer
        .http
        .get(format!("{}{path}", viewer.base))
        .bearer_auth(&viewer.token)
        .header("if-none-match", "\"wm-something-else\"")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);

    // A long poll that names the version the caller has waits while the
    // view is that version (304 when the wait runs out), and answers at
    // once when it is not: a change between two requests is never missed.
    // (The first session is complete and never waits; use a fresh one.)
    let sid2 = SessionId::new();
    dev.register(sid2).await;
    upload_segments(&dev, sid2, &[0]).await;
    let path2 = format!("/v1/sessions/{sid2}/watermark");
    let r = viewer.get_raw(&path2).await;
    let etag2 = r.headers()["etag"].to_str().unwrap().to_owned();
    let poll2 = |tag: String, wait: u32| {
        let (viewer, path2) = (viewer.clone(), path2.clone());
        async move {
            viewer
                .http
                .get(format!("{}{path2}?after=0&wait={wait}", viewer.base))
                .bearer_auth(&viewer.token)
                .header("if-none-match", tag)
                .send()
                .await
                .unwrap()
                .status()
        }
    };
    let t = Instant::now();
    assert_eq!(poll2(etag2.clone(), 1).await, 304);
    assert!(t.elapsed() >= Duration::from_millis(900));
    let t = Instant::now();
    assert_eq!(poll2("\"wm-an-older-version\"".into(), 20).await, 200);
    assert!(t.elapsed() < Duration::from_secs(3));

    // Bad parameters.
    for q in ["?wait=26", "?wait=-1", "?wait=x", "?after=-1", "?after=x"] {
        assert_eq!(viewer.get(&format!("{path}{q}")).await.0, 400, "{q}");
    }
    srv.stop().await;
}

#[tokio::test]
async fn another_server_process_wakes_through_notify() {
    let Some(srv) = no_workers().await else {
        return;
    };
    let (_, token) = srv.enroll("A").await;
    let dev = Api::new(&srv, &token);
    let sid = SessionId::new();
    dev.register(sid).await;
    upload_segments(&dev, sid, &[0]).await;

    // A second "process": its own state (and so its own broadcast channel)
    // on the same database, with its own listener.
    let other = AppState::new(
        (*srv.state.config).clone(),
        srv.state.db.clone(),
        srv.state.prober.clone(),
    );
    let stop = tokio_util::sync::CancellationToken::new();
    let listener = watermark::spawn_listener(&other, stop.clone());
    tokio::time::sleep(Duration::from_millis(300)).await;

    let waiter = tokio::spawn({
        let other = other.clone();
        async move { watermark::wait_for_advance(&other, sid.0, 0, Duration::from_secs(20), &[]).await }
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!waiter.is_finished());
    let t = Instant::now();
    // Verified by the first process.
    verify(&srv, sid, 0).await;
    let view = waiter.await.unwrap().unwrap().unwrap();
    assert_eq!(view.final_through, 1);
    assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());

    // An unknown session is "not found", not a wait.
    let none =
        watermark::wait_for_advance(&other, uuid::Uuid::now_v7(), 0, Duration::from_secs(5), &[])
            .await
            .unwrap();
    assert!(none.is_none());
    stop.cancel();
    listener.await.unwrap();
    srv.stop().await;
}

#[tokio::test]
async fn feed_pages_without_gaps_or_repeats() {
    let Some(srv) = no_workers().await else {
        return;
    };
    let (_, token) = srv.enroll("A").await;
    let dev = Api::new(&srv, &token);
    let viewer = Api::viewer(&srv);

    // An empty feed has no cursor to give.
    let (st, v) = viewer.get("/v1/watermarks").await;
    assert_eq!(st, 200);
    assert_eq!(v["watermarks"], json!([]));
    assert_eq!(v["next_cursor"], Value::Null);
    assert_eq!(v["has_more"], false);

    let sessions: Vec<SessionId> = (0..7).map(|_| SessionId::new()).collect();
    for &sid in &sessions {
        dev.register(sid).await;
        upload_segments(&dev, sid, &[0, 1]).await;
    }
    // A session that never advanced is not in the feed.
    let idle = SessionId::new();
    dev.register(idle).await;
    for &sid in &sessions {
        verify(&srv, sid, 0).await;
    }

    // Read everything, two at a time.
    async fn drain(viewer: &Api, mut cursor: Option<String>, limit: u32) -> (Vec<Value>, String) {
        let mut out = Vec::new();
        loop {
            let q = match &cursor {
                Some(c) => format!("/v1/watermarks?limit={limit}&advanced_after={c}"),
                None => format!("/v1/watermarks?limit={limit}"),
            };
            let (st, v) = viewer.get(&q).await;
            assert_eq!(st, 200, "{v}");
            let page = v["watermarks"].as_array().unwrap().clone();
            assert!(page.len() <= limit as usize);
            if v["has_more"] == true {
                assert_eq!(page.len(), limit as usize, "a short page with more to come");
            }
            let next = v["next_cursor"].as_str().map(str::to_owned);
            let done = !v["has_more"].as_bool().unwrap();
            out.extend(page);
            if let Some(n) = next {
                cursor = Some(n);
            }
            if done {
                return (out, cursor.expect("a cursor once anything was read"));
            }
        }
    }
    let (all, cursor) = drain(&viewer, None, 2).await;
    let ids: Vec<&str> = all
        .iter()
        .map(|w| w["session_id"].as_str().unwrap())
        .collect();
    // Every advanced session exactly once, in the order they advanced.
    let want: Vec<String> = sessions.iter().map(|s| s.to_string()).collect();
    assert_eq!(ids, want);
    let times: Vec<&str> = all
        .iter()
        .map(|w| w["advanced_at"].as_str().unwrap())
        .collect();
    let mut sorted = times.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(sorted, times, "strictly increasing advanced_at");
    for w in &all {
        assert_eq!(w["final_through"], 1);
        assert_eq!(w["blocked_on"]["index"], 1);
    }

    // Nothing new: an empty page that hands the same cursor back.
    let (st, v) = viewer
        .get(&format!("/v1/watermarks?advanced_after={cursor}"))
        .await;
    assert_eq!(st, 200);
    assert_eq!(v["watermarks"], json!([]));
    assert_eq!(v["next_cursor"], cursor.as_str());

    // Three sessions advance again (in a new order), concurrently with a
    // reader that keeps following the cursor: it sees exactly those three,
    // each once, with the new value.
    let again = [sessions[5], sessions[1], sessions[3]];
    let verifier = tokio::spawn({
        let state = srv.state.clone();
        async move {
            for sid in again {
                assert_eq!(
                    verify_segment(&state, sid.0, 1).await.unwrap(),
                    Verdict::Verified
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    });
    let mut seen = Vec::new();
    let mut cur = cursor;
    let deadline = Instant::now() + Duration::from_secs(20);
    while seen.len() < 3 {
        let (page, next) = drain(&viewer, Some(cur.clone()), 1).await;
        seen.extend(page);
        cur = next;
        assert!(Instant::now() < deadline, "feed never showed the advances");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    verifier.await.unwrap();
    let (rest, _) = drain(&viewer, Some(cur), 100).await;
    assert!(rest.is_empty(), "{rest:?}");
    let got: Vec<&str> = seen
        .iter()
        .map(|w| w["session_id"].as_str().unwrap())
        .collect();
    let want: Vec<String> = again.iter().map(|s| s.to_string()).collect();
    assert_eq!(got, want);
    assert!(seen.iter().all(|w| w["final_through"] == 2));

    // From the start, each session appears once, at its latest position.
    let (all, _) = drain(&viewer, None, 3).await;
    assert_eq!(all.len(), 7);
    let unique: HashSet<&str> = all
        .iter()
        .map(|w| w["session_id"].as_str().unwrap())
        .collect();
    assert_eq!(unique.len(), 7);
    assert_eq!(
        &all[4..]
            .iter()
            .map(|w| w["session_id"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>(),
        &want
    );
    assert!(!unique.contains(idle.to_string().as_str()));

    // Bad cursors and limits are refused.
    for q in ["?advanced_after=nonsense", "?limit=0", "?limit=1001"] {
        assert_eq!(
            viewer.get(&format!("/v1/watermarks{q}")).await.0,
            400,
            "{q}"
        );
    }
    srv.stop().await;
}

#[tokio::test]
async fn feed_cursor_survives_concurrent_writers() {
    // Many sessions advance at once while a reader pages with a small
    // limit. Whatever the interleaving, the reader ends up having seen
    // every session's final state, and never the same version twice.
    let Some(srv) = no_workers().await else {
        return;
    };
    let (_, token) = srv.enroll("A").await;
    let dev = Api::new(&srv, &token);
    let viewer = Api::viewer(&srv);
    let n = 12;
    let sessions: Vec<SessionId> = (0..n).map(|_| SessionId::new()).collect();
    for &sid in &sessions {
        dev.register(sid).await;
        upload_segments(&dev, sid, &[0, 1, 2]).await;
    }
    let writers: Vec<_> = sessions
        .iter()
        .map(|&sid| {
            let state = srv.state.clone();
            tokio::spawn(async move {
                for i in 0..3 {
                    verify_segment(&state, sid.0, i).await.unwrap();
                }
            })
        })
        .collect();
    let mut cursor: Option<String> = None;
    let mut versions: HashSet<(String, u64)> = HashSet::new();
    let mut latest: std::collections::HashMap<String, u64> = Default::default();
    let mut last_at = String::new();
    let deadline = Instant::now() + Duration::from_secs(60);
    while latest.len() < n || latest.values().any(|&ft| ft < 3) {
        let q = match &cursor {
            Some(c) => format!("/v1/watermarks?limit=3&advanced_after={c}"),
            None => "/v1/watermarks?limit=3".to_owned(),
        };
        let (st, v) = viewer.get(&q).await;
        assert_eq!(st, 200, "{v}");
        for w in v["watermarks"].as_array().unwrap() {
            let id = w["session_id"].as_str().unwrap().to_owned();
            let ft = w["final_through"].as_u64().unwrap();
            let at = w["advanced_at"].as_str().unwrap().to_owned();
            assert!(at > last_at, "feed order broke: {at} after {last_at}");
            last_at = at;
            assert!(versions.insert((id.clone(), ft)), "repeat of {id} at {ft}");
            let prev = latest.insert(id.clone(), ft);
            assert!(prev.is_none_or(|p| p < ft), "{id} went back");
        }
        if let Some(c) = v["next_cursor"].as_str() {
            cursor = Some(c.to_owned());
        }
        assert!(
            Instant::now() < deadline,
            "reader missed an advance: {latest:?}"
        );
    }
    for w in writers {
        w.await.unwrap();
    }
    srv.stop().await;
}

#[tokio::test]
async fn watermark_auth_and_device_view() {
    let Some(srv) = no_workers().await else {
        return;
    };
    let (device_a, token_a) = srv.enroll("A").await;
    let (device_b, token_b) = srv.enroll("B").await;
    let a = Api::new(&srv, &token_a);
    let b = Api::new(&srv, &token_b);
    let viewer = Api::viewer(&srv);
    let sid = SessionId::new();
    a.register(sid).await;
    upload_segments(&a, sid, &[0, 1, 2]).await;
    verify(&srv, sid, 0).await;
    let path = format!("/v1/sessions/{sid}/watermark");

    // The owning device and the viewer may read; another device may not.
    let (st, v) = a.get(&path).await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["final_through"], 1);
    assert_eq!(viewer.get(&path).await.0, 200);
    let (st, v) = b.get(&path).await;
    assert_eq!(st, 403, "{v}");
    assert_eq!(v["error"], "forbidden");
    // Also when it tries to wait.
    assert_eq!(b.get(&format!("{path}?after=1&wait=5")).await.0, 403);
    assert_eq!(Api::new(&srv, "nope").get(&path).await.0, 401);
    let missing = SessionId::new();
    assert_eq!(
        viewer
            .get(&format!("/v1/sessions/{missing}/watermark"))
            .await
            .0,
        404
    );
    assert_eq!(
        a.get(&format!("/v1/sessions/{missing}/watermark")).await.0,
        404
    );
    assert_eq!(viewer.get("/v1/sessions/not-a-uuid/watermark").await.0, 400);

    // The feed is for the viewer only.
    assert_eq!(a.get("/v1/watermarks").await.0, 401);
    assert_eq!(viewer.get("/v1/watermarks").await.0, 200);

    // Device watermark: the device itself and the viewer.
    let dpath = format!("/v1/devices/{device_a}/watermark");
    assert_eq!(b.get(&dpath).await.0, 403);
    assert_eq!(viewer.get("/v1/devices/not-a-uuid/watermark").await.0, 400);
    assert_eq!(
        viewer
            .get(&format!("/v1/devices/{}/watermark", uuid::Uuid::now_v7()))
            .await
            .0,
        404
    );
    // No heartbeat head yet: the lag cannot be told.
    let (st, v) = a.get(&dpath).await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["device_id"], device_a.to_string());
    assert_eq!(v["oldest_incomplete"]["session_id"], sid.to_string());
    assert_eq!(v["oldest_incomplete"]["final_through"], 1);
    assert_eq!(v["sessions_behind"], 1);
    assert_eq!(v["recorded_head"], Value::Null);
    assert_eq!(v["lag_seconds"], Value::Null);
    assert_eq!(v["blocked_on"]["index"], 1);
    assert_eq!(v["blocked_on"]["state"], "uploaded");

    // The recorder reports its head: three segments sealed, one processed.
    let (st, _) = a
        .post(
            "/v1/heartbeat",
            json!({"session_id": sid, "backlog_segments": 2, "backlog_bytes": 10,
                   "last_sealed_index": 2, "sealed_hns": 3 * SEG_HNS,
                   "parked": [{"session_id": missing, "reason": "403 forbidden"}]}),
        )
        .await;
    assert_eq!(st, 204);
    let (_, v) = viewer.get(&dpath).await;
    assert_eq!(v["recorded_head"]["session_id"], sid.to_string());
    assert_eq!(v["recorded_head"]["last_sealed_index"], 2);
    assert_eq!(v["recorded_head"]["sealed_hns"], 3 * SEG_HNS);
    assert!(v["recorded_head"]["reported_at"].is_string());
    assert_eq!(v["lag_seconds"], 4.0);
    let (_, devices) = viewer.get("/v1/devices").await;
    let row = devices["devices"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["device_id"] == device_a.to_string())
        .unwrap();
    assert_eq!(row["watermark"]["lag_seconds"], 4.0);
    assert_eq!(row["watermark"]["sessions_behind"], 1);
    assert_eq!(
        row["last_heartbeat"]["parked"][0]["reason"],
        "403 forbidden"
    );
    let other = devices["devices"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["device_id"] == device_b.to_string())
        .unwrap();
    assert_eq!(other["watermark"]["sessions_behind"], 0);
    assert_eq!(other["watermark"]["lag_seconds"], 0.0);

    // Caught up: no lag.
    verify(&srv, sid, 1).await;
    verify(&srv, sid, 2).await;
    let (_, v) = viewer.get(&dpath).await;
    assert_eq!(v["lag_seconds"], 0.0);
    assert_eq!(v["oldest_incomplete"]["final_through"], 3);

    // An older session of the same device that is still behind is the
    // oldest incomplete one, whatever is being recorded now.
    assert_eq!(
        a.set_state(sid, json!({"state": "stopped", "segment_count": 3}))
            .await,
        204
    );
    let (_, v) = viewer.get(&dpath).await;
    assert_eq!(v["oldest_incomplete"], Value::Null);
    assert_eq!(v["sessions_behind"], 0);
    assert_eq!(v["blocked_on"], Value::Null);
    let (older, newer) = (SessionId::new(), SessionId::new());
    a.register(older).await;
    a.register(newer).await;
    upload_segments(&a, older, &[0]).await;
    let (_, v) = viewer.get(&dpath).await;
    assert_eq!(v["oldest_incomplete"]["session_id"], older.to_string());
    assert_eq!(v["sessions_behind"], 2);
    srv.stop().await;
}

#[tokio::test]
async fn sessions_gone_quiet_are_flagged_stale() {
    let Some(srv) = TestServer::start_with(TestOptions {
        verify_workers: 0,
        stale_after: Duration::from_secs(60),
        ..Default::default()
    })
    .await
    else {
        return;
    };
    let (_, token) = srv.enroll("A").await;
    let dev = Api::new(&srv, &token);
    let viewer = Api::viewer(&srv);
    let (quiet, alive, ended) = (SessionId::new(), SessionId::new(), SessionId::new());
    for sid in [quiet, alive, ended] {
        dev.register(sid).await;
    }
    assert_eq!(dev.set_state(ended, json!({"state": "stopped"})).await, 204);
    // Ten minutes pass without a word from any of them...
    sqlx::query("UPDATE sessions SET updated_at = now() - interval '10 minutes'")
        .execute(&srv.state.db)
        .await
        .unwrap();
    // ...except a heartbeat for one.
    let (st, _) = dev
        .post("/v1/heartbeat", json!({"session_id": alive}))
        .await;
    assert_eq!(st, 204);

    let stale_of = |v: &Value, sid: SessionId| {
        v["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["session_id"] == sid.to_string())
            .unwrap()["stale"]
            .as_bool()
            .unwrap()
    };
    let (_, list) = viewer.get("/v1/sessions").await;
    assert!(stale_of(&list, quiet));
    assert!(!stale_of(&list, alive), "a heartbeat keeps it fresh");
    assert!(!stale_of(&list, ended), "only recording sessions go stale");
    assert_eq!(wm(&viewer, quiet).await["stale"], true);
    assert_eq!(wm(&viewer, alive).await["stale"], false);
    let (_, d) = viewer.get(&format!("/v1/sessions/{quiet}")).await;
    assert_eq!(d["stale"], true);
    // Flagged, never closed.
    assert_eq!(d["state"], "recording");

    // Segment activity brings it back.
    upload_segments(&dev, quiet, &[0]).await;
    assert_eq!(wm(&viewer, quiet).await["stale"], false);
    assert_eq!(StatusCode::OK, viewer.get("/v1/sessions").await.0);
    srv.stop().await;
}

/// A segment that starts or finishes uploading changes what a watermark
/// blocked on it reports, and wakes its long polls right away (not at the
/// next periodic look, five seconds later).
#[tokio::test]
async fn upload_progress_wakes_a_long_poll() {
    let Some(srv) = no_workers().await else {
        return;
    };
    let (_, token) = srv.enroll("A").await;
    let dev = Arc::new(Api::new(&srv, &token));
    let sid = SessionId::new();
    dev.register(sid).await;
    let path = format!("/v1/sessions/{sid}/watermark?after=0&wait=20");
    assert_eq!(wm(&dev, sid).await["blocked_on"]["state"], "absent");

    let poll = |dev: &Arc<Api>| {
        let (dev, path) = (dev.clone(), path.clone());
        tokio::spawn(async move { dev.get(&path).await })
    };
    let waiter = poll(&dev);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!waiter.is_finished());
    let (data, info) = segment(sid, 0, 1, 300);
    let base = format!("/v1/sessions/{sid}/segments/0");
    let t = Instant::now();
    let (st, start) = dev
        .post(
            &format!("{base}/uploads"),
            start_body(&info, &events_jsonl(), 5 * MIB),
        )
        .await;
    assert_eq!(st, 200, "{start}");
    let (st, v) = waiter.await.unwrap();
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["blocked_on"]["state"], "pending");
    assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());

    let waiter = poll(&dev);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!waiter.is_finished());
    let (upload_id, parts) = upload_all(&start, &data, &events_jsonl()).await;
    let t = Instant::now();
    let (st, v) = dev
        .post(
            &format!("{base}/complete"),
            json!({"upload_id": upload_id, "parts": parts}),
        )
        .await;
    assert_eq!(st, 202, "{v}");
    let (st, v) = waiter.await.unwrap();
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["blocked_on"]["state"], "uploaded");
    assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
    srv.stop().await;
}

/// A long poll that is waiting when the database pool runs dry must not
/// fail: it answers with the last state it saw. A request that finds no
/// connection at all is told to come back (`503` with `Retry-After`),
/// not that the server is broken.
#[tokio::test]
async fn a_long_poll_survives_an_exhausted_pool() {
    let Some(srv) = no_workers().await else {
        return;
    };
    let (_, token) = srv.enroll("A").await;
    let dev = Api::new(&srv, &token);
    let sid = SessionId::new();
    dev.register(sid).await;
    upload_segments(&dev, sid, &[0]).await;

    // A second "process" on the same database whose pool is one
    // connection that gives up quickly.
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(Duration::from_millis(300))
        .connect_with((*srv.state.db.connect_options()).clone())
        .await
        .unwrap();
    let other = AppState::new((*srv.state.config).clone(), pool, srv.state.prober.clone());
    let waiter = tokio::spawn({
        let other = other.clone();
        async move { watermark::wait_for_advance(&other, sid.0, 0, Duration::from_secs(20), &[]).await }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!waiter.is_finished());

    // Something else takes the only connection, and the waiter is woken.
    let held = other.db.acquire().await.unwrap();
    let t = Instant::now();
    other.watermark_tx.send(sid.0).unwrap();
    let view = waiter
        .await
        .unwrap()
        .expect("a waiting long poll failed for want of a connection")
        .unwrap();
    assert_eq!(view.final_through, 0, "the last state it saw");
    assert_eq!(view.blocked_on.as_ref().unwrap().state, "uploaded");
    assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());

    // With no state to fall back on, the error is the pool's own, which
    // the API answers with 503 and Retry-After.
    let err = watermark::wait_for_advance(&other, sid.0, 0, Duration::from_secs(5), &[])
        .await
        .unwrap_err();
    assert!(matches!(err, sqlx::Error::PoolTimedOut), "{err}");
    let answer =
        axum::response::IntoResponse::into_response(segcap_server::error::ApiError::from(err));
    assert_eq!(answer.status(), 503);
    assert!(answer.headers().contains_key("retry-after"));
    drop(held);
    srv.stop().await;
}

/// When the broadcast channel overflows, the waiters that fell behind do
/// not all look at the database in the same instant, and none of them
/// misses its change.
#[tokio::test]
async fn lagging_waiters_look_again_spread_out() {
    let Some(srv) = no_workers().await else {
        return;
    };
    let (_, token) = srv.enroll("A").await;
    let dev = Api::new(&srv, &token);
    let sid = SessionId::new();
    dev.register(sid).await;
    upload_segments(&dev, sid, &[0]).await;

    let mut waiters = Vec::new();
    for _ in 0..12 {
        let state = srv.state.clone();
        waiters.push(tokio::spawn(async move {
            let view = watermark::wait_for_advance(&state, sid.0, 0, Duration::from_secs(20), &[])
                .await
                .unwrap()
                .unwrap();
            (Instant::now(), view.final_through)
        }));
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    // The watermark moves, and its notification never arrives: it is
    // among those lost when a flood of others overflows every waiter's
    // queue. (Written directly, so that no notification is sent.)
    sqlx::query("UPDATE sessions SET final_through = 1 WHERE id = $1")
        .bind(sid.0)
        .execute(&srv.state.db)
        .await
        .unwrap();
    let noise = uuid::Uuid::now_v7();
    let flood = Instant::now();
    for _ in 0..5000 {
        let _ = srv.state.watermark_tx.send(noise);
    }
    let mut done = Vec::new();
    for w in waiters {
        let (at, final_through) = tokio::time::timeout(Duration::from_secs(10), w)
            .await
            .expect("a waiter that fell behind never looked again")
            .unwrap();
        assert_eq!(final_through, 1);
        done.push(at);
    }
    // Because they fell behind, not at their periodic look seconds later.
    let last = *done.iter().max().unwrap() - flood;
    assert!(last < Duration::from_secs(4), "{last:?}");
    let spread = *done.iter().max().unwrap() - *done.iter().min().unwrap();
    assert!(
        spread >= Duration::from_millis(100),
        "all waiters looked at once: {spread:?}"
    );
    srv.stop().await;
}

/// A deploy must not wait for the longest long poll: on shutdown a
/// waiting poll answers with what it has, as if its wait had run out,
/// and the server is down as soon as its in-flight requests are.
#[tokio::test]
async fn shutdown_answers_waiting_long_polls() {
    let Some(srv) = no_workers().await else {
        return;
    };
    let (_, token) = srv.enroll("A").await;
    let dev = Api::new(&srv, &token);
    let viewer = Api::viewer(&srv);
    let sid = SessionId::new();
    dev.register(sid).await;
    let path = format!("/v1/sessions/{sid}/watermark?after=0&wait=20");
    let poll = tokio::spawn(async move { viewer.get(&path).await });
    // Let the poll get as far as waiting.
    for _ in 0..100 {
        if srv.state.long_polls.waiting() > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(srv.state.long_polls.waiting(), 1);
    let pool = srv.state.db.clone();
    let asked = Instant::now();
    srv.stop().await;
    let (st, v) = poll.await.unwrap();
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["final_through"], 0);
    assert!(
        asked.elapsed() < Duration::from_secs(10),
        "shutdown waited for the long poll: {:?}",
        asked.elapsed()
    );
    assert!(pool.is_closed(), "the pool outlived the server");
}
