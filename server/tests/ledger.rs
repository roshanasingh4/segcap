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
    let (_, token) = enroll_earlier(&srv, "A").await;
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
    let (_, token) = enroll_earlier(&srv, "A").await;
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
    let (_, token) = enroll_earlier(&srv, "A").await;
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
    let (_, token) = enroll_earlier(&srv, "A").await;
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
    let (_, token) = enroll_earlier(&srv, "A").await;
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
    let (device_id, token) = enroll_earlier(&srv, "A").await;
    let dev = Api::new(&srv, &token);
    let sid = SessionId::new();
    record(&dev, sid, ago(3), 16, 0, &[Input::Human; 2]).await;
    stop(&dev, sid, 2).await;
    let path = format!("/v1/admin/ledger/sessions/{sid}/adjustments");
    let body = json!({"delta_seconds": -30.5, "actor": "maria", "reason": "camera was covered",
                       "idempotency_key": "k-1"});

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
        json!({"delta_seconds": -30.5, "actor": "", "reason": "x", "idempotency_key": "b1"}),
        json!({"delta_seconds": -30.5, "actor": "maria", "reason": " ", "idempotency_key": "b2"}),
        json!({"delta_seconds": -30.5, "actor": "maria", "idempotency_key": "b3"}),
        // No key: a retry could not be told from a second adjustment.
        json!({"delta_seconds": -30.5, "actor": "maria", "reason": "x"}),
        json!({"delta_seconds": -30.5, "actor": "maria", "reason": "x", "idempotency_key": " "}),
        json!({"delta_seconds": 0, "actor": "maria", "reason": "x", "idempotency_key": "b4"}),
        json!({"delta_seconds": 1e12, "actor": "maria", "reason": "x", "idempotency_key": "b5"}),
        // More than the session counts for.
        json!({"delta_seconds": -121, "actor": "maria", "reason": "x", "idempotency_key": "b6"}),
    ] {
        let (st, v) = admin.post(&path, bad.clone()).await;
        assert!(st == 400 || st == 422, "{bad}: {st} {v}");
    }
    assert_eq!(entry_count(&srv, sid).await, 1);

    let (st, v) = admin.post(&path, body.clone()).await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["replayed"], false);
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

    // The same request again (a retry after a lost answer) is the same
    // adjustment: the first entry is returned and nothing is added.
    let (st, again) = admin.post(&path, body.clone()).await;
    assert_eq!(st, 200, "{again}");
    assert_eq!(again["replayed"], true);
    assert_eq!(again["entry_id"], v["entry_id"]);
    assert_eq!(again["ledger"]["payable_seconds"], 89.5);
    assert_eq!(entry_count(&srv, sid).await, 2);
    // The same key for a different adjustment is refused, not applied
    // and not answered as if it were the first.
    let mut other = body.clone();
    other["delta_seconds"] = json!(-1);
    let (st, v2) = admin.post(&path, other).await;
    assert_eq!(st, 409, "{v2}");
    assert_eq!(entry_count(&srv, sid).await, 2);
    // So is the same amount by another name or for another reason.
    for (field, value) in [("actor", "someone else"), ("reason", "another reason")] {
        let mut other = body.clone();
        other[field] = json!(value);
        let (st, v2) = admin.post(&path, other).await;
        assert_eq!(st, 409, "{field}: {v2}");
        assert_eq!(entry_count(&srv, sid).await, 2);
    }

    // A later assessment keeps the adjustment.
    ledger::mark_dirty(&srv.state.db, sid.0).await.unwrap();
    ledger::run_until_idle(&srv.state).await.unwrap();
    let l = ledger_of(&viewer, sid).await;
    assert_eq!(
        (l["payable_seconds"].as_f64(), l["entries"].as_i64()),
        (Some(89.5), Some(2))
    );

    // Totals over a range are the entries made in it. A range has to
    // end a few seconds in the past, so that no entry can still be
    // committed into it; one that ends later is refused.
    let from = (chrono::Utc::now() - chrono::Duration::hours(1)).to_rfc3339();
    let later = (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339();
    tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
    let to = chrono::Utc::now().to_rfc3339();
    tokio::time::sleep(std::time::Duration::from_secs(
        segcap_server::api::ledger::TOTALS_MARGIN_SECS as u64 + 1,
    ))
    .await;
    let q = |from: &str, to: &str| {
        format!(
            "/v1/ledger/totals?from={}&to={}",
            from.replace('+', "%2B"),
            to.replace('+', "%2B")
        )
    };
    assert_eq!(viewer.get(&q(&from, &later)).await.0, 400);
    let now = chrono::Utc::now().to_rfc3339();
    assert_eq!(viewer.get(&q(&from, &now)).await.0, 400);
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
    let (st, v) = viewer.get(&q(&to, &from)).await;
    assert_eq!(st, 400, "{v}");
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
    let (device_id, token) = enroll_earlier(&srv, "A").await;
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
    let (_, token) = enroll_earlier(&srv, "A").await;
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
    let (_, token) = enroll_earlier(&srv, "B").await;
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
    let (_, token) = enroll_earlier(&srv, "A").await;
    let a = Api::new(&srv, &token);
    let (_, token) = enroll_earlier(&srv, "B").await;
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
    let (dev_a, token) = enroll_earlier(&srv, "Anna").await;
    let a = Api::new(&srv, &token);
    let (dev_b, token) = enroll_earlier(&srv, "Ben").await;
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
    // The device was enrolled before either session began.
    assert_eq!(d["sessions_started_before_enrollment"], 0);
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn metrics_report_the_ledger_under_fixed_labels() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let viewer = Api::viewer(&srv);
    let (_, token) = enroll_earlier(&srv, "A").await;
    let dev = Api::new(&srv, &token);
    let sid = SessionId::new();
    record(&dev, sid, ago(3), 16, 0, &[Input::Human, Input::Injected]).await;
    let text = viewer.get_raw("/metrics").await.text().await.unwrap();
    assert!(text.contains("segcap_ledger_queue_sessions 1"), "{text}");
    ledger::run_until_idle(&srv.state).await.unwrap();
    // The ledger's totals are read at most once a minute, whatever the
    // scrape interval: the scrape right after still shows the old ones.
    let stale = viewer.get_raw("/metrics").await.text().await.unwrap();
    assert!(
        stale.lines().any(|l| l == "segcap_ledger_sessions 0"),
        "{stale}"
    );
    srv.state.metrics.forget_ledger_totals();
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
        "segcap_ledger_sessions_below_zero 0",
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

// ---- Bounded memory ----

/// The largest facts an events file can produce, as stored.
fn fullest_facts() -> String {
    use segcap_server::ledger::facts::{self, MAX_APPS, MAX_APP_BYTES, MAX_FACTS_BYTES, MAX_MARKS};
    let dur = 60 * HNS;
    let each = MAX_APP_BYTES / MAX_APPS;
    let mut d = String::new();
    for i in 0..MAX_MARKS {
        let name = format!("{}{:04}", "\u{10FFFF}".repeat((each - 4) / 4), i % MAX_APPS);
        d += &format!(
            "{{\"t_hns\":{i},\"type\":\"focus_change\",\"app\":\"{name}\",\"title\":\"\",\"pid\":1}}\n"
        );
    }
    for i in 0..400i64 {
        let t = i * (dur / 400);
        for (t, down) in [(t, true), (t + 1, false)] {
            d += &format!(
                "{{\"t_hns\":{t},\"type\":\"key\",\"vk\":65,\"scan\":30,\"down\":{down},\"modifiers\":{{}},\"injected\":true}}\n"
            );
        }
    }
    let f = facts::from_events(d.as_bytes(), 0, dur);
    assert!(f.measured);
    let text = serde_json::to_string(&f).unwrap();
    assert!(
        text.len() > 4000 && text.len() <= MAX_FACTS_BYTES,
        "{}",
        text.len()
    );
    text
}

/// One device, one session, as many segments as it likes, each with the
/// largest facts there can be. The assessment reads a fixed number of
/// them at a time: what it holds does not grow with the session.
#[tokio::test(flavor = "multi_thread")]
async fn a_hostile_session_is_assessed_a_bounded_chunk_at_a_time() {
    const SEGMENTS: i64 = 1500;
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let viewer = Api::viewer(&srv);
    let (_, token) = enroll_earlier(&srv, "A").await;
    let dev = Api::new(&srv, &token);
    let sid = SessionId::new();
    record(&dev, sid, ago(30), 16, 0, &[Input::Human]).await;
    ledger::run_until_idle(&srv.state).await.unwrap();
    assert_eq!(ledger_of(&viewer, sid).await["accepted_seconds"], 60.0);

    let db = &srv.state.db;
    let facts = fullest_facts();
    // The table refuses facts beyond its own cap, whoever writes them.
    let big = format!("{{\"why_not\":\"{}\"}}", "x".repeat(40_000));
    let err =
        sqlx::query("UPDATE segment_facts SET facts = $2::jsonb WHERE session_id = $1 AND idx = 0")
            .bind(sid.0)
            .bind(&big)
            .execute(db)
            .await
            .unwrap_err();
    assert!(err.to_string().contains("check"), "{err}");

    // Segments 1..=SEGMENTS, each one minute, verified, with facts.
    sqlx::query(
        "INSERT INTO segments (session_id, idx, state, sha256, size_bytes, start_hns,
                               duration_hns, upload_id, uploaded_at, verified_at, events_status)
         SELECT $1, i, 'verified', md5(i::text), 1, i::bigint * 600000000, 600000000,
                'u' || i, now(), now(), 'ok'
           FROM generate_series(1, $2::int) i",
    )
    .bind(sid.0)
    .bind(SEGMENTS as i32)
    .execute(db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO segment_facts (session_id, idx, upload_id, facts_version, checked_version, facts)
         SELECT $1, i, 'u' || i, $3, $3, $4::jsonb FROM generate_series(1, $2::int) i",
    )
    .bind(sid.0)
    .bind(SEGMENTS as i32)
    .bind(ledger::facts::FACTS_VERSION)
    .bind(&facts)
    .execute(db)
    .await
    .unwrap();
    let stored: i64 = sqlx::query_scalar(
        "SELECT sum(octet_length(facts::text))::bigint FROM segment_facts WHERE session_id = $1",
    )
    .bind(sid.0)
    .fetch_one(db)
    .await
    .unwrap();
    sqlx::query("UPDATE sessions SET final_through = $2 WHERE id = $1")
        .bind(sid.0)
        .bind(SEGMENTS as i32 + 1)
        .execute(db)
        .await
        .unwrap();
    ledger::run_until_idle(&srv.state).await.unwrap();

    let (chunk_bytes, spans) = srv.state.metrics.ledger_peaks();
    let bound = (ledger::FACTS_CHUNK * ledger::MAX_STORED_FACTS_BYTES) as u64;
    assert!(chunk_bytes <= bound, "{chunk_bytes} > {bound}");
    // The bound means something here: the session's facts are several
    // times what was ever read at once.
    assert!(chunk_bytes > 0);
    assert!(
        stored as u64 > 8 * chunk_bytes,
        "{stored} bytes stored, {chunk_bytes} read at once"
    );
    assert!(
        spans <= (6 * (SEGMENTS as u64 + 1)) + 24 * ledger::rules::MAX_SET_SPANS as u64,
        "{spans}"
    );

    // And the result is whole: every second claimed is accepted or
    // rejected, once.
    let l = ledger_of(&viewer, sid).await;
    let claimed = 60.0 * (SEGMENTS as f64 + 1.0);
    let total = l["accepted_seconds"].as_f64().unwrap() + l["rejected_seconds"].as_f64().unwrap();
    assert!((total - claimed).abs() < 0.01, "{total} of {claimed}: {l}");
    assert_eq!(l["assessed_through"], SEGMENTS + 1);
    // The row of the ledger stays small whatever the session held.
    let row: i64 = sqlx::query_scalar(
        "SELECT (octet_length(signals::text) + octet_length(rejected::text))::bigint
           FROM ledger_sessions WHERE session_id = $1",
    )
    .bind(sid.0)
    .fetch_one(db)
    .await
    .unwrap();
    assert!(row < 256 * 1024, "{row}");
    srv.stop().await;
}

