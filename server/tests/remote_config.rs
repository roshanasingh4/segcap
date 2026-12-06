//! Remote configuration and the kill switch: what the server serves,
//! what it enforces by itself, and the audit trail of every change.

mod common;

use common::*;
use reqwest::{Method, StatusCode};
use segcap_core::model::SessionId;
use segcap_server::testing::{TestOptions, TestServer, ADMIN_TOKEN};
use serde_json::{json, Value};
use uuid::Uuid;

fn admin(srv: &TestServer) -> Api {
    Api::new(srv, ADMIN_TOKEN)
}

async fn set_default(srv: &TestServer, config: Value) -> Value {
    let (st, v) = admin(srv)
        .put(
            "/v1/admin/config/default",
            json!({"config": config, "actor": "ops", "reason": "test"}),
        )
        .await;
    assert_eq!(st, 200, "{v}");
    v
}

async fn set_device(srv: &TestServer, device: Uuid, config: Value) -> Value {
    let (st, v) = admin(srv)
        .put(
            &format!("/v1/admin/config/devices/{device}"),
            json!({"config": config, "actor": "ops", "reason": "test"}),
        )
        .await;
    assert_eq!(st, 200, "{v}");
    v
}

async fn device(srv: &TestServer, name: &str) -> (Uuid, Api) {
    let (id, token) = srv.enroll(name).await;
    (id, Api::new(srv, &token))
}

/// Try to register a new session; the status and body.
async fn try_register(api: &Api) -> (StatusCode, Value, SessionId) {
    let sid = SessionId(Uuid::new_v4());
    let (st, v) = api
        .put(&format!("/v1/sessions/{sid}"), json!(meta(sid)))
        .await;
    (st, v, sid)
}

/// Try to start the upload of segment `index`; the status and body.
async fn try_start(api: &Api, sid: SessionId, index: u32) -> (StatusCode, Value) {
    let (_, info) = segment(sid, index, 1, 500);
    api.post(
        &format!("/v1/sessions/{sid}/segments/{index}/uploads"),
        start_body(&info, &events_jsonl(), 5 * MIB),
    )
    .await
}

async fn metrics(srv: &TestServer) -> String {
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
async fn only_the_admin_token_changes_or_reads_the_stored_configuration() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let (id, dev) = device(&srv, "a").await;
    let body = json!({"config": {"killed": true}, "actor": "x", "reason": "y"});
    let routes = [
        (Method::GET, "/v1/admin/config".to_owned(), None),
        (Method::GET, "/v1/admin/config/audit".to_owned(), None),
        (Method::GET, format!("/v1/admin/config/devices/{id}"), None),
        (
            Method::PUT,
            "/v1/admin/config/default".to_owned(),
            Some(body.clone()),
        ),
        (
            Method::PUT,
            format!("/v1/admin/config/devices/{id}"),
            Some(body.clone()),
        ),
    ];
    for (method, path, body) in &routes {
        for api in [&Api::viewer(&srv), &dev, &Api::new(&srv, "nonsense")] {
            let (st, v) = api.call(method.clone(), path, body.clone()).await;
            assert_eq!(st, 401, "{method} {path}: {v}");
            assert_eq!(v["error"], "unauthorized");
        }
    }
    // Nothing was changed by any of that.
    let (st, v) = admin(&srv).get("/v1/admin/config").await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["default"], Value::Null);
    assert_eq!(v["default_effective"]["killed"], false);
    assert_eq!(v["devices"], json!([]));
    // The admin token is not a viewer token.
    assert_eq!(admin(&srv).get("/v1/sessions").await.0, 401);
    // And a device reads only its own effective configuration.
    assert_eq!(Api::viewer(&srv).get("/v1/config").await.0, 401);
    assert_eq!(admin(&srv).get("/v1/config").await.0, 401);
}

