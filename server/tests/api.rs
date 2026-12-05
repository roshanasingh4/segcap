//! End-to-end tests against the real server, a throwaway Postgres database
//! and an in-process S3 fake. Skipped (with a notice) unless
//! `TEST_DATABASE_URL` is set.

use reqwest::{Method, StatusCode};
use segcap_core::model::{SegmentInfo, SessionId, SessionMeta, VideoCodec};
use segcap_server::mp4scan::{scan, synth};
use segcap_server::testing::{TestServer, VIEWER_TOKEN};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io::Cursor;
use std::time::Duration;

const MIB: u64 = 1024 * 1024;

struct Api {
    http: reqwest::Client,
    base: String,
    token: String,
}

impl Api {
    fn new(srv: &TestServer, token: &str) -> Self {
        Self {
            http: reqwest::Client::new(),
            base: srv.base_url.clone(),
            token: token.to_owned(),
        }
    }

    async fn call(&self, method: Method, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        let mut req = self
            .http
            .request(method, format!("{}{path}", self.base))
            .bearer_auth(&self.token);
        if let Some(b) = body {
            req = req.json(&b);
        }
        let resp = req.send().await.expect("request");
        let status = resp.status();
        let text = resp.text().await.unwrap();
        let v = if text.is_empty() {
            Value::Null
        } else {
            serde_json::from_str(&text).unwrap_or(Value::String(text))
        };
        (status, v)
    }
    async fn get(&self, path: &str) -> (StatusCode, Value) {
        self.call(Method::GET, path, None).await
    }
    async fn post(&self, path: &str, body: Value) -> (StatusCode, Value) {
        self.call(Method::POST, path, Some(body)).await
    }
    async fn put(&self, path: &str, body: Value) -> (StatusCode, Value) {
        self.call(Method::PUT, path, Some(body)).await
    }
}

fn meta(id: SessionId) -> SessionMeta {
    SessionMeta {
        session_id: id,
        started_at: "2026-12-05T10:00:00Z".into(),
        device_name: "DESKTOP-TEST".into(),
        os_version: "Windows 11 26100".into(),
        width: 1920,
        height: 1080,
        fps: 30,
        video_codec: VideoCodec::H264,
        encoder_name: "Test Encoder".into(),
        hardware_encoder: true,
        audio: false,
        input_events: true,
        segment_target_hns: 60_000_000,
    }
}