/// Facts computed by an older version stay when the events file they
/// were read from is gone: what was measured once is not turned into
/// "not measured" by an upgrade.
#[tokio::test(flavor = "multi_thread")]
async fn old_facts_stay_when_the_events_file_is_gone() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let viewer = Api::viewer(&srv);
    let (_, token) = enroll_earlier(&srv, "A").await;
    let dev = Api::new(&srv, &token);
    let sid = SessionId::new();
    record(&dev, sid, ago(3), 16, 0, &[Input::Human, Input::Human]).await;
    stop(&dev, sid, 2).await;
    ledger::run_until_idle(&srv.state).await.unwrap();
    assert_eq!(ledger_of(&viewer, sid).await["accepted_seconds"], 120.0);

    let db = &srv.state.db;
    // Both rows were computed by an older version. The events file of
    // segment 0 has since been removed by retention; segment 1 still
    // has its file.
    sqlx::query(
        "UPDATE segment_facts SET facts_version = 0, checked_version = 0 WHERE session_id = $1",
    )
    .bind(sid.0)
    .execute(db)
    .await
    .unwrap();
    sqlx::query("UPDATE segments SET events_expired_at = now() WHERE session_id = $1 AND idx = 0")
        .bind(sid.0)
        .execute(db)
        .await
        .unwrap();
    let before: String = sqlx::query_scalar(
        "SELECT facts::text FROM segment_facts WHERE session_id = $1 AND idx = 0",
    )
    .bind(sid.0)
    .fetch_one(db)
    .await
    .unwrap();
    ledger::mark_dirty(db, sid.0).await.unwrap();
    ledger::run_until_idle(&srv.state).await.unwrap();

    let rows: Vec<(i32, i32, i32, String)> = sqlx::query_as(
        "SELECT idx, facts_version, checked_version, facts::text FROM segment_facts
          WHERE session_id = $1 ORDER BY idx",
    )
    .bind(sid.0)
    .fetch_all(db)
    .await
    .unwrap();
    let now = ledger::facts::FACTS_VERSION;
    // Segment 0: the old facts, untouched, marked as looked at.
    assert_eq!((rows[0].1, rows[0].2), (0, now));
    assert_eq!(rows[0].3, before);
    // Segment 1: computed again from its file.
    assert_eq!((rows[1].1, rows[1].2), (now, now));
    // Nothing was lost, and the pass does not come back for more.
    let l = ledger_of(&viewer, sid).await;
    assert_eq!(l["accepted_seconds"], 120.0);
    assert_eq!(l["rejected_by_reason"], json!({}));
    ledger::mark_dirty(db, sid.0).await.unwrap();
    assert!(ledger::run_until_idle(&srv.state).await.unwrap() <= 2);
    assert_eq!(entry_count(&srv, sid).await, 1);
    srv.stop().await;
}