#[tokio::test]
async fn without_an_admin_token_on_the_server_the_admin_routes_refuse_everyone() {
    let Some(srv) = TestServer::start_with(TestOptions {
        admin_token: None,
        ..Default::default()
    })
    .await
    else {
        return;
    };
    for token in [ADMIN_TOKEN, segcap_server::testing::VIEWER_TOKEN, ""] {
        let api = Api::new(&srv, token);
        let (st, v) = api.get("/v1/admin/config").await;
        assert_eq!(st, 403, "{v}");
        assert_eq!(v["error"], "forbidden");
        let (st, _) = api
            .put(
                "/v1/admin/config/default",
                json!({"config": {"killed": true}, "actor": "x", "reason": "y"}),
            )
            .await;
        assert_eq!(st, 403);
    }
    // Devices are served the built-in configuration all the same.
    let (_, dev) = device(&srv, "a").await;
    let (st, v) = dev.get("/v1/config").await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["config"]["capture_allowed"], true);
}

#[tokio::test]
async fn every_change_is_versioned_and_leaves_an_audit_row_with_actor_and_reason() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let a = admin(&srv);
    let dev = Uuid::new_v4();

    // A change without an actor or a reason is refused, and so is a
    // field the server does not know.
    for bad in [
        json!({"config": {"killed": true}}),
        json!({"config": {"killed": true}, "actor": "ops"}),
        json!({"config": {"killed": true}, "actor": " ", "reason": "why"}),
        json!({"config": {"killed": true}, "actor": "ops", "reason": ""}),
        json!({"config": {"kiled": true}, "actor": "ops", "reason": "typo"}),
        json!({"config": {"apps": {"mode": "allow", "list": []}}, "actor": "ops", "reason": "r"}),
        json!({"config": {"min_client_version": "new"}, "actor": "ops", "reason": "r"}),
    ] {
        let (st, v) = a.put("/v1/admin/config/default", bad.clone()).await;
        assert_eq!(st, 400, "{bad}: {v}");
    }
    let (_, v) = a.get("/v1/admin/config/audit").await;
    assert_eq!(v["entries"], json!([]), "a refused change leaves no row");

    let (st, v) = a
        .put(
            "/v1/admin/config/default",
            json!({"config": {"max_bitrate_kbps": 8000,
                              "apps": {"mode": "block", "list": [" Steam.EXE "]}},
                   "actor": "maria", "reason": "cap bitrate for the pilot"}),
        )
        .await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["version"], 1);
    assert_eq!(v["scope"], "default");
    assert_eq!(v["config"]["apps"]["list"], json!(["steam.exe"]));

    let (st, v) = a
        .put(
            &format!("/v1/admin/config/devices/{dev}"),
            json!({"config": {"killed": true}, "actor": "jon", "reason": "suspected replay"}),
        )
        .await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["version"], 1);
    assert_eq!(v["device_id"], dev.to_string());

    // A caller that read version 1 and lost a race is told so.
    let (st, v) = a
        .put(
            "/v1/admin/config/default",
            json!({"config": {}, "actor": "maria", "reason": "back to built-in",
                   "expected_version": 1}),
        )
        .await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["version"], 2);
    let (st, v) = a
        .put(
            "/v1/admin/config/default",
            json!({"config": {"killed": true}, "actor": "late", "reason": "stale read",
                   "expected_version": 1}),
        )
        .await;
    assert_eq!(st, 409, "{v}");

    // The trail: newest first, every change once, with who and why and
    // the document before and after.
    let (st, v) = a.get("/v1/admin/config/audit").await;
    assert_eq!(st, 200, "{v}");
    let e = v["entries"].as_array().unwrap();
    assert_eq!(e.len(), 3, "{v}");
    assert_eq!(e[0]["action"], "clear");
    assert_eq!(e[0]["actor"], "maria");
    assert_eq!(e[0]["reason"], "back to built-in");
    assert_eq!(e[0]["version"], 2);
    assert_eq!(e[0]["before"]["max_bitrate_kbps"], 8000);
    assert_eq!(e[0]["after"], json!({}));
    assert_eq!(e[1]["scope"], dev.to_string());
    assert_eq!(e[1]["actor"], "jon");
    assert_eq!(e[1]["reason"], "suspected replay");
    assert_eq!(e[1]["before"], Value::Null);
    assert_eq!(e[1]["after"], json!({"killed": true}));
    assert_eq!(e[2]["action"], "set");
    assert_eq!(e[2]["version"], 1);
    // Paged, and by scope.
    let (_, page) = a.get("/v1/admin/config/audit?limit=2").await;
    assert_eq!(page["entries"].as_array().unwrap().len(), 2);
    let before = page["next_before"].as_i64().unwrap();
    let (_, rest) = a
        .get(&format!("/v1/admin/config/audit?limit=2&before={before}"))
        .await;
    assert_eq!(rest["entries"].as_array().unwrap().len(), 1);
    assert_eq!(rest["next_before"], Value::Null);
    let (_, own) = a.get(&format!("/v1/admin/config/audit?scope={dev}")).await;
    assert_eq!(own["entries"].as_array().unwrap().len(), 1);
    assert_eq!(a.get("/v1/admin/config/audit?limit=0").await.0, 400);

    // The list shows the default and the device documents.
    let (_, list) = a.get("/v1/admin/config").await;
    assert_eq!(list["default"]["version"], 2);
    assert_eq!(list["devices"].as_array().unwrap().len(), 1);
    let (_, one) = a.get(&format!("/v1/admin/config/devices/{dev}")).await;
    assert_eq!(one["stored"]["config"]["killed"], true);
    assert_eq!(one["effective"]["killed"], true);
    assert_eq!(one["effective"]["killed_for_all"], false);
}

