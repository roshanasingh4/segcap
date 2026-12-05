//! Journal-driven end-to-end tests: real journal, real uploader, real
//! server (in-process) and s3s-fs storage. Need `TEST_DATABASE_URL`;
//! skipped otherwise.
//!
//! Most tests use synthetic fMP4 files and the server's own scanner as the
//! prober so they can shape files precisely. `recorder_to_playlist` runs
//! the real recorder pipeline (segmenter over checked-in H.264/AAC
//! fixtures) and the production prober (`segcap_core::fmp4::probe`).

use segcap_core::fmp4::ProbeReport;
use segcap_core::journal::{Journal, PartRow};
use segcap_core::model::{
    events_file_name, segment_file_name, SegmentInfo, SegmentState, SessionId, SessionMeta,
    SessionState, VideoCodec,
};
use segcap_server::mp4scan::{scan, synth};
use segcap_server::testing::{TestOptions, TestServer, ENROLL_KEY, VIEWER_TOKEN};
use segcap_server::verify::SegmentProber;
use segcap_uploader::{enroll, ApiClient, CancellationToken, Uploader, UploaderConfig};
use sha2::{Digest, Sha256};
use std::io::Cursor;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

const MIB: u64 = 1024 * 1024;

fn meta(id: SessionId) -> SessionMeta {
    SessionMeta {
        session_id: id,
        started_at: "2026-12-05T10:00:00Z".into(),
        device_name: "DESKTOP-E2E".into(),
        os_version: "Windows 11 26100".into(),
        width: 1920,
        height: 1080,
        fps: 30,
        video_codec: VideoCodec::H264,
        encoder_name: "Test Encoder".into(),
        hardware_encoder: false,
        audio: false,
        input_events: true,
        segment_target_hns: 40_000_000,
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    journal: Journal,
    session: SessionId,
    session_dir: std::path::PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let journal = Journal::open(&dir.path().join("journal.db")).unwrap();
        let session = SessionId::new();
        let session_dir = dir.path().join(session.to_string());
        std::fs::create_dir_all(&session_dir).unwrap();
        journal
            .create_session(&meta(session), &session_dir)
            .unwrap();
        Self {
            _dir: dir,
            journal,
            session,
            session_dir,
        }
    }

    /// Write and seal segment `index` (2 fragments of 2 s each).
    fn seal(&self, index: u32, sample_size: u32) -> (SegmentInfo, Vec<u8>) {
        let path = self.session_dir.join(segment_file_name(index));
        let events_path = self.session_dir.join(events_file_name(index));
        self.journal
            .begin_segment(self.session, index, &path, &events_path)
            .unwrap();
        let data = synth::simple_segment(2, 60, sample_size, index as u64 * 360_000);
        std::fs::write(&path, &data).unwrap();
        std::fs::write(
            &events_path,
            format!(
                "{{\"t_hns\":{},\"type\":\"mouse_move\",\"x\":1,\"y\":1}}\n",
                index
            ),
        )
        .unwrap();
        let r = scan(&mut Cursor::new(&data)).unwrap();
        let info = SegmentInfo {
            session_id: self.session,
            index,
            start_hns: r.fragments[0].start_hns,
            duration_hns: r.duration_hns(),
            size_bytes: data.len() as u64,
            sha256: hex::encode(Sha256::digest(&data)),
            recovered: false,
        };
        self.journal.seal_segment(&info).unwrap();
        (info, data)
    }

    fn state(&self, index: u32) -> SegmentState {
        self.journal
            .segment(self.session, index)
            .unwrap()
            .unwrap()
            .state
    }

    fn path(&self, index: u32) -> std::path::PathBuf {
        self.session_dir.join(segment_file_name(index))
    }
}

async fn token(srv: &TestServer) -> String {
    enroll(&srv.base_url, ENROLL_KEY, "DESKTOP-E2E", "Windows 11")
        .await
        .unwrap()
        .token
}

fn start_uploader(
    srv: &TestServer,
    token: &str,
    journal: &Journal,
    max_retries: u32,
) -> (
    CancellationToken,
    tokio::task::JoinHandle<anyhow::Result<()>>,
    segcap_uploader::UploaderHandle,
) {
    let mut cfg = UploaderConfig::new(&srv.base_url, token, journal.clone());
    cfg.part_size = 5 * MIB;
    cfg.max_retries = max_retries;
    let up = Uploader::new(cfg).unwrap();
    let handle = up.handle();
    let stop = CancellationToken::new();
    let task = tokio::spawn(up.run(stop.clone()));
    (stop, task, handle)
}