// ---- Entries in commit order ----

/// Append one entry by hand inside `tx`, as an assessment would as its
/// last statement. Returns the id and time the table gave it.
async fn append(
    tx: &mut sqlx::Transaction<'static, sqlx::Postgres>,
    device: uuid::Uuid,
    seconds: i64,
) -> (i64, chrono::DateTime<chrono::Utc>) {
    sqlx::query_as(
        "INSERT INTO ledger_entries
                (id, created_at, session_id, device_id, seq, kind, rule_version, rule_key,
                 accepted_delta_hns, accepted_hns, adjusted_hns, assessed_through)
         VALUES (-5, '2001-01-01', gen_random_uuid(), $1, 1, 'assessment', 1, 'k',
                 $2, $2, 0, 1)
         RETURNING id, created_at",
    )
    .bind(device)
    .bind(seconds * HNS)
    .fetch_one(&mut **tx)
    .await
    .unwrap()
}

fn range(from: chrono::DateTime<chrono::Utc>, to: chrono::DateTime<chrono::Utc>) -> String {
    format!(
        "/v1/ledger/totals?from={}&to={}",
        from.to_rfc3339().replace('+', "%2B"),
        to.to_rfc3339().replace('+', "%2B")
    )
}

/// An entry's id and time are given when it is appended, whatever the
/// insert says and however long its transaction has been open, and the
/// next append waits for this one to commit. So both grow in commit
/// order.
#[tokio::test(flavor = "multi_thread")]
async fn entries_are_numbered_and_stamped_in_commit_order() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let db = srv.state.db.clone();
    let device = uuid::Uuid::new_v4();

    // A transaction that began long before it appends.
    let mut slow = db.begin().await.unwrap();
    let began: chrono::DateTime<chrono::Utc> = sqlx::query_scalar("SELECT now()")
        .fetch_one(&mut *slow)
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
    let (first_id, first_at) = append(&mut slow, device, 10).await;
    assert!(first_id > 0);
    assert!(
        first_at - began >= chrono::Duration::milliseconds(1400),
        "stamped {first_at}, began {began}"
    );

    // A second append, by a transaction that began later, cannot get in
    // ahead: it waits until the first has committed.
    let second = {
        let db = db.clone();
        tokio::spawn(async move {
            let mut tx = db.begin().await.unwrap();
            let got = append(&mut tx, device, 20).await;
            tx.commit().await.unwrap();
            got
        })
    };
    tokio::time::sleep(std::time::Duration::from_millis(700)).await;
    assert!(!second.is_finished(), "the second append did not wait");
    let visible: i64 = sqlx::query_scalar("SELECT count(*) FROM ledger_entries")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(visible, 0);
    slow.commit().await.unwrap();
    let (second_id, second_at) = second.await.unwrap();
    assert!(second_id > first_id);
    assert!(second_at > first_at);

    // An append that is rolled back leaves a gap in the ids, never an
    // entry that turns up later.
    let mut gone = db.begin().await.unwrap();
    let (gone_id, _) = append(&mut gone, device, 30).await;
    gone.rollback().await.unwrap();
    let mut tx = db.begin().await.unwrap();
    let (third_id, third_at) = append(&mut tx, device, 40).await;
    tx.commit().await.unwrap();
    assert!(third_id > gone_id && gone_id > second_id);
    assert!(third_at > second_at);
    srv.stop().await;
}