#[tokio::test]
async fn a_device_fetches_its_configuration_with_an_etag() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let (id, dev) = device(&srv, "a").await;
    let (_, other) = device(&srv, "b").await;

    let first = dev.get_raw("/v1/config").await;
    assert_eq!(first.status(), 200);
    let etag = first.headers()["etag"].to_str().unwrap().to_owned();
    let body: Value = first.json().await.unwrap();
    assert_eq!(body["config_etag"], etag);
    assert_eq!(
        body["config"],
        json!({"capture_allowed": true, "upload_allowed": true, "killed": false,
               "killed_for_all": false,
               "apps": {"mode": "any", "list": []}, "max_bitrate_kbps": null,
               "min_client_version": null, "default_version": 0, "device_version": 0})
    );

    let conditional = |api: &Api, tag: String| {
        let req = api
            .http
            .get(format!("{}/v1/config", api.base))
            .bearer_auth(&api.token)
            .header("if-none-match", tag);
        async move { req.send().await.unwrap() }
    };
    let again = conditional(&dev, etag.clone()).await;
    assert_eq!(again.status(), 304);
    assert_eq!(again.headers()["etag"].to_str().unwrap(), etag);
    assert!(again.text().await.unwrap().is_empty());

    // A change of the default reaches every device; a change for one
    // device reaches that device only.
    set_default(
        &srv,
        json!({"max_bitrate_kbps": 6000, "min_client_version": "0.1.0"}),
    )
    .await;
    let changed = conditional(&dev, etag.clone()).await;
    assert_eq!(changed.status(), 200);
    let etag2 = changed.headers()["etag"].to_str().unwrap().to_owned();
    assert_ne!(etag2, etag);
    let body: Value = changed.json().await.unwrap();
    assert_eq!(body["config"]["max_bitrate_kbps"], 6000);
    assert_eq!(body["config"]["min_client_version"], "0.1.0");
    assert_eq!(body["config"]["default_version"], 1);

    let other_tag = other.get_raw("/v1/config").await.headers()["etag"]
        .to_str()
        .unwrap()
        .to_owned();
    set_device(
        &srv,
        id,
        json!({"apps": {"mode": "allow", "list": ["code.exe", "chrome.exe"]}}),
    )
    .await;
    let mine = conditional(&dev, etag2.clone()).await;
    assert_eq!(mine.status(), 200);
    let body: Value = mine.json().await.unwrap();
    assert_eq!(body["config"]["apps"]["mode"], "allow");
    assert_eq!(body["config"]["max_bitrate_kbps"], 6000, "inherited");
    assert_eq!(body["config"]["device_version"], 1);
    assert_eq!(conditional(&other, other_tag).await.status(), 304);
}