async fn wait_for(what: &str, mut cond: impl FnMut() -> bool) {
    for _ in 0..600 {
        if cond() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for {what}");
}

#[tokio::test]
async fn uploads_and_verifies_sealed_segments() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let token = token(&srv).await;
    let fx = Fixture::new();
    fx.seal(0, 1000);
    fx.journal
        .log_event(fx.session, "crash_recovered", &serde_json::json!({"n": 1}))
        .unwrap();

    let (stop, task, handle) = start_uploader(&srv, &token, &fx.journal, 3);
    wait_for("segment 0 verified", || {
        fx.state(0) == SegmentState::Verified
    })
    .await;

    // A segment sealed while running is picked up on notify.
    fx.seal(1, 1000);
    handle.notify();
    wait_for("segment 1 verified", || {
        fx.state(1) == SegmentState::Verified
    })
    .await;

    fx.journal
        .set_session_state(fx.session, SessionState::Stopped)
        .unwrap();
    handle.notify();
    let viewer = reqwest::Client::new();
    let url = srv.url(&format!("/v1/sessions/{}", fx.session));
    let mut detail = serde_json::Value::Null;
    for _ in 0..100 {
        detail = viewer
            .get(&url)
            .bearer_auth(VIEWER_TOKEN)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if detail["state"] == "stopped"
            && detail["events"].as_array().is_some_and(|e| !e.is_empty())
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(detail["state"], "stopped");
    assert_eq!(detail["events"][0]["kind"], "crash_recovered");
    assert_eq!(detail["segment_counts"]["verified"], 2);
    assert!(fx.journal.unsent_events().unwrap().is_empty());
    assert!(fx.journal.session(fx.session).unwrap().unwrap().registered);

    // Stats are published periodically; wait for them to catch up.
    let mut rx = handle.stats();
    let stats = tokio::time::timeout(
        Duration::from_secs(5),
        rx.wait_for(|s| s.verified_segments == 2 && s.backlog_segments == 0),
    )
    .await
    .expect("stats never reported both segments")
    .unwrap()
    .clone();
    assert!(stats.bytes_uploaded > 0);
    assert_eq!(stats.backlog_segments, 0);

    stop.cancel();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn resumes_from_journaled_parts() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let token = token(&srv).await;
    let fx = Fixture::new();
    // ~12 MB: three 5 MiB parts.
    let (info, data) = fx.seal(0, 70_000);

    // Simulate a previous run that uploaded part 1 and then died.
    let api = ApiClient::new(&srv.base_url, &token);
    api.register_session(&meta(fx.session)).await.unwrap();
    fx.journal.mark_session_registered(fx.session).unwrap();
    let events = std::fs::read(fx.session_dir.join(events_file_name(0))).unwrap();
    let start = api
        .start_upload(
            &info,
            events.len() as u64,
            &hex::encode(Sha256::digest(&events)),
            5 * MIB,
        )
        .await
        .unwrap();
    let p1 = &start.video_parts[0];
    let etag = api
        .put_presigned(
            &p1.url,
            reqwest::Body::from(data[..p1.size as usize].to_vec()),
            p1.size,
        )
        .await
        .unwrap();
    fx.journal
        .start_upload(fx.session, 0, &start.upload_id)
        .unwrap();
    fx.journal
        .record_part(
            fx.session,
            0,
            &PartRow {
                part_number: 1,
                etag,
                size: p1.size,
            },
        )
        .unwrap();

    let (stop, task, handle) = start_uploader(&srv, &token, &fx.journal, 3);
    wait_for("segment verified", || fx.state(0) == SegmentState::Verified).await;
    // Only parts 2 and 3 (plus the events file) went over the wire.
    let sent = handle.stats().borrow().bytes_uploaded;
    assert!(
        sent <= data.len() as u64 - 5 * MIB,
        "re-sent part 1: {sent}"
    );
    stop.cancel();
    task.await.unwrap().unwrap();
}

/// Fails every probe, so the server marks each upload `failed`.
struct RejectProber;
impl SegmentProber for RejectProber {
    fn probe(&self, _: &Path) -> anyhow::Result<ProbeReport> {
        anyhow::bail!("rejected by test prober")
    }
}

#[tokio::test]
async fn repeated_server_rejection_ends_in_lost() {
    let Some(srv) = TestServer::start_with(TestOptions {
        prober: Arc::new(RejectProber),
        ..Default::default()
    })
    .await
    else {
        return;
    };
    let token = token(&srv).await;
    let fx = Fixture::new();
    fx.seal(0, 1000);
    let (stop, task, _handle) = start_uploader(&srv, &token, &fx.journal, 1);
    wait_for("segment lost", || fx.state(0) == SegmentState::Lost).await;

    // The tombstone reaches the server.
    let api = ApiClient::new(&srv.base_url, &token);
    let mut state = String::new();
    for _ in 0..100 {
        state = api.segment_status(fx.session, 0).await.unwrap().state;
        if state == "lost" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(state, "lost");
    stop.cancel();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn missing_or_modified_file_is_lost() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let token = token(&srv).await;
    let fx = Fixture::new();
    fx.seal(0, 1000);
    fx.seal(1, 1000);
    std::fs::remove_file(fx.path(0)).unwrap();
    let mut data = std::fs::read(fx.path(1)).unwrap();
    data[100] ^= 1;
    std::fs::write(fx.path(1), data).unwrap();

    let (stop, task, _handle) = start_uploader(&srv, &token, &fx.journal, 3);
    wait_for("both lost", || {
        fx.state(0) == SegmentState::Lost && fx.state(1) == SegmentState::Lost
    })
    .await;
    let api = ApiClient::new(&srv.base_url, &token);
    let mut ok = false;
    for _ in 0..100 {
        let a = api.segment_status(fx.session, 0).await.map(|s| s.state);
        let b = api.segment_status(fx.session, 1).await.map(|s| s.state);
        if matches!((a.as_deref(), b.as_deref()), (Ok("lost"), Ok("lost"))) {
            ok = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(ok, "server never saw the tombstones");
    stop.cancel();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn recorder_to_playlist() {
    use segcap_core::model::HNS_PER_SEC;
    use segcap_core::segmenter::{Segmenter, SegmenterConfig};
    use segcap_core::sim::SimInput;

    let Some(srv) = TestServer::start_with(TestOptions {
        prober: Arc::new(segcap_server::verify::CoreProber),
        ..Default::default()
    })
    .await
    else {
        return;
    };
    let token = token(&srv).await;

    // Record 10 s of real H.264 + AAC into 4 s segments.
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../segcap-core/tests/fixtures");
    let input = SimInput::load(
        &fixtures.join("testsrc2_160x90_30fps_10s.h264"),
        Some(&fixtures.join("sine440_22050_mono_10s.aac")),
        30,
    )
    .unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let journal = Journal::open(&tmp.path().join("journal.db")).unwrap();
    let id = SessionId::new();
    let dir = tmp.path().join(id.to_string());
    let target = 4 * HNS_PER_SEC;
    let mut m = meta(id);
    m.width = input.video.width;
    m.height = input.video.height;
    m.audio = true;
    m.segment_target_hns = target;
    journal.create_session(&m, &dir).unwrap();

    // Upload while recording: the uploader is notified on every seal.
    let (stop, task, handle) = start_uploader(&srv, &token, &journal, 3);
    let mut seg = Segmenter::new(
        SegmenterConfig {
            session_id: id,
            dir,
            segment_target: target,
            video: input.video.clone(),
            audio: input.audio.clone(),
        },
        journal.clone(),
    )
    .unwrap();
    for s in input.samples(input.video_frames() as u64) {
        if seg.push(s).unwrap().is_some() {
            handle.notify();
        }
    }
    seg.finish().unwrap();
    handle.notify();

    let rows = journal.segments(id).unwrap();
    assert_eq!(rows.len(), 3);
    let j = journal.clone();
    wait_for("all segments verified", || {
        j.segments(id)
            .unwrap()
            .iter()
            .all(|r| r.state == SegmentState::Verified)
    })
    .await;

    // The finished session's playlist lists all three files.
    let mut text = String::new();
    for _ in 0..100 {
        text = reqwest::Client::new()
            .get(srv.url(&format!("/v1/sessions/{id}/playlist.m3u8")))
            .bearer_auth(VIEWER_TOKEN)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        if text.ends_with("#EXT-X-ENDLIST\n") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(text.ends_with("#EXT-X-ENDLIST\n"), "{text}");
    assert_eq!(text.matches("#EXT-X-MAP:").count(), 3, "{text}");
    assert_eq!(text.matches("#EXT-X-DISCONTINUITY").count(), 2);
    // 1 s GOPs: one fragment per second of video.
    assert_eq!(text.matches("#EXTINF:").count(), 10, "{text}");
    stop.cancel();
    task.await.unwrap().unwrap();
}