/// The miss this is about: an assessment's transaction appends its
/// entry and commits only seconds later, across the end of a period
/// someone is asking totals for. The entry's time is inside the period.
/// Totals for the period must not be answered without it, or it would
/// be in no period's totals at all.
#[tokio::test(flavor = "multi_thread")]
async fn totals_for_a_period_wait_for_an_entry_that_is_still_being_committed() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let viewer = Api::viewer(&srv);
    let db = srv.state.db.clone();
    let device = uuid::Uuid::new_v4();
    let from = chrono::Utc::now() - chrono::Duration::hours(1);

    let mut slow = db.begin().await.unwrap();
    let (_, at) = append(&mut slow, device, 10).await;
    // The period ends just after the entry's time, and the margin
    // passes while the transaction is still open.
    let to = at + chrono::Duration::milliseconds(500);
    let margin = segcap_server::api::ledger::TOTALS_MARGIN_SECS as u64;
    tokio::time::sleep(std::time::Duration::from_millis(margin * 1000 + 1000)).await;

    let asked = {
        let viewer = Api::viewer(&srv);
        let path = range(from, to);
        tokio::spawn(async move { viewer.get(&path).await })
    };
    tokio::time::sleep(std::time::Duration::from_millis(800)).await;
    assert!(
        !asked.is_finished(),
        "totals were answered while an entry of the period was uncommitted"
    );
    slow.commit().await.unwrap();
    let (st, t) = asked.await.unwrap();
    assert_eq!(st, 200, "{t}");
    assert_eq!(
        (t["entries"].as_i64(), t["payable_seconds"].as_f64()),
        (Some(1), Some(10.0))
    );

    // An entry appended after the period ended is stamped after it,
    // however early its transaction began: it is in the next period,
    // and only there.
    let mut tx = db.begin().await.unwrap();
    let (_, late) = append(&mut tx, device, 20).await;
    tx.commit().await.unwrap();
    assert!(late > to);
    let (_, again) = viewer.get(&range(from, to)).await;
    assert_eq!(again["entries"], 1);
    tokio::time::sleep(std::time::Duration::from_millis(margin * 1000 + 1200)).await;
    let next_to = late + chrono::Duration::seconds(1);
    let (st, next) = viewer.get(&range(to, next_to)).await;
    assert_eq!(st, 200, "{next}");
    assert_eq!(
        (next["entries"].as_i64(), next["payable_seconds"].as_f64()),
        (Some(1), Some(20.0))
    );
    // The two periods together are everything.
    let (_, all) = viewer.get(&range(from, next_to)).await;
    assert_eq!(
        (all["entries"].as_i64(), all["payable_seconds"].as_f64()),
        (Some(2), Some(30.0))
    );
    srv.stop().await;
}

fn plan_nodes<'a>(node: &'a serde_json::Value, out: &mut Vec<&'a serde_json::Value>) {
    out.push(node);
    for child in node["Plans"].as_array().into_iter().flatten() {
        plan_nodes(child, out);
    }
}

/// Turning a period into entry ids runs while the append lock is held,
/// so it must not grow with the ledger: each bound is one backward probe
/// of `ledger_entries_created` that reads a single entry, however many
/// entries come after it. (`max(id) WHERE created_at < $1` walks the
/// primary key backwards from the newest entry instead.)
#[tokio::test(flavor = "multi_thread")]
async fn turning_a_period_into_entry_ids_reads_one_entry_per_bound() {
    use segcap_server::api::ledger::PERIOD_IDS_SQL;
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let db = &srv.state.db;
    sqlx::query(
        "INSERT INTO ledger_entries
                (id, created_at, session_id, device_id, seq, kind, rule_version, rule_key,
                 accepted_delta_hns, accepted_hns, adjusted_hns, assessed_through)
         SELECT 0, now(), gen_random_uuid(), gen_random_uuid(), 1, 'assessment', 1, 'k',
                1, 1, 0, 1
           FROM generate_series(1, 30000)",
    )
    .execute(db)
    .await
    .unwrap();
    sqlx::query("ANALYZE ledger_entries")
        .execute(db)
        .await
        .unwrap();
    let (first, last): (chrono::DateTime<chrono::Utc>, chrono::DateTime<chrono::Utc>) =
        sqlx::query_as("SELECT min(created_at), max(created_at) FROM ledger_entries")
            .fetch_one(db)
            .await
            .unwrap();
    // Bounds near the start, in the middle and near the end of the
    // ledger: a walk from the newest entry reads everything after an
    // early bound, and a scan of the index up to a late bound reads
    // everything before it. A probe reads one entry wherever it is.
    let span = last - first;
    let at = |share: i32| first + span * share / 100;
    // The statement is prepared, so after a few runs Postgres may plan it
    // without looking at the bounds (a generic plan): both kinds of plan
    // must probe. EXPLAIN of the statement with its parameters bound
    // would always plan for the values, so it is prepared here and run
    // with EXPLAIN EXECUTE, under each plan_cache_mode.
    let (from, to) = (at(1), at(50));
    let mut conn = db.acquire().await.unwrap().detach();
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "PREPARE period_ids(timestamptz, timestamptz) AS {PERIOD_IDS_SQL}"
    )))
    .execute(&mut conn)
    .await
    .unwrap();
    for (mode, from, to) in [
        ("force_custom_plan", at(1), at(50)),
        ("force_custom_plan", at(50), at(99)),
        ("force_generic_plan", at(1), at(50)),
        ("force_generic_plan", at(50), at(99)),
    ] {
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("SET plan_cache_mode = {mode}")))
            .execute(&mut conn)
            .await
            .unwrap();
        // The bounds are RFC 3339 times this test computed.
        let plan: serde_json::Value = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "EXPLAIN (ANALYZE, FORMAT JSON) EXECUTE period_ids('{}', '{}')",
            from.to_rfc3339(),
            to.to_rfc3339()
        )))
        .fetch_one(&mut conn)
        .await
        .unwrap();
        let mut nodes = Vec::new();
        plan_nodes(&plan[0]["Plan"], &mut nodes);
        let reads: Vec<&&serde_json::Value> = nodes
            .iter()
            .filter(|n| n["Relation Name"] == "ledger_entries")
            .collect();
        assert_eq!(reads.len(), 2, "{mode}: {plan:#}");
        // A generic plan compares with the parameters, a custom one with
        // the values: the mode took effect.
        for n in &reads {
            let cond = format!("{} {}", n["Index Cond"], n["Filter"]);
            assert_eq!(
                cond.contains("< $"),
                mode == "force_generic_plan",
                "{mode}: {cond}"
            );
        }
        for n in reads {
            let rows = n["Actual Rows"].as_f64().unwrap() * n["Actual Loops"].as_f64().unwrap();
            let removed = n["Rows Removed by Filter"].as_f64().unwrap_or(0.0);
            assert!(
                n["Index Name"] == "ledger_entries_created" && rows <= 1.0 && removed == 0.0,
                "{mode}: read {rows}+{removed} rows:\n{plan:#}"
            );
        }
    }
    sqlx::Connection::close(conn).await.unwrap();
    // And it answers what the old query answered.
    let (a, b): (i64, i64) = sqlx::query_as(PERIOD_IDS_SQL)
        .bind(from)
        .bind(to)
        .fetch_one(db)
        .await
        .unwrap();
    let (x, y): (i64, i64) = sqlx::query_as(
        "SELECT COALESCE((SELECT max(id) FROM ledger_entries WHERE created_at < $1), 0),
                COALESCE((SELECT max(id) FROM ledger_entries WHERE created_at < $2), 0)",
    )
    .bind(from)
    .bind(to)
    .fetch_one(db)
    .await
    .unwrap();
    assert_eq!((a, b), (x, y));
    let (_, all): (i64, i64) = sqlx::query_as(PERIOD_IDS_SQL)
        .bind(from)
        .bind(last + chrono::Duration::seconds(1))
        .fetch_one(db)
        .await
        .unwrap();
    let newest: i64 = sqlx::query_scalar("SELECT max(id) FROM ledger_entries")
        .fetch_one(db)
        .await
        .unwrap();
    assert_eq!(all, newest);
    srv.stop().await;
}