#[tokio::test]
async fn the_heartbeat_answers_with_the_configuration_when_asked() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let (_, dev) = device(&srv, "a").await;
    // A client that does not know about remote configuration gets the
    // answer it always got.
    let (st, v) = dev.post("/v1/heartbeat", json!({})).await;
    assert_eq!(st, 204);
    assert_eq!(v, Value::Null);

    // A client that holds nothing sends an empty tag.
    let (st, v) = dev.post("/v1/heartbeat", json!({"config_etag": ""})).await;
    assert_eq!(st, 200, "{v}");
    let etag = v["config_etag"].as_str().unwrap().to_owned();
    assert_eq!(v["config"]["killed"], false);
    // With the current tag there is nothing to send.
    let (st, v) = dev
        .post("/v1/heartbeat", json!({"config_etag": etag}))
        .await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["config_etag"], etag);
    assert_eq!(v["config"], Value::Null);
    // The same tag as `GET /v1/config` serves.
    let fetched = dev.get_raw("/v1/config").await;
    assert_eq!(fetched.headers()["etag"].to_str().unwrap(), etag);

    // The kill switch arrives with the next heartbeat.
    set_default(&srv, json!({"killed": true})).await;
    let (st, v) = dev
        .post("/v1/heartbeat", json!({"config_etag": etag}))
        .await;
    assert_eq!(st, 200, "{v}");
    assert_ne!(v["config_etag"], etag);
    assert_eq!(v["config"]["killed"], true);
    assert_eq!(v["config"]["killed_for_all"], true);
    // The tag is not kept with the heartbeat.
    let hb: Value = sqlx::query_scalar("SELECT last_heartbeat FROM devices LIMIT 1")
        .fetch_one(&srv.state.db)
        .await
        .unwrap();
    assert!(hb.get("config_etag").is_none(), "{hb}");
}

#[tokio::test]
async fn the_kill_switch_refuses_new_sessions_and_new_uploads_of_one_device() {
    let Some(srv) = TestServer::start_with(TestOptions {
        verify_workers: 0,
        ..Default::default()
    })
    .await
    else {
        return;
    };
    let (bad_id, bad) = device(&srv, "bad").await;
    let (_, good) = device(&srv, "good").await;
    // Both have a session; the bad one has an upload in flight.
    let (st, _, bad_session) = try_register(&bad).await;
    assert_eq!(st, 200);
    let (st, _, good_session) = try_register(&good).await;
    assert_eq!(st, 200);
    let (data, info) = segment(bad_session, 0, 1, 500);
    let events = events_jsonl();
    let base = format!("/v1/sessions/{bad_session}/segments/0");
    let (st, started) = bad
        .post(
            &format!("{base}/uploads"),
            start_body(&info, &events, 5 * MIB),
        )
        .await;
    assert_eq!(st, 200, "{started}");
    let (upload_id, parts) = upload_all(&started, &data, &events).await;

    set_device(&srv, bad_id, json!({"killed": true})).await;

    // No new session.
    let (st, v, refused_session) = try_register(&bad).await;
    assert_eq!(st, 403, "{v}");
    assert_eq!(v["error"], "device_disabled");
    assert!(
        v["message"].as_str().unwrap().contains("this device"),
        "{v}"
    );
    let known: i64 = sqlx::query_scalar("SELECT count(*) FROM sessions WHERE id = $1")
        .bind(refused_session.0)
        .fetch_one(&srv.state.db)
        .await
        .unwrap();
    assert_eq!(known, 0, "a refused session leaves no row");
    // No new upload, for an existing session either; nothing is created
    // in storage for it.
    let (st, v) = try_start(&bad, bad_session, 1).await;
    assert_eq!(st, 403, "{v}");
    assert_eq!(v["error"], "device_disabled");
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM segments WHERE session_id = $1")
        .bind(bad_session.0)
        .fetch_one(&srv.state.db)
        .await
        .unwrap();
    assert_eq!(rows, 1, "only the upload that was already in flight");
    // Resuming the upload in flight is a new start too.
    let (st, v) = try_start(&bad, bad_session, 0).await;
    assert_eq!(st, 403, "{v}");
    // What is not refused: registering the session it already has again
    // (idempotent), its heartbeat, and completing the upload whose bytes
    // are already in storage.
    let (st, v) = bad
        .put(
            &format!("/v1/sessions/{bad_session}"),
            json!(meta(bad_session)),
        )
        .await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["created"], false);
    assert_eq!(bad.post("/v1/heartbeat", json!({})).await.0, 204);
    let (st, v) = bad
        .post(
            &format!("{base}/complete"),
            json!({"upload_id": upload_id, "parts": parts}),
        )
        .await;
    assert_eq!(st, 202, "{v}");

    // The other device is not touched.
    assert_eq!(try_register(&good).await.0, 200);
    assert_eq!(try_start(&good, good_session, 0).await.0, 200);

    let text = metrics(&srv).await;
    assert_eq!(metric(&text, "segcap_config_kill_switch_all"), 0.0);
    assert_eq!(metric(&text, "segcap_config_kill_switch_devices"), 1.0);
    assert_eq!(
        metric(
            &text,
            "segcap_config_refusals_total{code=\"device_disabled\"}"
        ),
        3.0
    );
    assert_eq!(
        text.lines()
            .filter(|l| l.starts_with("segcap_config_refusals_total{"))
            .count(),
        4,
        "a closed set of codes"
    );

    // Switched on again, the device carries on.
    set_device(&srv, bad_id, json!({})).await;
    assert_eq!(try_register(&bad).await.0, 200);
    assert_eq!(try_start(&bad, bad_session, 1).await.0, 200);
}

