//! Helpers shared by the integration tests.
#![allow(dead_code)]

use reqwest::{Method, StatusCode};
use segcap_core::model::{SegmentInfo, SessionId, SessionMeta, VideoCodec};
use segcap_server::mp4scan::{scan, synth};
use segcap_server::testing::{TestServer, VIEWER_TOKEN};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io::Cursor;
use std::time::Duration;

pub const MIB: u64 = 1024 * 1024;

pub struct Api {
    pub http: reqwest::Client,
    pub base: String,
    pub token: String,
}

impl Api {
    pub fn new(srv: &TestServer, token: &str) -> Self {
        Self {
            // Redirects are inspected, not followed.
            http: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap(),
            base: srv.base_url.clone(),
            token: token.to_owned(),
        }
    }

    pub fn viewer(srv: &TestServer) -> Self {
        Self::new(srv, VIEWER_TOKEN)
    }

    pub async fn call(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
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
    pub async fn get(&self, path: &str) -> (StatusCode, Value) {
        self.call(Method::GET, path, None).await
    }
    pub async fn post(&self, path: &str, body: Value) -> (StatusCode, Value) {
        self.call(Method::POST, path, Some(body)).await
    }
    pub async fn put(&self, path: &str, body: Value) -> (StatusCode, Value) {
        self.call(Method::PUT, path, Some(body)).await
    }

    /// Raw GET, for headers and redirects.
    pub async fn get_raw(&self, path: &str) -> reqwest::Response {
        self.http
            .get(format!("{}{path}", self.base))
            .bearer_auth(&self.token)
            .send()
            .await
            .expect("request")
    }

    pub async fn playlist(&self, sid: SessionId) -> String {
        let r = self
            .get_raw(&format!("/v1/sessions/{sid}/playlist.m3u8"))
            .await;
        assert_eq!(r.status(), 200);
        r.text().await.unwrap()
    }

    pub async fn register(&self, sid: SessionId) {
        let (st, v) = self
            .put(&format!("/v1/sessions/{sid}"), json!(meta(sid)))
            .await;
        assert_eq!(st, 200, "{v}");
    }

    pub async fn set_state(&self, sid: SessionId, body: Value) -> StatusCode {
        self.post(&format!("/v1/sessions/{sid}/state"), body)
            .await
            .0
    }

    pub async fn tombstone(&self, sid: SessionId, index: u64, event_id: i64) -> StatusCode {
        self.post(
            &format!("/v1/sessions/{sid}/events"),
            json!({"kind": "segment_lost", "detail": {"index": index, "reason": "test"},
                   "client_event_id": event_id}),
        )
        .await
        .0
    }

    /// Start, upload everything and complete. Returns the start response.
    pub async fn upload(&self, data: &[u8], info: &SegmentInfo, events: &[u8]) -> Value {
        let base = format!("/v1/sessions/{}/segments/{}", info.session_id, info.index);
        let (st, start) = self
            .post(
                &format!("{base}/uploads"),
                start_body(info, events, 5 * MIB),
            )
            .await;
        assert_eq!(st, 200, "{start}");
        let (upload_id, parts) = upload_all(&start, data, events).await;
        let (st, v) = self
            .post(
                &format!("{base}/complete"),
                json!({"upload_id": upload_id, "parts": parts}),
            )
            .await;
        assert_eq!(st, 202, "{v}");
        start
    }
}

pub fn meta(id: SessionId) -> SessionMeta {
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

pub fn sha(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

/// A synthetic segment of `fragments` 2 s fragments, placed on the session
/// timeline right after the previous index, and the `SegmentInfo` the
/// recorder would report.
pub fn segment(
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

pub fn events_jsonl() -> Vec<u8> {
    b"{\"t_hns\":100,\"type\":\"mouse_move\",\"x\":1,\"y\":2}\n\
{\"t_hns\":200,\"type\":\"key\",\"vk\":65,\"scan\":30,\"down\":true,\"modifiers\":{\"ctrl\":false,\"shift\":false,\"alt\":false,\"win\":false}}\n"
        .to_vec()
}

/// PUT to a presigned URL; returns (status, ETag).
pub async fn try_put(url: &str, data: Vec<u8>) -> (StatusCode, String) {
    let resp = reqwest::Client::new()
        .put(url)
        // Explicit, as the uploader does: the length is part of the
        // signature, and an empty body would otherwise carry none.
        .header(reqwest::header::CONTENT_LENGTH, data.len())
        .body(data)
        .send()
        .await
        .expect("presigned PUT");
    let etag = resp
        .headers()
        .get("etag")
        .map(|v| v.to_str().unwrap().to_owned())
        .unwrap_or_default();
    (resp.status(), etag)
}

pub async fn put_bytes(url: &str, data: Vec<u8>) -> String {
    let (st, etag) = try_put(url, data).await;
    assert!(st.is_success(), "PUT failed: {st}");
    etag
}

pub fn start_body(info: &SegmentInfo, events: &[u8], part_size: u64) -> Value {
    json!({
        "info": info,
        "events_size_bytes": events.len(),
        "events_sha256": sha(events),
        "part_size": part_size,
    })
}

/// Upload every part and the events file; returns (upload_id, parts json).
pub async fn upload_all(start: &Value, data: &[u8], events: &[u8]) -> (String, Vec<Value>) {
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

pub async fn wait_state(api: &Api, sid: SessionId, index: u32, want: &str) -> Value {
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