/// A totals read for a period waits for an append being committed, but
/// not for ever: past the bound it answers `503` with `Retry-After`, and
/// lets go of everything it held, so the append it waited for, and the
/// ones queued behind it, go on as before. Asked again, it answers.
#[tokio::test(flavor = "multi_thread")]
async fn a_totals_read_that_cannot_get_the_append_lock_gives_up_and_holds_nothing_up() {
    use segcap_server::api::ledger::TOTALS_LOCK_WAIT;
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let db = srv.state.db.clone();
    let device = uuid::Uuid::new_v4();
    let to = chrono::Utc::now() - chrono::Duration::seconds(30);
    let from = to - chrono::Duration::hours(1);

    // An append that does not commit.
    let mut stuck = db.begin().await.unwrap();
    append(&mut stuck, device, 10).await;
    let asked = std::time::Instant::now();
    let r = Api::viewer(&srv).get_raw(&range(from, to)).await;
    let waited = asked.elapsed();
    assert_eq!(r.status(), 503);
    assert!(r.headers().contains_key("retry-after"));
    let body: serde_json::Value = r.json().await.unwrap();
    assert_eq!(body["error"], "unavailable", "{body}");
    assert!(waited >= TOTALS_LOCK_WAIT, "gave up after {waited:?}");
    // This test's database only: other tests share the cluster.
    let waiting: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_locks
          WHERE locktype = 'advisory' AND NOT granted
            AND database = (SELECT oid FROM pg_database WHERE datname = current_database())",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(waiting, 0, "the read left a lock request behind");
    stuck.commit().await.unwrap();

    // A read that does get the lock holds it only for its snapshot. An
    // append that queued up behind the read (as appends do behind a
    // waiting lock request) completes as soon as the append before both
    // commits, without waiting for the read's sums.
    let mut stuck = db.begin().await.unwrap();
    append(&mut stuck, device, 20).await;
    let read = {
        let viewer = Api::viewer(&srv);
        let path = range(from, to);
        tokio::spawn(async move { viewer.get(&path).await })
    };
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let queued = {
        let db = db.clone();
        tokio::spawn(async move {
            let mut tx = db.begin().await.unwrap();
            append(&mut tx, device, 30).await;
            tx.commit().await.unwrap();
            std::time::Instant::now()
        })
    };
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(!queued.is_finished() && !read.is_finished());
    let released = std::time::Instant::now();
    stuck.commit().await.unwrap();
    let appended = queued.await.unwrap();
    assert!(
        appended - released < segcap_server::api::ledger::TOTALS_SNAPSHOT_TIMEOUT,
        "the append waited {:?} after the one before it committed",
        appended - released
    );
    let (st, t) = read.await.unwrap();
    assert_eq!(st, 200, "{t}");
    srv.stop().await;
}