/// The switch for all devices is the emergency stop. A device's own
/// document can add a kill; it cannot lift the one that is on for
/// everyone, or a single stale or mistaken document would keep a device
/// recording through a stop that was meant for all.
#[tokio::test]
async fn the_kill_switch_for_all_devices_cannot_be_lifted_for_one() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let (_, a) = device(&srv, "a").await;
    let (b_id, b) = device(&srv, "b").await;
    let (st, _, a_session) = try_register(&a).await;
    assert_eq!(st, 200);
    let (st, _, b_session) = try_register(&b).await;
    assert_eq!(st, 200);
    set_default(&srv, json!({"killed": true})).await;
    set_device(&srv, b_id, json!({"killed": false})).await;

    let (st, v, _) = try_register(&a).await;
    assert_eq!(st, 403);
    assert_eq!(v["error"], "device_disabled");
    assert!(
        v["message"].as_str().unwrap().contains("all devices"),
        "{v}"
    );
    assert_eq!(try_start(&a, a_session, 0).await.0, 403);
    // A device that enrolls while the switch is on is refused as well.
    let (_, late) = device(&srv, "late").await;
    assert_eq!(try_register(&late).await.0, 403);
    // The one whose own document says "not killed" is refused like the
    // rest, and is told the switch is on for all.
    let (st, v, _) = try_register(&b).await;
    assert_eq!(st, 403, "{v}");
    assert_eq!(v["error"], "device_disabled");
    assert!(
        v["message"].as_str().unwrap().contains("all devices"),
        "{v}"
    );
    assert_eq!(try_start(&b, b_session, 0).await.0, 403);
    let (_, c) = b.get("/v1/config").await;
    assert_eq!(
        (
            c["config"]["killed"].as_bool(),
            c["config"]["killed_for_all"].as_bool()
        ),
        (Some(true), Some(true)),
        "{c}"
    );
    let text = metrics(&srv).await;
    assert_eq!(metric(&text, "segcap_config_kill_switch_all"), 1.0);
    assert_eq!(metric(&text, "segcap_config_kill_switch_devices"), 0.0);

    // Switched on again for all: the device's document counts again,
    // and it can still add a kill of its own.
    set_default(&srv, json!({})).await;
    assert_eq!(try_start(&b, b_session, 0).await.0, 200);
    set_device(&srv, b_id, json!({"killed": true})).await;
    assert_eq!(try_start(&b, b_session, 1).await.0, 403);
    assert_eq!(try_start(&a, a_session, 0).await.0, 200);
}

