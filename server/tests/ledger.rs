//! The ledger against Postgres and a local object store: what the
//! worker guarantees (one entry per change however often and from
//! however many instances it runs, a clean start after a visit cut
//! short), the rules that need real rows (pending time, policy in
//! force, upload times), adjustments, and the read routes' bounds.
//! The rules themselves are unit-tested in `src/ledger/rules.rs`; the
//! fraud run (`tests/fraud_run.rs`) drives them end to end.

mod common;

use common::*;
use reqwest::Method;
use segcap_core::model::SessionId;
use segcap_server::ledger::{self, Outcome};
use segcap_server::testing::{TestServer, ADMIN_TOKEN};
use segcap_server::AppState;
use serde_json::{json, Value};
use std::sync::Arc;

fn ago(hours: i64) -> chrono::DateTime<chrono::Utc> {
    chrono::Utc::now() - chrono::Duration::hours(hours)
}

async fn ledger_of(viewer: &Api, sid: SessionId) -> Value {
    let (st, v) = viewer.get(&format!("/v1/ledger/sessions/{sid}")).await;
    assert_eq!(st, 200, "{v}");
    v
}

async fn entry_count(srv: &TestServer, sid: SessionId) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM ledger_entries WHERE session_id = $1")
        .bind(sid.0)
        .fetch_one(&srv.state.db)
        .await
        .unwrap()
}