/// Totals by entry need no clock: each answer says through which entry
/// it counted, and the next one continues from there. Every entry is in
/// exactly one answer, whatever commits in between.
#[tokio::test(flavor = "multi_thread")]
async fn totals_by_entry_chain_without_gaps_and_the_feed_lists_every_entry_once() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let viewer = Api::viewer(&srv);
    let db = srv.state.db.clone();
    let (a, b) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
    let add = |device, seconds| {
        let db = db.clone();
        async move {
            let mut tx = db.begin().await.unwrap();
            let got = append(&mut tx, device, seconds).await;
            tx.commit().await.unwrap();
            got.0
        }
    };

    // Nothing yet: an empty answer that is still a place to continue.
    let (st, t0) = viewer.get("/v1/ledger/totals?after_entry=0").await;
    assert_eq!(st, 200, "{t0}");
    assert_eq!(
        (t0["entries"].as_i64(), t0["through_entry"].as_i64()),
        (Some(0), Some(0))
    );

    let first = add(a, 10).await;
    let second = add(b, 20).await;
    let (_, t1) = viewer.get("/v1/ledger/totals?after_entry=0").await;
    assert_eq!(t1["through_entry"], second);
    assert_eq!(
        (t1["entries"].as_i64(), t1["payable_seconds"].as_f64()),
        (Some(2), Some(30.0))
    );

    // An append is in flight while the next answer is made: it is not
    // counted, and the answer does not claim to reach past it.
    let mut open = db.begin().await.unwrap();
    let (pending, _) = append(&mut open, a, 40).await;
    let (_, t2) = viewer
        .get(&format!("/v1/ledger/totals?after_entry={second}"))
        .await;
    assert_eq!(
        (t2["entries"].as_i64(), t2["through_entry"].as_i64()),
        (Some(0), Some(second))
    );
    // Asking through an entry that does not exist yet stops at the
    // newest one there is.
    let (_, t) = viewer
        .get(&format!(
            "/v1/ledger/totals?after_entry={second}&through_entry={}",
            pending + 100
        ))
        .await;
    assert_eq!(t["through_entry"], second);
    open.commit().await.unwrap();
    let (_, t3) = viewer
        .get(&format!("/v1/ledger/totals?after_entry={second}"))
        .await;
    assert_eq!(t3["through_entry"], pending);
    assert_eq!(
        (t3["entries"].as_i64(), t3["payable_seconds"].as_f64()),
        (Some(1), Some(40.0))
    );
    // The chain adds up to the whole.
    let (_, all) = viewer.get("/v1/ledger/totals?after_entry=0").await;
    assert_eq!(all["payable_seconds"], 70.0);
    // A closed range, and one device's share.
    let (_, t) = viewer
        .get(&format!(
            "/v1/ledger/totals?after_entry={first}&through_entry={second}"
        ))
        .await;
    assert_eq!(
        (t["entries"].as_i64(), t["payable_seconds"].as_f64()),
        (Some(1), Some(20.0))
    );
    let (_, t) = viewer
        .get(&format!("/v1/ledger/totals?after_entry=0&device_id={a}"))
        .await;
    assert_eq!(t["payable_seconds"], 50.0);
    // Both ways of asking at once, or a range that runs backwards.
    for bad in [
        format!(
            "{}&after_entry=0",
            range(
                chrono::Utc::now() - chrono::Duration::hours(2),
                chrono::Utc::now() - chrono::Duration::hours(1)
            )
        ),
        "/v1/ledger/totals?after_entry=-1".to_owned(),
        format!("/v1/ledger/totals?after_entry={second}&through_entry={first}"),
        "/v1/ledger/totals?through_entry=5".to_owned(),
    ] {
        assert_eq!(viewer.get(&bad).await.0, 400, "{bad}");
    }

    // The feed: every entry once, in commit order, a page at a time.
    let mut seen = Vec::new();
    let mut after = 0;
    loop {
        let (st, page) = viewer
            .get(&format!("/v1/ledger/entries?after={after}&limit=2"))
            .await;
        assert_eq!(st, 200, "{page}");
        let entries = page["entries"].as_array().unwrap();
        seen.extend(entries.iter().map(|e| e["id"].as_i64().unwrap()));
        let next = page["next_after"].as_i64().unwrap();
        if entries.is_empty() {
            assert_eq!(next, after);
            break;
        }
        after = next;
    }
    assert_eq!(seen, vec![first, second, pending]);
    let (_, page) = viewer
        .get(&format!("/v1/ledger/entries?device_id={b}"))
        .await;
    assert_eq!(page["entries"].as_array().unwrap().len(), 1);
    assert_eq!(page["entries"][0]["device_id"], b.to_string());
    assert_eq!(page["entries"][0]["accepted_delta_seconds"], 20.0);
    assert_eq!(viewer.get("/v1/ledger/entries?limit=0").await.0, 400);
    assert_eq!(
        Api::new(&srv, ADMIN_TOKEN)
            .get("/v1/ledger/entries")
            .await
            .0,
        401
    );
    srv.stop().await;
}

// ---- Fabricated time, exemptions, sessions below zero ----