/// A document written by a newer server version (after a rollback, or
/// while two versions run side by side) may hold a field this version
/// does not know. Reading it must not fail: what this version does know
/// in it, the kill switch above all, still applies. Writing stays
/// strict.
#[tokio::test]
async fn a_stored_document_with_an_unknown_field_is_still_read_and_enforced() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let (id, dev) = device(&srv, "a").await;
    let (st, _, sid) = try_register(&dev).await;
    assert_eq!(st, 200);
    set_device(&srv, id, json!({"killed": true})).await;
    set_default(&srv, json!({"max_bitrate_kbps": 900})).await;
    let n = sqlx::query(
        "UPDATE remote_config SET config = config || '{\"a_later_field\": {\"x\": 1}}'::jsonb",
    )
    .execute(&srv.state.db)
    .await
    .unwrap()
    .rows_affected();
    assert_eq!(n, 2);

    let (st, v, _) = try_register(&dev).await;
    assert_eq!(st, 403, "{v}");
    assert_eq!(v["error"], "device_disabled");
    assert_eq!(try_start(&dev, sid, 0).await.0, 403);
    let (st, c) = dev.get("/v1/config").await;
    assert_eq!(st, 200, "{c}");
    assert_eq!(c["config"]["killed"], true);
    assert_eq!(c["config"]["max_bitrate_kbps"], 900);
    assert!(c["config"].get("unreadable").is_none(), "{c}");
    let (st, list) = admin(&srv).get("/v1/admin/config").await;
    assert_eq!(st, 200, "{list}");

    // The write path refuses what it does not know.
    let (st, v) = admin(&srv)
        .put(
            &format!("/v1/admin/config/devices/{id}"),
            json!({"config": {"a_later_field": 1}, "actor": "ops", "reason": "test"}),
        )
        .await;
    assert!(st == 400 || st == 422, "{st} {v}");
}

/// A stored document this version cannot read at all (a known field of
/// the wrong type) must not turn into "no configuration": that would
/// lift a kill. And it must not be a 500, which a recorder retries as a
/// passing fault. The device is refused, clearly, until the document is
/// stored again; the ledger does not assess under a policy it cannot
/// read.
#[tokio::test]
async fn a_stored_document_that_cannot_be_read_refuses_the_device_and_is_no_server_error() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let (id, dev) = device(&srv, "a").await;
    let (_, other) = device(&srv, "b").await;
    let (st, _, sid) = try_register(&dev).await;
    assert_eq!(st, 200);
    assert_eq!(try_start(&dev, sid, 0).await.0, 200);
    set_device(&srv, id, json!({"killed": true})).await;
    sqlx::query(
        "UPDATE remote_config SET config = '{\"killed\": \"yes\"}'::jsonb WHERE device_id = $1",
    )
    .bind(id)
    .execute(&srv.state.db)
    .await
    .unwrap();

    let (st, v, _) = try_register(&dev).await;
    assert_eq!(st, 403, "{v}");
    assert_eq!(v["error"], "device_disabled");
    assert!(
        v["message"].as_str().unwrap().contains("cannot be read"),
        "{v}"
    );
    let (st, v) = try_start(&dev, sid, 1).await;
    assert_eq!(st, 403, "{v}");
    assert_eq!(v["error"], "device_disabled");
    // The device can still ask what applies to it, and is told.
    let (st, c) = dev.get("/v1/config").await;
    assert_eq!(st, 200, "{c}");
    assert_eq!(c["config"]["unreadable"], true);
    // Another device is not touched by it.
    assert_eq!(try_register(&other).await.0, 200);
    // The administrator can still list and repair.
    let (st, list) = admin(&srv).get("/v1/admin/config").await;
    assert_eq!(st, 200, "{list}");
    // The ledger agrees with the gate: no assessment under a policy
    // that cannot be read. The session stays queued.
    assert!(segcap_server::ledger::assess_session(&srv.state, sid.0)
        .await
        .is_err());

    set_device(&srv, id, json!({})).await;
    assert_eq!(try_start(&dev, sid, 1).await.0, 200);
    assert_eq!(try_register(&dev).await.0, 200);
    segcap_server::ledger::assess_session(&srv.state, sid.0)
        .await
        .unwrap();

    // The same for the default document: every device is refused.
    set_default(&srv, json!({"killed": false})).await;
    sqlx::query("UPDATE remote_config SET config = '{\"apps\": 7}'::jsonb WHERE scope = 'default'")
        .execute(&srv.state.db)
        .await
        .unwrap();
    for d in [&dev, &other] {
        let (st, v, _) = try_register(d).await;
        assert_eq!(st, 403, "{v}");
        assert_eq!(v["error"], "device_disabled");
    }
    set_default(&srv, json!({})).await;
    assert_eq!(try_register(&other).await.0, 200);
}