fn sha(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

/// A synthetic segment and the `SegmentInfo` the recorder would report.
fn segment(
    id: SessionId,
    index: u32,
    fragments: usize,
    sample_size: u32,
) -> (Vec<u8>, SegmentInfo) {
    let start_ticks = index as u64 * fragments as u64 * 60 * 3000;
    let data = synth::simple_segment(fragments, 60, sample_size, start_ticks);
    let r = scan(&mut Cursor::new(&data)).unwrap();
    let info = SegmentInfo {
        session_id: id,
        index,
        start_hns: r.fragments[0].start_hns,
        duration_hns: r.duration_hns(),
        size_bytes: data.len() as u64,
        sha256: sha(&data),
        recovered: false,
    };
    (data, info)
}

fn events_jsonl() -> Vec<u8> {
    b"{\"t_hns\":100,\"type\":\"mouse_move\",\"x\":1,\"y\":2}\n\
{\"t_hns\":200,\"type\":\"key\",\"vk\":65,\"scan\":30,\"down\":true,\"modifiers\":{\"ctrl\":false,\"shift\":false,\"alt\":false,\"win\":false}}\n"
        .to_vec()
}

async fn put_bytes(url: &str, data: Vec<u8>) -> String {
    let resp = reqwest::Client::new()
        .put(url)
        .body(data)
        .send()
        .await
        .expect("presigned PUT");
    assert!(
        resp.status().is_success(),
        "PUT {}: {}",
        resp.status(),
        resp.text().await.unwrap()
    );
    resp.headers()
        .get("etag")
        .map(|v| v.to_str().unwrap().to_owned())
        .unwrap_or_default()
}

fn start_body(info: &SegmentInfo, events: &[u8], part_size: u64) -> Value {
    json!({
        "info": info,
        "events_size_bytes": events.len(),
        "events_sha256": sha(events),
        "part_size": part_size,
    })
}

/// Upload every part and the events file; returns (upload_id, parts json).
async fn upload_all(start: &Value, data: &[u8], events: &[u8]) -> (String, Vec<Value>) {
    let mut parts = Vec::new();
    for p in start["video_parts"].as_array().unwrap() {
        let off = p["offset"].as_u64().unwrap() as usize;
        let size = p["size"].as_u64().unwrap() as usize;
        let etag = put_bytes(p["url"].as_str().unwrap(), data[off..off + size].to_vec()).await;
        assert!(!etag.is_empty(), "storage returned no ETag");
        parts.push(json!({"part_number": p["part_number"], "etag": etag}));
    }
    put_bytes(start["events_url"].as_str().unwrap(), events.to_vec()).await;
    (start["upload_id"].as_str().unwrap().to_owned(), parts)
}

async fn wait_state(api: &Api, sid: SessionId, index: u32, want: &str) -> Value {
    let path = format!("/v1/sessions/{sid}/segments/{index}");
    for _ in 0..200 {
        let (st, v) = api.get(&path).await;
        assert_eq!(st, 200, "{v}");
        if v["state"] == want {
            return v;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("segment {index} never reached {want}");
}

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
    let viewer = Api::new(&srv, VIEWER_TOKEN);
    // Device tokens cannot use read routes; viewer can.
    assert_eq!(dev.get("/v1/sessions").await.0, 401);
    assert_eq!(dev.get("/v1/devices").await.0, 401);
    let (st, v) = viewer.get("/v1/devices").await;
    assert_eq!(st, 200);
    assert_eq!(v["devices"][0]["device_id"], device_id.to_string());
    // Viewer cannot write.
    let sid = SessionId::new();
    assert_eq!(
        viewer
            .put(&format!("/v1/sessions/{sid}"), json!(meta(sid)))
            .await
            .0,
        401
    );
    // The enrollment key is not a device token.
    let enroll = Api::new(&srv, segcap_server::testing::ENROLL_KEY);
    assert_eq!(
        enroll
            .put(&format!("/v1/sessions/{sid}"), json!(meta(sid)))
            .await
            .0,
        401
    );
    // No header at all.
    let r = reqwest::get(srv.url("/v1/sessions")).await.unwrap();
    assert_eq!(r.status(), 401);
    // Bad input to enroll.
    let (st, v) = Api::new(&srv, segcap_server::testing::ENROLL_KEY)
        .post("/v1/devices", json!({"name": "", "os_version": "y"}))
        .await;
    assert_eq!(
        (st, v["error"].as_str()),
        (StatusCode::BAD_REQUEST, Some("invalid"))
    );

    // Heartbeat lands on the device.
    let (st, _) = dev
        .post(
            "/v1/heartbeat",
            json!({"session_id": null, "backlog_segments": 3, "backlog_bytes": 5,
                   "cpu_percent": 4.2, "gpu_percent": 7.0, "encoder": "enc", "app_version": "0.1.0"}),
        )
        .await;
    assert_eq!(st, 204);
    let (_, v) = viewer.get("/v1/devices").await;
    assert_eq!(v["devices"][0]["last_heartbeat"]["backlog_segments"], 3);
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
async fn session_registration_is_idempotent_and_owned() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let (_, t1) = srv.enroll("A").await;
    let (_, t2) = srv.enroll("B").await;
    let a = Api::new(&srv, &t1);
    let b = Api::new(&srv, &t2);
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

    // Another device cannot claim or write to it.
    let (st, v) = b.put(&path, json!(meta(sid))).await;
    assert_eq!(
        (st, v["error"].as_str()),
        (StatusCode::FORBIDDEN, Some("forbidden"))
    );
    let (st, _) = b
        .post(&format!("{path}/state"), json!({"state": "stopped"}))
        .await;
    assert_eq!(st, 403);
    let (st, _) = b
        .post(
            &format!("{path}/events"),
            json!({"kind": "x", "client_event_id": 1}),
        )
        .await;
    assert_eq!(st, 403);
    let (st, _) = b.get(&format!("{path}/segments/0")).await;
    assert_eq!(st, 403);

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
    let (st, _) = a
        .post(
            &format!("/v1/sessions/{other}/state"),
            json!({"state": "stopped"}),
        )
        .await;
    assert_eq!(st, 404);

    // State change shows up for the viewer.
    let (st, _) = a
        .post(&format!("{path}/state"), json!({"state": "interrupted"}))
        .await;
    assert_eq!(st, 204);
    let (st, _) = a
        .post(&format!("{path}/state"), json!({"state": "bogus"}))
        .await;
    assert_eq!(st, 400);
    let viewer = Api::new(&srv, VIEWER_TOKEN);
    let (st, v) = viewer.get("/v1/sessions?limit=10").await;
    assert_eq!(st, 200);
    assert_eq!(v["sessions"][0]["state"], "interrupted");
    assert_eq!(v["sessions"][0]["device_name"], "A");
    assert_eq!(viewer.get("/v1/sessions?limit=0").await.0, 400);
}

#[tokio::test]
async fn multipart_upload_verify_and_playlist() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let (_, token) = srv.enroll("A").await;
    let dev = Api::new(&srv, &token);
    let viewer = Api::new(&srv, VIEWER_TOKEN);
    let sid = SessionId::new();
    assert_eq!(
        dev.put(&format!("/v1/sessions/{sid}"), json!(meta(sid)))
            .await
            .0,
        200
    );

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
    put_bytes(resumed["events_url"].as_str().unwrap(), events.clone()).await;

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
    // So does a different events file.
    let (st, _) = dev
        .post(&up, start_body(&info, b"other events\n", 5 * MIB))
        .await;
    assert_eq!(st, 409);
    // A tombstone for a segment the server holds is ignored.
    let (st, _) = dev
        .post(
            &format!("/v1/sessions/{sid}/events"),
            json!({"kind": "segment_lost", "detail": {"index": 0, "reason": "x"}, "client_event_id": 9}),
        )
        .await;
    assert_eq!(st, 204);
    let (_, v) = dev.get(&format!("/v1/sessions/{sid}/segments/0")).await;
    assert_eq!(v["state"], "verified");

    // Events route parses the JSONL.
    let (st, v) = viewer
        .get(&format!("/v1/sessions/{sid}/segments/0/events"))
        .await;
    assert_eq!(st, 200);
    assert_eq!(v.as_array().unwrap().len(), 2);
    assert_eq!(v[1]["type"], "key");

    // Playlist while recording: EVENT, no ENDLIST.
    let r = viewer
        .http
        .get(srv.url(&format!("/v1/sessions/{sid}/playlist.m3u8")))
        .bearer_auth(VIEWER_TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()["content-type"], "application/vnd.apple.mpegurl");
    assert_eq!(r.headers()["cache-control"], "no-store");
    let m3u8 = r.text().await.unwrap();
    assert!(!m3u8.contains("#EXT-X-ENDLIST"));
    let report = scan(&mut Cursor::new(&data)).unwrap();
    let lines: Vec<&str> = m3u8.lines().collect();
    assert_eq!(
        &lines[..6],
        &[
            "#EXTM3U",
            "#EXT-X-VERSION:7",
            "#EXT-X-TARGETDURATION:2",
            "#EXT-X-MEDIA-SEQUENCE:0",
            "#EXT-X-PLAYLIST-TYPE:EVENT",
            "#EXT-X-INDEPENDENT-SEGMENTS",
        ]
    );
    let map = lines[6];
    assert!(map.starts_with("#EXT-X-MAP:URI=\""), "{map}");
    assert!(
        map.ends_with(&format!("\",BYTERANGE=\"{}@0\"", report.init_len)),
        "{map}"
    );
    let url = map.split('"').nth(1).unwrap().to_owned();
    for (i, f) in report.fragments.iter().enumerate() {
        assert_eq!(lines[7 + i * 3], "#EXTINF:2.000000,");
        assert_eq!(
            lines[8 + i * 3],
            format!("#EXT-X-BYTERANGE:{}@{}", f.len, f.offset)
        );
        assert_eq!(lines[9 + i * 3], url);
    }
    assert_eq!(lines.len(), 7 + 3 * report.fragments.len());

    // The presigned GET serves the byte ranges the playlist names.
    let f = &report.fragments[1];
    let r = reqwest::Client::new()
        .get(&url)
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

    // Stop the session: ENDLIST appears.
    assert_eq!(
        dev.post(
            &format!("/v1/sessions/{sid}/state"),
            json!({"state": "stopped"})
        )
        .await
        .0,
        204
    );
    let (_, text) = viewer
        .get(&format!("/v1/sessions/{sid}/playlist.m3u8"))
        .await;
    assert!(text.as_str().unwrap().ends_with("#EXT-X-ENDLIST\n"));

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
    dev.put(&format!("/v1/sessions/{sid}"), json!(meta(sid)))
        .await;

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
    assert!(
        v["error"].as_str().unwrap().contains("checksum_mismatch"),
        "{v}"
    );
    // complete on a failed segment asks for a new upload.
    let (st, _) = dev
        .post(&complete, json!({"upload_id": upload_id, "parts": parts}))
        .await;
    assert_eq!(st, 409);

    // A new start after `failed` begins a fresh upload.
    let (st, again) = dev.post(&up, start_body(&info, &events, 5 * MIB)).await;
    assert_eq!(st, 200);
    assert_ne!(again["upload_id"], start["upload_id"]);
    let (upload_id, parts) = upload_all(&again, &data, &events).await;
    let (st, _) = dev
        .post(&complete, json!({"upload_id": upload_id, "parts": parts}))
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
    dev.put(&format!("/v1/sessions/{sid}"), json!(meta(sid)))
        .await;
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
    let (_, start) = dev
        .post(
            &format!("/v1/sessions/{sid}/segments/1/uploads"),
            start_body(&info, &events, 5 * MIB),
        )
        .await;
    let (upload_id, parts) = upload_all(&start, &junk, &events).await;
    dev.post(
        &format!("/v1/sessions/{sid}/segments/1/complete"),
        json!({"upload_id": upload_id, "parts": parts}),
    )
    .await;
    let v = wait_state(&dev, sid, 1, "failed").await;
    assert!(v["error"].as_str().unwrap().contains("probe failed"), "{v}");
}

#[tokio::test]
async fn upload_request_validation() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let (_, token) = srv.enroll("A").await;
    let dev = Api::new(&srv, &token);
    let sid = SessionId::new();
    dev.put(&format!("/v1/sessions/{sid}"), json!(meta(sid)))
        .await;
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
    let viewer = Api::new(&srv, VIEWER_TOKEN);
    let sid = SessionId::new();
    dev.put(&format!("/v1/sessions/{sid}"), json!(meta(sid)))
        .await;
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

    // Segment 1 verified after a lost segment 0: playlist has a gap first.
    let (data, info) = segment(sid, 1, 2, 500);
    let events1 = events_jsonl();
    let (_, start) = dev
        .post(
            &format!("/v1/sessions/{sid}/segments/1/uploads"),
            start_body(&info, &events1, 5 * MIB),
        )
        .await;
    let (upload_id, parts) = upload_all(&start, &data, &events1).await;
    dev.post(
        &format!("/v1/sessions/{sid}/segments/1/complete"),
        json!({"upload_id": upload_id, "parts": parts}),
    )
    .await;
    wait_state(&dev, sid, 1, "verified").await;
    dev.post(
        &format!("/v1/sessions/{sid}/state"),
        json!({"state": "stopped"}),
    )
    .await;
    let (_, text) = viewer
        .get(&format!("/v1/sessions/{sid}/playlist.m3u8"))
        .await;
    let text = text.as_str().unwrap();
    // Gap of 4 s (segment 1 starts at 2 fragments x 2 s) split into 2 s pieces.
    assert_eq!(text.matches("#EXT-X-GAP").count(), 2, "{text}");
    assert_eq!(text.matches("#EXT-X-DISCONTINUITY").count(), 1);
    assert!(text.find("#EXT-X-GAP").unwrap() < text.find("#EXT-X-MAP").unwrap());
    assert!(text.ends_with("#EXT-X-ENDLIST\n"));
}