#[tokio::test(flavor = "multi_thread")]
async fn time_from_before_the_device_enrolled_is_rejected_and_a_start_in_the_future_is_refused() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let viewer = Api::viewer(&srv);
    // Enrolled now; the session claims to have begun three hours ago.
    let (device_id, token) = srv.enroll("A").await;
    let dev = Api::new(&srv, &token);
    let sid = SessionId::new();
    record(&dev, sid, ago(3), 16, 0, &[Input::Human, Input::Human]).await;
    stop(&dev, sid, 2).await;
    ledger::run_until_idle(&srv.state).await.unwrap();
    let l = ledger_of(&viewer, sid).await;
    assert_eq!(l["accepted_seconds"], 0.0);
    assert_eq!(l["rejected_by_reason"], json!({"before_enrollment": 120.0}));
    let s = &l["signals"][0];
    assert_eq!(
        (s["kind"].as_str(), s["rejects"].as_bool()),
        (Some("before_enrollment"), Some(true))
    );
    assert_eq!(s["evidence"]["segments"], 2);
    assert!(
        s["evidence"]["earliest_seconds_before"].as_f64().unwrap() > 3.0 * 3600.0 - 200.0,
        "{s}"
    );
    let (_, d) = viewer.get(&format!("/v1/ledger/devices/{device_id}")).await;
    assert_eq!(d["sessions_started_before_enrollment"], 1);

    // A session that began after the enrollment counts as usual. (It
    // starts a few seconds ago and holds one minute, so its end is ahead
    // of the clock by less than the slack.)
    let fresh = SessionId::new();
    record(
        &dev,
        fresh,
        chrono::Utc::now() - chrono::Duration::seconds(61),
        17,
        0,
        &[Input::Human],
    )
    .await;
    ledger::run_until_idle(&srv.state).await.unwrap();
    let l = ledger_of(&viewer, fresh).await;
    assert_eq!(l["accepted_seconds"], 60.0, "{l}");
    assert_eq!(l["rejected_by_reason"], json!({}));

    // A start time that has not happened yet is not registered at all.
    for (ahead_hours, want) in [(25, 400), (24 * 365, 400), (1, 200)] {
        let id = SessionId::new();
        let (st, v) = dev
            .put(
                &format!("/v1/sessions/{id}"),
                json!(meta_at(
                    id,
                    chrono::Utc::now() + chrono::Duration::hours(ahead_hours)
                )),
            )
            .await;
        assert_eq!(st, want, "{ahead_hours} h ahead: {v}");
    }
    // One that is not a time is refused as before.
    let id = SessionId::new();
    let mut meta = json!(meta_at(id, chrono::Utc::now()));
    meta["started_at"] = json!("yesterday");
    let (st, _) = dev.put(&format!("/v1/sessions/{id}"), meta).await;
    assert!(st == 400 || st == 422, "{st}");
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_exempted_device_keeps_injected_time_and_losing_the_exemption_can_take_a_session_below_zero(
) {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let viewer = Api::viewer(&srv);
    let admin = Api::new(&srv, ADMIN_TOKEN);
    let (device_id, token) = enroll_earlier(&srv, "A").await;
    let dev = Api::new(&srv, &token);
    let set = |scope: String, config: Value| {
        let admin = &admin;
        async move {
            admin
                .put(
                    &format!("/v1/admin/config/{scope}"),
                    json!({"config": config, "actor": "maria",
                           "reason": "driven by an accessibility tool"}),
                )
                .await
        }
    };

    // Not for all devices at once: an exemption names its device.
    let (st, v) = set("default".into(), json!({"injected_input_exempt": true})).await;
    assert_eq!(st, 400, "{v}");
    let (st, v) = set(
        format!("devices/{device_id}"),
        json!({"injected_input_exempt": true}),
    )
    .await;
    assert_eq!(st, 200, "{v}");
    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM remote_config_audit
          WHERE device_id = $1 AND actor = 'maria'
            AND after @> '{\"injected_input_exempt\": true}'::jsonb",
    )
    .bind(device_id)
    .fetch_one(&srv.state.db)
    .await
    .unwrap();
    assert_eq!(audited, 1);

    let sid = SessionId::new();
    record(
        &dev,
        sid,
        ago(3),
        16,
        0,
        &[Input::Injected, Input::Injected],
    )
    .await;
    stop(&dev, sid, 2).await;
    ledger::run_until_idle(&srv.state).await.unwrap();
    let l = ledger_of(&viewer, sid).await;
    assert_eq!(l["accepted_seconds"], 120.0, "{l}");
    assert_eq!(l["rejected_by_reason"], json!({}));
    // The signal is still there, as evidence, and says why it did not
    // reject; the entry carries the exemption in its rule key.
    let s = &l["signals"][0];
    assert_eq!(
        (s["kind"].as_str(), s["rejects"].as_bool()),
        (Some("injected"), Some(false))
    );
    assert_eq!(s["evidence"]["exempt"], true);
    let exempt_key = l["rule_key"].as_str().unwrap().to_owned();
    assert!(exempt_key.ends_with("+injected_exempt"), "{exempt_key}");
    assert_eq!(l["entry_list"][0]["rule_key"], exempt_key);
    // The catch-up walk does not take the exemption for a rule change.
    assert_eq!(ledger::sweep_all(&srv.state).await.unwrap(), 0);

    // An adjustment while the session stands at 120 s.
    let path = format!("/v1/admin/ledger/sessions/{sid}/adjustments");
    let (st, v) = admin
        .post(
            &path,
            json!({"delta_seconds": -100, "actor": "maria", "reason": "agreed",
                   "idempotency_key": "a-1"}),
        )
        .await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["ledger"]["payable_seconds"], 20.0);
    let (_, list) = viewer.get("/v1/ledger/sessions?below_zero=true").await;
    assert_eq!(list["sessions"], json!([]));

    // The exemption is withdrawn. The device's sessions are assessed
    // again without anyone marking them.
    let (st, v) = set(format!("devices/{device_id}"), json!({})).await;
    assert_eq!(st, 200, "{v}");
    ledger::run_until_idle(&srv.state).await.unwrap();
    let l = ledger_of(&viewer, sid).await;
    assert_eq!(l["accepted_seconds"], 0.0, "{l}");
    assert_eq!(l["rejected_by_reason"], json!({"injected": 120.0}));
    assert_eq!(l["signals"][0]["rejects"], true);
    assert!(!l["rule_key"]
        .as_str()
        .unwrap()
        .ends_with("+injected_exempt"));
    assert_eq!(l["entries"], 3);

    // The adjustment was within bounds when it was made. The later
    // assessment took the time it was made against away: the session
    // now stands below zero, and that is shown rather than hidden.
    assert_eq!(l["payable_seconds"], -100.0);
    let (st, list) = viewer.get("/v1/ledger/sessions?below_zero=true").await;
    assert_eq!(st, 200, "{list}");
    let ids: Vec<&str> = list["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["session_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec![sid.to_string()]);
    let (_, d) = viewer.get(&format!("/v1/ledger/devices/{device_id}")).await;
    assert_eq!(d["sessions_below_zero"], 1);
    srv.state.metrics.forget_ledger_totals();
    let text = viewer.get_raw("/metrics").await.text().await.unwrap();
    assert!(
        text.lines()
            .any(|l| l == "segcap_ledger_sessions_below_zero 1"),
        "{text}"
    );
    // Taking more away is refused; giving back is how it is put right.
    let (st, _) = admin
        .post(
            &path,
            json!({"delta_seconds": -1, "actor": "maria", "reason": "x", "idempotency_key": "a-2"}),
        )
        .await;
    assert_eq!(st, 400);
    let (st, v) = admin
        .post(
            &path,
            json!({"delta_seconds": 100, "actor": "maria", "reason": "the exemption ended",
                   "idempotency_key": "a-3"}),
        )
        .await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["ledger"]["payable_seconds"], 0.0);
    let (_, list) = viewer.get("/v1/ledger/sessions?below_zero=true").await;
    assert_eq!(list["sessions"], json!([]));
    srv.stop().await;
}