/// The trail of changes takes rows and nothing else.
#[tokio::test]
async fn the_audit_trail_of_configuration_changes_cannot_be_rewritten() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let (id, _) = device(&srv, "a").await;
    set_device(&srv, id, json!({"killed": true})).await;
    set_default(&srv, json!({"killed": false})).await;
    let db = &srv.state.db;
    for sql in [
        "UPDATE remote_config_audit SET actor = 'someone else'",
        "UPDATE remote_config_audit SET reason = reason",
        "DELETE FROM remote_config_audit",
        "TRUNCATE remote_config_audit",
    ] {
        let err = sqlx::query(sql).execute(db).await.unwrap_err();
        assert!(err.to_string().contains("append-only"), "{sql}: {err}");
    }
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM remote_config_audit WHERE actor = 'ops'")
        .fetch_one(db)
        .await
        .unwrap();
    assert_eq!(n, 2);
}

#[tokio::test]
async fn capture_and_upload_permissions_are_enforced_separately() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let (id, dev) = device(&srv, "a").await;
    let (st, _, sid) = try_register(&dev).await;
    assert_eq!(st, 200);

    set_device(&srv, id, json!({"capture_allowed": false})).await;
    let (st, v, _) = try_register(&dev).await;
    assert_eq!(st, 403, "{v}");
    assert_eq!(v["error"], "capture_not_allowed");
    // What was recorded before still goes up.
    assert_eq!(try_start(&dev, sid, 0).await.0, 200);

    set_device(&srv, id, json!({"upload_allowed": false})).await;
    let (st, v) = try_start(&dev, sid, 1).await;
    assert_eq!(st, 403, "{v}");
    assert_eq!(v["error"], "upload_not_allowed");
    // A session can still be registered: the recorder keeps its files
    // until uploads are allowed again.
    assert_eq!(try_register(&dev).await.0, 200);

    set_device(&srv, id, json!({})).await;
    assert_eq!(try_start(&dev, sid, 1).await.0, 200);
}

#[tokio::test]
async fn a_client_below_the_minimum_version_gets_no_new_session() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let (_, dev) = device(&srv, "a").await;
    set_default(&srv, json!({"min_client_version": "0.2.0"})).await;
    // The server knows a version only from a heartbeat. Before the
    // first one nothing is refused.
    assert_eq!(try_register(&dev).await.0, 200);
    assert_eq!(
        dev.post("/v1/heartbeat", json!({"app_version": "0.1.9"}))
            .await
            .0,
        204
    );
    let (st, v, _) = try_register(&dev).await;
    assert_eq!(st, 403, "{v}");
    assert_eq!(v["error"], "client_too_old");
    assert!(v["message"].as_str().unwrap().contains("0.2.0"), "{v}");
    assert_eq!(
        dev.post("/v1/heartbeat", json!({"app_version": "0.2.0"}))
            .await
            .0,
        204
    );
    assert_eq!(try_register(&dev).await.0, 200);
}