#[tokio::test]
async fn job_queue_claims_are_exclusive_and_failures_back_off() {
    use segcap_server::jobs;
    use segcap_server::testing::TestOptions;
    let Some(srv) = TestServer::start_with(TestOptions {
        verify_workers: 0,
        ..Default::default()
    })
    .await
    else {
        return;
    };
    let db = &srv.state.db;
    for _ in 0..5 {
        sqlx::query("INSERT INTO jobs (kind, payload) VALUES ('test_noop', '{}')")
            .execute(db)
            .await
            .unwrap();
    }
    // Ten concurrent claimers, five jobs: each job is claimed exactly once.
    let handles: Vec<_> = (0..10)
        .map(|_| {
            let db = db.clone();
            tokio::spawn(async move { jobs::claim(&db).await.unwrap().map(|j| j.id) })
        })
        .collect();
    let mut ids = Vec::new();
    for h in handles {
        ids.extend(h.await.unwrap());
    }
    assert_eq!(ids.len(), 5);
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), 5);
    assert!(jobs::claim(db).await.unwrap().is_none(), "leases hold");

    // An unknown kind fails: retried later with backoff, then buried.
    sqlx::query("DELETE FROM jobs").execute(db).await.unwrap();
    sqlx::query("INSERT INTO jobs (kind, payload, max_attempts) VALUES ('test_noop', '{}', 2)")
        .execute(db)
        .await
        .unwrap();
    assert!(jobs::run_one(&srv.state).await.unwrap());
    let (attempts, locked, future, err): (i32, bool, bool, Option<String>) = sqlx::query_as(
        "SELECT attempts, locked_at IS NOT NULL, run_at > now(), last_error FROM jobs",
    )
    .fetch_one(db)
    .await
    .unwrap();
    assert_eq!((attempts, locked, future), (1, false, true));
    assert!(err.unwrap().contains("unknown job kind"));
    assert!(
        !jobs::run_one(&srv.state).await.unwrap(),
        "not runnable yet"
    );
    sqlx::query("UPDATE jobs SET run_at = now()")
        .execute(db)
        .await
        .unwrap();
    assert!(jobs::run_one(&srv.state).await.unwrap());
    let dead: bool = sqlx::query_scalar("SELECT dead_at IS NOT NULL FROM jobs")
        .fetch_one(db)
        .await
        .unwrap();
    assert!(dead);
    assert!(
        !jobs::run_one(&srv.state).await.unwrap(),
        "dead jobs are not claimed"
    );
}