/// The catch-up walk reads a bounded number of sessions a pass, keeps
/// its place, and stops queueing while the queue is long.
#[tokio::test(flavor = "multi_thread")]
async fn the_catch_up_walk_is_bounded_and_keeps_its_place() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let db = &srv.state.db;
    let (device_id, _) = enroll_earlier(&srv, "A").await;
    // 1200 sessions nobody has assessed and nothing has queued (as
    // after an upgrade: the migration queues nothing).
    sqlx::query(
        "INSERT INTO sessions (id, device_id, started_at, state, meta, width, height, fps,
                               video_codec, encoder_name, hardware_encoder, segment_target_hns)
         SELECT gen_random_uuid(), $1, now() - interval '1 day', 'stopped', '{}'::jsonb,
                1920, 1080, 30, 'h264', 'x', false, 600000000
           FROM generate_series(1, 1200)",
    )
    .bind(device_id)
    .execute(db)
    .await
    .unwrap();
    sqlx::query("DELETE FROM ledger_dirty")
        .execute(db)
        .await
        .unwrap();
    let queued = || async {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM ledger_dirty")
            .fetch_one(db)
            .await
            .unwrap()
    };

    // One pass takes one batch, in id order, and remembers where it is.
    let first = ledger::sweep(&srv.state).await.unwrap();
    assert!(first > 0 && first < 1200, "{first}");
    assert_eq!(queued().await, first as i64);
    let (cursor, done): (Option<uuid::Uuid>, bool) =
        sqlx::query_as("SELECT cursor, done FROM ledger_catchup")
            .fetch_one(db)
            .await
            .unwrap();
    assert!(cursor.is_some() && !done);
    let below: i64 = sqlx::query_scalar("SELECT count(*) FROM sessions WHERE id <= $1")
        .bind(cursor)
        .fetch_one(db)
        .await
        .unwrap();
    assert_eq!(below, first as i64);

    // The rest follows pass by pass; at the end the walk is done and
    // further passes read nothing.
    let mut total = first;
    let mut passes = 1;
    while total < 1200 {
        let n = ledger::sweep(&srv.state).await.unwrap();
        assert!(n > 0 && n <= first);
        total += n;
        passes += 1;
        assert!(passes < 100);
    }
    assert_eq!(queued().await, 1200);
    // The pass after the last full batch finds the end.
    ledger::sweep(&srv.state).await.unwrap();
    let done: bool = sqlx::query_scalar("SELECT done FROM ledger_catchup")
        .fetch_one(db)
        .await
        .unwrap();
    assert!(done);
    assert_eq!(ledger::sweep(&srv.state).await.unwrap(), 0);

    // New rules start the walk over, but not into a long queue.
    let mut cfg = (*srv.state.config).clone();
    cfg.ledger.rules.idle_secs += 1;
    let other = AppState {
        config: Arc::new(cfg),
        ..srv.state.clone()
    };
    sqlx::query(
        "INSERT INTO ledger_dirty (session_id)
         SELECT gen_random_uuid() FROM generate_series(1, $1::int)",
    )
    .bind(ledger::CATCHUP_QUEUE_MAX as i32)
    .execute(db)
    .await
    .unwrap();
    let before = queued().await;
    assert_eq!(ledger::sweep(&other).await.unwrap(), 0);
    assert_eq!(queued().await, before);
    srv.stop().await;
}

/// A deletion entry written before deletions assessed what was final
/// first names no outcome: no final assessment was run, so the ledger
/// takes adjustments, as after `not_run`.
#[tokio::test(flavor = "multi_thread")]
async fn a_deletion_entry_without_an_outcome_counts_as_not_run() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let (sid, device) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
    sqlx::query(
        "INSERT INTO ledger_sessions (session_id, device_id, started_at, deleted_at, entries)
         VALUES ($1, $2, now(), now(), 1)",
    )
    .bind(sid)
    .bind(device)
    .execute(&srv.state.db)
    .await
    .unwrap();
    // As the first builds with deletions wrote it.
    sqlx::query(
        "INSERT INTO ledger_entries
                (session_id, device_id, seq, kind, rule_version, rule_key,
                 accepted_delta_hns, accepted_hns, adjusted_hns, assessed_through,
                 actor, reason, detail)
         VALUES ($1, $2, 1, 'deletion', 1, 'k', 0, 0, 0, 0, 'maria', 'left',
                 jsonb_build_object('deletion_id', 1))",
    )
    .bind(sid)
    .bind(device)
    .execute(&srv.state.db)
    .await
    .unwrap();
    let (st, v) = Api::new(&srv, ADMIN_TOKEN)
        .post(
            &format!("/v1/admin/ledger/sessions/{sid}/adjustments"),
            json!({"delta_seconds": 5, "actor": "maria", "reason": "x", "idempotency_key": "k"}),
        )
        .await;
    assert_eq!(st, 200, "{v}");
    let entry = v["entry_id"].as_i64().unwrap();
    let detail: serde_json::Value =
        sqlx::query_scalar("SELECT detail FROM ledger_entries WHERE id = $1")
            .bind(entry)
            .fetch_one(&srv.state.db)
            .await
            .unwrap();
    assert_eq!(detail["after_deletion"], true, "{detail}");
    assert_eq!(detail["final_assessment"], "not_run", "{detail}");
    srv.stop().await;
}

/// A closed ledger with no deletion entry to say what its last
/// assessment missed (not expected: every deletion writes one) stays
/// closed to adjustments.
#[tokio::test(flavor = "multi_thread")]
async fn a_deleted_ledger_without_a_deletion_entry_takes_no_adjustment() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let sid = uuid::Uuid::new_v4();
    sqlx::query(
        "INSERT INTO ledger_sessions (session_id, device_id, started_at, deleted_at)
         VALUES ($1, $2, now(), now())",
    )
    .bind(sid)
    .bind(uuid::Uuid::new_v4())
    .execute(&srv.state.db)
    .await
    .unwrap();
    let (st, v) = Api::new(&srv, ADMIN_TOKEN)
        .post(
            &format!("/v1/admin/ledger/sessions/{sid}/adjustments"),
            json!({"delta_seconds": 5, "actor": "maria", "reason": "x", "idempotency_key": "k"}),
        )
        .await;
    assert_eq!(st, 409, "{v}");
    srv.stop().await;
}
