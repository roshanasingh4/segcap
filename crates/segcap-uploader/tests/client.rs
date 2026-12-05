//! The API client against the real server (in-process, throwaway Postgres
//! database, s3s-fs storage). Needs `TEST_DATABASE_URL`; skipped otherwise.
//! These tests do not touch the journal.

use segcap_core::journal::PartRow;
use segcap_core::model::{SegmentInfo, SessionId, SessionMeta, SessionState, VideoCodec};
use segcap_server::mp4scan::{scan, synth};
use segcap_server::testing::{TestServer, ENROLL_KEY};
use segcap_uploader::client::{Heartbeat, PartUrl};
use segcap_uploader::{completed_parts, enroll, ApiClient};
use sha2::{Digest, Sha256};
use std::io::Cursor;
use std::time::Duration;

const MIB: u64 = 1024 * 1024;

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
        hardware_encoder: false,
        audio: false,
        input_events: true,
        segment_target_hns: 60_000_000,
    }
}

#[tokio::test]
async fn enroll_register_upload_verify() {
    let Some(srv) = TestServer::start().await else {
        return;
    };

    // Wrong key is a typed server error.
    let err = enroll(&srv.base_url, "nope", "PC", "Windows")
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some("unauthorized"));
    assert!(!err.is_transient());

    let e = enroll(&srv.base_url, ENROLL_KEY, "DESKTOP-UP", "Windows 11")
        .await
        .unwrap();
    let api = ApiClient::new(&format!("{}/", srv.base_url), &e.token);

    let sid = SessionId::new();
    assert!(api.register_session(&meta(sid)).await.unwrap());
    assert!(!api.register_session(&meta(sid)).await.unwrap());
    api.set_session_state(sid, SessionState::Recording, None)
        .await
        .unwrap();
    api.post_event(sid, "crash_recovered", &serde_json::json!({}), 1)
        .await
        .unwrap();
    api.heartbeat(&Heartbeat {
        session_id: Some(sid),
        backlog_segments: 1,
        ..Default::default()
    })
    .await
    .unwrap();

    // Two-part segment through presigned URLs.
    let data = synth::simple_segment(2, 60, 50_000, 0);
    let r = scan(&mut Cursor::new(&data)).unwrap();
    let info = SegmentInfo {
        session_id: sid,
        index: 0,
        start_hns: r.fragments[0].start_hns,
        duration_hns: r.duration_hns(),
        size_bytes: data.len() as u64,
        sha256: hex::encode(Sha256::digest(&data)),
        recovered: false,
    };
    let events = b"{\"t_hns\":1,\"type\":\"mouse_move\",\"x\":0,\"y\":0}\n".to_vec();
    let events_sha = hex::encode(Sha256::digest(&events));
    let start = api
        .start_upload(&info, events.len() as u64, &events_sha, 5 * MIB)
        .await
        .unwrap();
    assert_eq!(start.video_parts.len(), 2);

    let mut parts = Vec::new();
    for p in &start.video_parts {
        let chunk = data[p.offset as usize..(p.offset + p.size) as usize].to_vec();
        let etag = api.put_presigned_bytes(&p.url, chunk.into()).await.unwrap();
        parts.push((p.part_number, etag));
    }
    api.put_presigned_bytes(&start.events_url, events.clone().into())
        .await
        .unwrap();

    // A bogus upload id is the documented "start over" signal.
    let err = api
        .complete_upload(sid, 0, "bogus", &parts)
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some("upload_expired"));

    let state = api
        .complete_upload(sid, 0, &start.upload_id, &parts)
        .await
        .unwrap();
    assert_eq!(state, "uploaded");
    let mut verified = false;
    for _ in 0..200 {
        let s = api.segment_status(sid, 0).await.unwrap();
        if s.state == "verified" {
            verified = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(verified);

    // A tampered presigned URL is a storage error, flagged for refresh.
    let pos = start.events_url.find("X-Amz-Signature=").unwrap() + "X-Amz-Signature=".len();
    let mut bad = start.events_url.clone().into_bytes();
    bad[pos] = if bad[pos] == b'0' { b'1' } else { b'0' };
    let bad = String::from_utf8(bad).unwrap();
    let err = api
        .put_presigned_bytes(&bad, vec![1u8; events.len()].into())
        .await
        .unwrap_err();
    assert!(err.is_expired_url(), "{err}");
    // Errors never echo the presigned URL or the storage response body.
    let shown = format!("{err} {err:?}");
    assert!(!shown.contains("X-Amz"), "{shown}");
}

#[test]
fn completed_parts_ignores_size_mismatches() {
    let layout = vec![
        PartUrl {
            part_number: 1,
            url: String::new(),
            offset: 0,
            size: 10,
        },
        PartUrl {
            part_number: 2,
            url: String::new(),
            offset: 10,
            size: 4,
        },
    ];
    let done = vec![
        PartRow {
            part_number: 1,
            etag: "\"a\"".into(),
            size: 10,
        },
        PartRow {
            part_number: 2,
            etag: "\"b\"".into(),
            size: 5,
        },
        PartRow {
            part_number: 3,
            etag: "\"c\"".into(),
            size: 4,
        },
    ];
    let c = completed_parts(&layout, &done);
    assert_eq!(c.len(), 1);
    assert_eq!(c[&1], "\"a\"");
}