fn kinds(l: &Value) -> Vec<String> {
    l["signals"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["kind"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn two_instances_at_once_and_repeated_runs_add_one_entry() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let (_, token) = srv.enroll("A").await;
    let dev = Api::new(&srv, &token);
    let sid = SessionId::new();
    record(&dev, sid, ago(3), 16, 0, &[Input::Human; 3]).await;
    stop(&dev, sid, 3).await;

    // Two workers drain the queue at the same time, and two more go
    // straight at the session past the queue's lease.
    let (a, b, c, d) = tokio::join!(
        ledger::run_until_idle(&srv.state),
        ledger::run_until_idle(&srv.state),
        ledger::assess_session(&srv.state, sid.0),
        ledger::assess_session(&srv.state, sid.0),
    );
    a.unwrap();
    b.unwrap();
    let outcomes = [c.unwrap(), d.unwrap()];
    assert!(outcomes
        .iter()
        .all(|o| matches!(o, Outcome::Entry | Outcome::Unchanged)));
    assert_eq!(entry_count(&srv, sid).await, 1);

    // Again and again: nothing more.
    for _ in 0..3 {
        ledger::mark_dirty(&srv.state.db, sid.0).await.unwrap();
        ledger::run_until_idle(&srv.state).await.unwrap();
        assert_eq!(
            ledger::assess_session(&srv.state, sid.0).await.unwrap(),
            Outcome::Unchanged
        );
    }
    assert_eq!(entry_count(&srv, sid).await, 1);
    let l = ledger_of(&Api::viewer(&srv), sid).await;
    assert_eq!(l["accepted_seconds"], 180.0);
    assert_eq!(l["entries"], 1);
    let e = &l["entry_list"][0];
    assert_eq!(
        (e["kind"].as_str(), e["seq"].as_i64()),
        (Some("assessment"), Some(1))
    );
    assert_eq!(e["accepted_delta_seconds"], 180.0);
    assert_eq!(e["rule_version"], ledger::rules::RULE_VERSION);
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_visit_cut_short_is_started_over_and_a_live_lease_is_respected() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let db = &srv.state.db;
    let (_, token) = srv.enroll("A").await;
    let dev = Api::new(&srv, &token);
    let sid = SessionId::new();
    record(&dev, sid, ago(3), 16, 0, &[Input::Human, Input::Human]).await;
    stop(&dev, sid, 2).await;

    // A worker took the session and is still on it: nobody else does.
    let leased = sqlx::query(
        "UPDATE ledger_dirty SET lease_until = now() + interval '5 minutes',
                                 lease_token = gen_random_uuid() WHERE session_id = $1",
    )
    .bind(sid.0)
    .execute(db)
    .await
    .unwrap();
    assert_eq!(leased.rows_affected(), 1, "the trigger queued the session");
    assert_eq!(ledger::run_until_idle(&srv.state).await.unwrap(), 0);
    assert_eq!(entry_count(&srv, sid).await, 0);

    // That worker died after reading one of the two events files: its
    // lease runs out, the facts it stored are there, the rest is not.
    assert_eq!(
        ledger::assess_session(&srv.state, sid.0).await.unwrap(),
        Outcome::Entry
    );
    sqlx::query("DELETE FROM segment_facts WHERE session_id = $1 AND idx = 1")
        .bind(sid.0)
        .execute(db)
        .await
        .unwrap();
    sqlx::query("UPDATE ledger_dirty SET lease_until = now() - interval '1 second'")
        .execute(db)
        .await
        .unwrap();
    assert_eq!(ledger::run_until_idle(&srv.state).await.unwrap(), 1);
    let facts: i64 = sqlx::query_scalar("SELECT count(*) FROM segment_facts WHERE session_id = $1")
        .bind(sid.0)
        .fetch_one(db)
        .await
        .unwrap();
    assert_eq!(facts, 2);
    assert_eq!(entry_count(&srv, sid).await, 1);
    let queued: i64 = sqlx::query_scalar("SELECT count(*) FROM ledger_dirty")
        .fetch_one(db)
        .await
        .unwrap();
    assert_eq!(queued, 0);
    assert_eq!(
        ledger_of(&Api::viewer(&srv), sid).await["accepted_seconds"],
        120.0
    );

    // A session that is gone leaves the queue without a trace.
    ledger::mark_dirty(db, uuid::Uuid::new_v4()).await.unwrap();
    assert_eq!(ledger::run_until_idle(&srv.state).await.unwrap(), 1);
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_grows_entry_by_entry_and_time_behind_a_hole_is_pending() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let viewer = Api::viewer(&srv);
    let (_, token) = srv.enroll("A").await;
    let dev = Api::new(&srv, &token);
    let sid = SessionId::new();
    let t0 = ago(3);
    record(&dev, sid, t0, 16, 0, &[Input::Human, Input::Human]).await;
    ledger::run_until_idle(&srv.state).await.unwrap();
    let l = ledger_of(&viewer, sid).await;
    assert_eq!(
        (
            l["accepted_seconds"].as_f64(),
            l["pending_seconds"].as_f64()
        ),
        (Some(120.0), Some(0.0))
    );
    assert_eq!(l["assessed_through"], 2);

    // Segment 3 arrives before segment 2: verified, but not final.
    record(&dev, sid, t0, 16, 3, &[Input::Human]).await;
    ledger::mark_dirty(&srv.state.db, sid.0).await.unwrap();
    ledger::run_until_idle(&srv.state).await.unwrap();
    let l = ledger_of(&viewer, sid).await;
    assert_eq!(
        (
            l["accepted_seconds"].as_f64(),
            l["pending_seconds"].as_f64()
        ),
        (Some(120.0), Some(60.0))
    );
    assert_eq!(l["entries"], 1, "pending time alone is not an entry");

    // The hole fills: both become final, and the trigger queues the
    // session by itself.
    record(&dev, sid, t0, 16, 2, &[Input::Human]).await;
    assert_eq!(ledger::run_until_idle(&srv.state).await.unwrap(), 1);
    let l = ledger_of(&viewer, sid).await;
    assert_eq!(
        (
            l["accepted_seconds"].as_f64(),
            l["pending_seconds"].as_f64()
        ),
        (Some(240.0), Some(0.0))
    );
    let entries = l["entry_list"].as_array().unwrap();
    assert_eq!(entries.len(), 2);
    // Newest first; the deltas add up to where the session stands.
    assert_eq!(entries[0]["accepted_delta_seconds"], 120.0);
    assert_eq!(entries[0]["accepted_seconds"], 240.0);
    assert_eq!(entries[1]["accepted_delta_seconds"], 120.0);
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rule_change_appends_an_entry_and_leaves_the_old_one_alone() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let viewer = Api::viewer(&srv);
    let (_, token) = srv.enroll("A").await;
    let dev = Api::new(&srv, &token);
    let (padded, honest) = (SessionId::new(), SessionId::new());
    let plan = [Input::Human, Input::Nothing, Input::Nothing, Input::Nothing];
    record(&dev, padded, ago(5), 16, 0, &plan).await;
    stop(&dev, padded, 4).await;
    record(&dev, honest, ago(3), 17, 0, &[Input::Human; 2]).await;
    stop(&dev, honest, 2).await;
    ledger::run_until_idle(&srv.state).await.unwrap();
    let before = ledger_of(&viewer, padded).await;
    let old_key = before["rule_key"].as_str().unwrap().to_owned();
    let idle_before = before["rejected_by_reason"]["idle"].as_f64().unwrap();
    assert!((59.0..62.0).contains(&idle_before), "{before}");

    // The same server, started with a shorter idle allowance.
    let mut cfg = (*srv.state.config).clone();
    cfg.ledger.rules.idle_secs = 30;
    let stricter = AppState {
        config: Arc::new(cfg),
        ..srv.state.clone()
    };
    assert_ne!(stricter.config.ledger.rules.key(), old_key);
    // Nothing marks the sessions; the sweep finds them by their rules.
    assert_eq!(ledger::sweep(&stricter).await.unwrap(), 2);
    ledger::run_until_idle(&stricter).await.unwrap();

    let after = ledger_of(&viewer, padded).await;
    let entries = after["entry_list"].as_array().unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(
        entries[1], before["entry_list"][0],
        "the old entry is as it was"
    );
    assert_eq!(entries[1]["rule_key"], old_key);
    assert_eq!(entries[0]["rule_key"], stricter.config.ledger.rules.key());
    assert_eq!(entries[0]["accepted_delta_seconds"], -90.0);
    assert_eq!(entries[0]["rejected_delta_by_reason"]["idle"], 90.0);
    assert_eq!(
        after["rejected_by_reason"]["idle"].as_f64().unwrap(),
        idle_before + 90.0
    );
    // The honest session is the same under both: re-assessed, no entry.
    let h = ledger_of(&viewer, honest).await;
    assert_eq!(h["entries"], 1);
    assert_eq!(h["rule_key"], stricter.config.ledger.rules.key());
    // And the sweep has nothing more to queue.
    assert_eq!(ledger::sweep(&stricter).await.unwrap(), 0);
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn entries_cannot_be_changed_or_removed() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let db = &srv.state.db;
    let (_, token) = srv.enroll("A").await;
    let dev = Api::new(&srv, &token);
    let sid = SessionId::new();
    record(&dev, sid, ago(3), 16, 0, &[Input::Human]).await;
    ledger::run_until_idle(&srv.state).await.unwrap();
    for statement in [
        "UPDATE ledger_entries SET accepted_delta_hns = 0",
        "DELETE FROM ledger_entries",
        "TRUNCATE ledger_entries",
    ] {
        let err = sqlx::query(statement).execute(db).await.unwrap_err();
        assert!(
            err.to_string().contains("append-only"),
            "{statement}: {err}"
        );
    }
    assert_eq!(entry_count(&srv, sid).await, 1);
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn adjustments_take_the_admin_token_an_actor_and_a_reason() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let viewer = Api::viewer(&srv);
    let admin = Api::new(&srv, ADMIN_TOKEN);
    let (device_id, token) = srv.enroll("A").await;
    let dev = Api::new(&srv, &token);
    let sid = SessionId::new();
    record(&dev, sid, ago(3), 16, 0, &[Input::Human; 2]).await;
    stop(&dev, sid, 2).await;
    let path = format!("/v1/admin/ledger/sessions/{sid}/adjustments");
    let body = json!({"delta_seconds": -30.5, "actor": "maria", "reason": "camera was covered"});

    // Not assessed yet: nothing to adjust.
    assert_eq!(admin.post(&path, body.clone()).await.0, 404);
    ledger::run_until_idle(&srv.state).await.unwrap();

    // The viewer token reads; neither it nor a device token adjusts.
    assert_eq!(viewer.post(&path, body.clone()).await.0, 401);
    assert_eq!(dev.post(&path, body.clone()).await.0, 401);
    // The admin token does not read.
    assert_eq!(
        admin.get(&format!("/v1/ledger/sessions/{sid}")).await.0,
        401
    );
    assert_eq!(dev.get(&format!("/v1/ledger/sessions/{sid}")).await.0, 401);

    for bad in [
        json!({"delta_seconds": -30.5, "actor": "", "reason": "x"}),
        json!({"delta_seconds": -30.5, "actor": "maria", "reason": " "}),
        json!({"delta_seconds": -30.5, "actor": "maria"}),
        json!({"delta_seconds": 0, "actor": "maria", "reason": "x"}),
        json!({"delta_seconds": 1e12, "actor": "maria", "reason": "x"}),
        // More than the session counts for.
        json!({"delta_seconds": -121, "actor": "maria", "reason": "x"}),
    ] {
        let (st, v) = admin.post(&path, bad.clone()).await;
        assert!(st == 400 || st == 422, "{bad}: {st} {v}");
    }
    assert_eq!(entry_count(&srv, sid).await, 1);

    let (st, v) = admin.post(&path, body).await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["ledger"]["accepted_seconds"], 120.0);
    assert_eq!(v["ledger"]["adjusted_seconds"], -30.5);
    assert_eq!(v["ledger"]["payable_seconds"], 89.5);
    let l = ledger_of(&viewer, sid).await;
    let e = &l["entry_list"][0];
    assert_eq!(e["kind"], "adjustment");
    assert_eq!(
        (e["actor"].as_str(), e["reason"].as_str()),
        (Some("maria"), Some("camera was covered"))
    );
    assert_eq!(e["accepted_delta_seconds"], -30.5);
    assert_eq!(e["id"], v["entry_id"]);

    // A later assessment keeps the adjustment.
    ledger::mark_dirty(&srv.state.db, sid.0).await.unwrap();
    ledger::run_until_idle(&srv.state).await.unwrap();
    let l = ledger_of(&viewer, sid).await;
    assert_eq!(
        (l["payable_seconds"].as_f64(), l["entries"].as_i64()),
        (Some(89.5), Some(2))
    );

    // Totals over a range are the entries made in it.
    let from = (chrono::Utc::now() - chrono::Duration::hours(1)).to_rfc3339();
    let to = (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339();
    let q = |from: &str, to: &str| {
        format!(
            "/v1/ledger/totals?from={}&to={}",
            from.replace('+', "%2B"),
            to.replace('+', "%2B")
        )
    };
    let (st, t) = viewer.get(&q(&from, &to)).await;
    assert_eq!(st, 200, "{t}");
    assert_eq!(t["assessed_seconds"], 120.0);
    assert_eq!(t["adjusted_seconds"], -30.5);
    assert_eq!(t["payable_seconds"], 89.5);
    assert_eq!(
        (
            t["entries"].as_i64(),
            t["sessions"].as_i64(),
            t["devices"].as_i64()
        ),
        (Some(2), Some(1), Some(1))
    );
    let (_, t) = viewer
        .get(&format!(
            "{}&device_id={}",
            q(&from, &to),
            uuid::Uuid::new_v4()
        ))
        .await;
    assert_eq!(t["payable_seconds"], 0.0);
    let (_, t) = viewer
        .get(&format!("{}&device_id={device_id}", q(&from, &to)))
        .await;
    assert_eq!(t["payable_seconds"], 89.5);
    // A period before any of it holds nothing; a range that is too
    // long or backwards is refused.
    let (_, t) = viewer
        .get(&q("2020-01-01T00:00:00Z", "2020-02-01T00:00:00Z"))
        .await;
    assert_eq!(
        (t["payable_seconds"].as_f64(), t["entries"].as_i64()),
        (Some(0.0), Some(0))
    );
    assert_eq!(
        viewer
            .get(&q("2020-01-01T00:00:00Z", "2021-06-01T00:00:00Z"))
            .await
            .0,
        400
    );
    assert_eq!(viewer.get(&q(&to, &from)).await.0, 400);
    assert_eq!(viewer.get("/v1/ledger/totals").await.0, 400);
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_blocked_application_counts_under_the_policy_in_force_at_registration() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let viewer = Api::viewer(&srv);
    let admin = Api::new(&srv, ADMIN_TOKEN);
    let (device_id, token) = srv.enroll("A").await;
    let dev = Api::new(&srv, &token);
    let plan = [
        Input::HumanIn("code.exe"),
        Input::HumanIn("Steam.exe"),
        Input::HumanIn("code.exe"),
    ];

    // Before any policy: nothing is refused.
    let early = SessionId::new();
    record(&dev, early, ago(8), 16, 0, &plan).await;
    stop(&dev, early, 3).await;

    let (st, v) = admin
        .call(
            Method::PUT,
            &format!("/v1/admin/config/devices/{device_id}"),
            Some(
                json!({"config": {"apps": {"mode": "block", "list": ["steam.exe"]}},
                        "actor": "maria", "reason": "games are not work"}),
            ),
        )
        .await;
    assert_eq!(st, 200, "{v}");
    let late = SessionId::new();
    record(&dev, late, ago(4), 17, 0, &plan).await;
    stop(&dev, late, 3).await;
    ledger::run_until_idle(&srv.state).await.unwrap();

    let l = ledger_of(&viewer, late).await;
    assert_eq!(l["rejected_by_reason"], json!({"blocked_app": 60.0}));
    assert_eq!(l["accepted_seconds"], 120.0);
    let s = &l["signals"][0];
    assert_eq!(
        s["evidence"]["apps"],
        json!([{"app": "steam.exe", "seconds": 60.0}])
    );
    assert_eq!(s["spans"], json!([[60.0, 120.0]]));
    // The session registered before the policy is not judged by it,
    // now or when it is assessed again.
    ledger::mark_dirty(&srv.state.db, early.0).await.unwrap();
    ledger::run_until_idle(&srv.state).await.unwrap();
    let l = ledger_of(&viewer, early).await;
    assert_eq!(l["accepted_seconds"], 180.0);
    assert!(kinds(&l).is_empty(), "{l}");
    // Application names stay out of the entries.
    let leaked: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM ledger_entries WHERE to_jsonb(ledger_entries)::text ILIKE '%steam%'",
    )
    .fetch_one(&srv.state.db)
    .await
    .unwrap();
    assert_eq!(leaked, 0);
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn locked_time_and_time_ahead_of_the_clock_are_rejected() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let viewer = Api::viewer(&srv);
    let (_, token) = srv.enroll("A").await;
    let dev = Api::new(&srv, &token);
    let locked = SessionId::new();
    record(
        &dev,
        locked,
        ago(3),
        16,
        0,
        &[Input::Human, Input::HumanLockedMid, Input::Human],
    )
    .await;
    stop(&dev, locked, 3).await;
    // This one claims to have started only a minute ago, yet already
    // holds five minutes of video.
    let ahead = SessionId::new();
    let (_, token) = srv.enroll("B").await;
    let dev = Api::new(&srv, &token);
    let started = chrono::Utc::now() - chrono::Duration::seconds(60);
    record(&dev, ahead, started, 17, 0, &[Input::Human; 5]).await;
    stop(&dev, ahead, 5).await;
    ledger::run_until_idle(&srv.state).await.unwrap();

    let l = ledger_of(&viewer, locked).await;
    assert_eq!(l["rejected_by_reason"], json!({"locked": 20.0}));
    assert_eq!(l["accepted_seconds"], 160.0);
    assert_eq!(l["signals"][0]["spans"], json!([[80.0, 100.0]]));

    // Segments 0 to 2 end within the allowance (120 s) of their upload;
    // segments 3 and 4 end minutes after it.
    let l = ledger_of(&viewer, ahead).await;
    assert_eq!(l["rejected_by_reason"], json!({"wall_clock": 120.0}), "{l}");
    assert_eq!(l["accepted_seconds"], 180.0);
    let ev = &l["signals"][0]["evidence"];
    assert_eq!(ev["segments"], 2);
    assert!(
        ev["furthest_ahead_seconds"].as_f64().unwrap() > 200.0,
        "{ev}"
    );
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_upload_of_the_same_bytes_found_later_turns_the_copy_into_a_replay() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let viewer = Api::viewer(&srv);
    let (_, token) = srv.enroll("A").await;
    let a = Api::new(&srv, &token);
    let (_, token) = srv.enroll("B").await;
    let b = Api::new(&srv, &token);
    let (original, copy) = (SessionId::new(), SessionId::new());
    // The original uploads first; nothing is assessed yet.
    record(&a, original, ago(5), 16, 0, &[Input::Human; 2]).await;
    record(&b, copy, ago(3), 16, 0, &[Input::Human; 2]).await;
    // The copy happens to be assessed first, while the original has no
    // facts: it is still the later upload, and rejected.
    assert_eq!(
        ledger::assess_session(&srv.state, copy.0).await.unwrap(),
        Outcome::Entry
    );
    ledger::run_until_idle(&srv.state).await.unwrap();
    let l = ledger_of(&viewer, copy).await;
    assert_eq!(l["rejected_by_reason"], json!({"replayed": 120.0}));
    assert_eq!(
        ledger_of(&viewer, original).await["accepted_seconds"],
        120.0
    );

    // The same files once more, from the device that made the original:
    // a loop is a replay too.
    let again = SessionId::new();
    record(&a, again, ago(1), 16, 0, &[Input::Human; 2]).await;
    ledger::run_until_idle(&srv.state).await.unwrap();
    let l = ledger_of(&viewer, again).await;
    assert_eq!(l["rejected_by_reason"], json!({"replayed": 120.0}));
    assert_eq!(
        l["signals"][0]["evidence"]["examples"][0]["same_as_session"],
        original.to_string()
    );
    // The original stays accepted throughout, with a single entry.
    let l = ledger_of(&viewer, original).await;
    assert_eq!(
        (l["accepted_seconds"].as_f64(), l["entries"].as_i64()),
        (Some(120.0), Some(1))
    );
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn lists_are_paged_filtered_and_bounded() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let viewer = Api::viewer(&srv);
    let (dev_a, token) = srv.enroll("Anna").await;
    let a = Api::new(&srv, &token);
    let (dev_b, token) = srv.enroll("Ben").await;
    let b = Api::new(&srv, &token);
    let mut ids = Vec::new();
    for (i, (dev, plan)) in [
        (&a, [Input::Human, Input::Human]),
        (&a, [Input::Injected, Input::Injected]),
        (&b, [Input::Human, Input::Human]),
    ]
    .into_iter()
    .enumerate()
    {
        let sid = SessionId::new();
        record(dev, sid, ago(30 - 10 * i as i64), 16 + i as u32, 0, &plan).await;
        stop(dev, sid, 2).await;
        ids.push(sid);
    }
    ledger::run_until_idle(&srv.state).await.unwrap();

    // Newest first, two per page.
    let (st, p1) = viewer.get("/v1/ledger/sessions?limit=2").await;
    assert_eq!(st, 200, "{p1}");
    let got: Vec<&str> = p1["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["session_id"].as_str().unwrap())
        .collect();
    assert_eq!(got, vec![ids[2].to_string(), ids[1].to_string()]);
    let cursor = p1["next_cursor"].as_str().unwrap();
    let (_, p2) = viewer
        .get(&format!("/v1/ledger/sessions?limit=2&cursor={cursor}"))
        .await;
    assert_eq!(p2["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(p2["sessions"][0]["session_id"], ids[0].to_string());
    assert!(p2["next_cursor"].is_null());

    // Filters.
    let (_, v) = viewer
        .get(&format!("/v1/ledger/sessions?device_id={dev_b}"))
        .await;
    assert_eq!(v["sessions"].as_array().unwrap().len(), 1);
    let (_, v) = viewer.get("/v1/ledger/sessions?signal=injected").await;
    assert_eq!(v["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(v["sessions"][0]["session_id"], ids[1].to_string());
    let from = ago(15).to_rfc3339().replace('+', "%2B");
    let (_, v) = viewer
        .get(&format!("/v1/ledger/sessions?from={from}"))
        .await;
    assert_eq!(v["sessions"].as_array().unwrap().len(), 1);

    // Bounds.
    for bad in [
        "/v1/ledger/sessions?limit=0",
        "/v1/ledger/sessions?limit=201",
        "/v1/ledger/sessions?cursor=nonsense",
        "/v1/ledger/sessions?signal=made_up",
        "/v1/ledger/devices?limit=1000",
    ] {
        assert_eq!(viewer.get(bad).await.0, 400, "{bad}");
    }
    assert_eq!(
        viewer
            .get(&format!("/v1/ledger/sessions/{}", uuid::Uuid::new_v4()))
            .await
            .0,
        404
    );
    assert_eq!(
        viewer
            .get(&format!("/v1/ledger/devices/{}", uuid::Uuid::new_v4()))
            .await
            .0,
        404
    );

    // Devices, summed.
    let (st, v) = viewer.get("/v1/ledger/devices?limit=1").await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["devices"].as_array().unwrap().len(), 1);
    let after = v["next_after"].as_str().unwrap();
    let (_, v2) = viewer
        .get(&format!("/v1/ledger/devices?limit=1&after={after}"))
        .await;
    assert_eq!(v2["devices"].as_array().unwrap().len(), 1);
    assert!(v2["next_after"].is_null());
    assert_ne!(v["devices"][0]["device_id"], v2["devices"][0]["device_id"]);

    let (st, d) = viewer.get(&format!("/v1/ledger/devices/{dev_a}")).await;
    assert_eq!(st, 200, "{d}");
    assert_eq!(d["name"], "Anna");
    assert_eq!(
        (
            d["sessions"].as_i64(),
            d["sessions_with_rejections"].as_i64()
        ),
        (Some(2), Some(1))
    );
    assert_eq!(
        (
            d["accepted_seconds"].as_f64(),
            d["rejected_seconds"].as_f64()
        ),
        (Some(120.0), Some(120.0))
    );
    assert_eq!(d["rejected_by_reason"], json!({"injected": 120.0}));
    assert_eq!(
        d["signals"],
        json!([{"kind": "injected", "rejects": true, "sessions": 1, "seconds": 120.0}])
    );
    // Both sessions claim to start before the device enrolled (a moment
    // ago): evidence, counted.
    assert_eq!(d["sessions_started_before_enrollment"], 2);
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn metrics_report_the_ledger_under_fixed_labels() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let viewer = Api::viewer(&srv);
    let (_, token) = srv.enroll("A").await;
    let dev = Api::new(&srv, &token);
    let sid = SessionId::new();
    record(&dev, sid, ago(3), 16, 0, &[Input::Human, Input::Injected]).await;
    let text = viewer.get_raw("/metrics").await.text().await.unwrap();
    assert!(text.contains("segcap_ledger_queue_sessions 1"), "{text}");
    ledger::run_until_idle(&srv.state).await.unwrap();
    let text = viewer.get_raw("/metrics").await.text().await.unwrap();
    for line in [
        "segcap_ledger_seconds{disposition=\"accepted\"} 60",
        "segcap_ledger_seconds{disposition=\"rejected\"} 60",
        "segcap_ledger_seconds{disposition=\"pending\"} 0",
        "segcap_ledger_rejected_seconds{reason=\"injected\"} 60",
        "segcap_ledger_rejected_seconds{reason=\"idle\"} 0",
        "segcap_ledger_signal_sessions{kind=\"injected\"} 1",
        "segcap_ledger_signal_sessions{kind=\"replayed\"} 0",
        "segcap_ledger_sessions 1",
        "segcap_ledger_queue_sessions 0",
        "segcap_ledger_assessments_total{result=\"entry\"} 1",
    ] {
        assert!(
            text.lines().any(|l| l == line),
            "missing {line:?} in:\n{text}"
        );
    }
    // One series per known reason and kind, whatever the data holds.
    let count = |prefix: &str| text.lines().filter(|l| l.starts_with(prefix)).count();
    assert_eq!(
        count("segcap_ledger_rejected_seconds{"),
        ledger::rules::REASONS.len()
    );
    assert_eq!(
        count("segcap_ledger_signal_sessions{"),
        ledger::rules::SIGNAL_KINDS.len()
    );
    srv.stop().await;
}
