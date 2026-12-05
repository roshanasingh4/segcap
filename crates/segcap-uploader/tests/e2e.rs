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
        self.begin(index);
        self.finish(index, sample_size)
    }

    /// Open segment `index` in the journal (`Recording`).
    fn begin(&self, index: u32) {
        let path = self.session_dir.join(segment_file_name(index));
        let events_path = self.session_dir.join(events_file_name(index));
        self.journal
            .begin_segment(self.session, index, &path, &events_path)
            .unwrap();
    }

    /// Write and seal a segment opened with [`Fixture::begin`].
    fn finish(&self, index: u32, sample_size: u32) -> (SegmentInfo, Vec<u8>) {
        let path = self.session_dir.join(segment_file_name(index));
        let events_path = self.session_dir.join(events_file_name(index));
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
    // The final state carries the number of segments the session produced.
    assert_eq!(detail["segment_count"], 2);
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
        .put_presigned_bytes(&p1.url, data[..p1.size as usize].to_vec().into())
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

async fn session_detail(srv: &TestServer, session: SessionId) -> serde_json::Value {
    reqwest::Client::new()
        .get(srv.url(&format!("/v1/sessions/{session}")))
        .bearer_auth(VIEWER_TOKEN)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

/// A session can reach its final state while its last segment is still
/// being sealed. The final state then goes out without a segment count, and
/// the server keeps the playlist open; once the count is known the state is
/// sent again with it, and only then does the playlist end.
#[tokio::test]
async fn segment_count_follows_a_final_state_sent_without_it() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let token = token(&srv).await;
    let fx = Fixture::new();
    fx.seal(0, 1000);
    fx.begin(1);
    fx.journal
        .set_session_state(fx.session, SessionState::Stopped)
        .unwrap();
    let playlist = || async {
        reqwest::Client::new()
            .get(srv.url(&format!("/v1/sessions/{}/playlist.m3u8", fx.session)))
            .bearer_auth(VIEWER_TOKEN)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap()
    };

    let (stop, task, handle) = start_uploader(&srv, &token, &fx.journal, 3);
    wait_for("segment 0 verified", || {
        fx.state(0) == SegmentState::Verified
    })
    .await;
    let mut detail = serde_json::Value::Null;
    for _ in 0..200 {
        detail = session_detail(&srv, fx.session).await;
        if detail["state"] == "stopped" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(detail["state"], "stopped");
    assert_eq!(detail["segment_count"], serde_json::Value::Null);
    let open = playlist().await;
    assert!(open.contains("segments/0/media"), "{open}");
    assert!(!open.contains("#EXT-X-ENDLIST"), "{open}");

    // The last segment is sealed: the count goes out, the playlist ends.
    fx.finish(1, 1000);
    handle.notify();
    wait_for("segment 1 verified", || {
        fx.state(1) == SegmentState::Verified
    })
    .await;
    let mut text = String::new();
    for _ in 0..200 {
        text = playlist().await;
        if text.ends_with("#EXT-X-ENDLIST\n") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(text.ends_with("#EXT-X-ENDLIST\n"), "{text}");
    assert!(text.starts_with(&open), "{text}");
    assert_eq!(session_detail(&srv, fx.session).await["segment_count"], 2);
    stop.cancel();
    task.await.unwrap().unwrap();
}

/// The session directory itself is unreachable (an unplugged volume): that
/// says nothing about the file, so the segment is retried, not tombstoned,
/// and uploads once the directory is back.
#[tokio::test]
async fn unreachable_session_directory_is_retried_not_lost() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let token = token(&srv).await;
    let fx = Fixture::new();
    fx.seal(0, 1000);
    let away = fx.session_dir.with_extension("away");
    std::fs::rename(&fx.session_dir, &away).unwrap();

    let (stop, task, _handle) = start_uploader(&srv, &token, &fx.journal, 3);
    // Several tries, each recorded, none of them a verdict.
    wait_for("retries while the directory is away", || {
        let row = fx.journal.segment(fx.session, 0).unwrap().unwrap();
        assert_eq!(row.state, SegmentState::Sealed, "{:?}", row.last_error);
        row.attempts >= 2
    })
    .await;
    let row = fx.journal.segment(fx.session, 0).unwrap().unwrap();
    assert!(
        row.last_error
            .as_deref()
            .unwrap_or("")
            .contains("not reachable"),
        "{:?}",
        row.last_error
    );
    let lost_events = fx
        .journal
        .events(fx.session)
        .unwrap()
        .into_iter()
        .filter(|e| e.1 == "segment_lost")
        .count();
    assert_eq!(lost_events, 0);

    std::fs::rename(&away, &fx.session_dir).unwrap();
    wait_for("segment verified", || fx.state(0) == SegmentState::Verified).await;
    stop.cancel();
    task.await.unwrap().unwrap();
}

/// Puts segment `index` in `Uploading`, as a previous run that got as far as
/// starting the upload would have left it.
async fn begin_upload(srv: &TestServer, token: &str, fx: &Fixture, info: &SegmentInfo) {
    let api = ApiClient::new(&srv.base_url, token);
    api.register_session(&meta(fx.session)).await.unwrap();
    fx.journal.mark_session_registered(fx.session).unwrap();
    let events = std::fs::read(fx.session_dir.join(events_file_name(info.index))).unwrap();
    let start = api
        .start_upload(
            info,
            events.len() as u64,
            &hex::encode(Sha256::digest(&events)),
            5 * MIB,
        )
        .await
        .unwrap();
    fx.journal
        .start_upload(fx.session, info.index, &start.upload_id)
        .unwrap();
    assert_eq!(fx.state(info.index), SegmentState::Uploading);
}

/// A file that disappears while its segment is `Uploading` must not be
/// retried forever: the upload is reset and the sealed-file check decides.
#[tokio::test]
async fn file_missing_while_uploading_is_lost() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let token = token(&srv).await;
    let fx = Fixture::new();
    let (info, _) = fx.seal(0, 1000);
    begin_upload(&srv, &token, &fx, &info).await;
    std::fs::remove_file(fx.path(0)).unwrap();

    let (stop, task, _handle) = start_uploader(&srv, &token, &fx.journal, 3);
    wait_for("segment lost", || fx.state(0) == SegmentState::Lost).await;
    let row = fx.journal.segment(fx.session, 0).unwrap().unwrap();
    assert_eq!(row.upload_id, None, "the upload was reset first");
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

/// The same, but the whole directory is away: reset, retried, and uploaded
/// from scratch when it returns.
#[tokio::test]
async fn directory_missing_while_uploading_recovers() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let token = token(&srv).await;
    let fx = Fixture::new();
    let (info, _) = fx.seal(0, 1000);
    begin_upload(&srv, &token, &fx, &info).await;
    let away = fx.session_dir.with_extension("away");
    std::fs::rename(&fx.session_dir, &away).unwrap();

    let (stop, task, _handle) = start_uploader(&srv, &token, &fx.journal, 3);
    wait_for("upload reset, then retried as sealed", || {
        let row = fx.journal.segment(fx.session, 0).unwrap().unwrap();
        assert_ne!(row.state, SegmentState::Lost, "{:?}", row.last_error);
        row.state == SegmentState::Sealed
            && row
                .last_error
                .as_deref()
                .unwrap_or("")
                .contains("not reachable")
    })
    .await;

    std::fs::rename(&away, &fx.session_dir).unwrap();
    wait_for("segment verified", || fx.state(0) == SegmentState::Verified).await;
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

    // Poll the playlist while the uploads land. Every rendering extends
    // the previous one; only the end marker is ever added at the tail.
    let viewer = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let fetch = || async {
        viewer
            .get(srv.url(&format!("/v1/sessions/{id}/playlist.m3u8")))
            .bearer_auth(VIEWER_TOKEN)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap()
    };
    let mut prev = String::new();
    let mut text = String::new();
    for _ in 0..600 {
        text = fetch().await;
        if text.contains("\"not_found\"") {
            // The uploader has not registered the session yet.
            tokio::time::sleep(Duration::from_millis(25)).await;
            continue;
        }
        let body = text.trim_end_matches("#EXT-X-ENDLIST\n");
        assert!(
            body.starts_with(prev.trim_end_matches("#EXT-X-ENDLIST\n")),
            "playlist rewrote history:\n--- before\n{prev}\n--- after\n{text}"
        );
        prev = text.clone();
        if text.ends_with("#EXT-X-ENDLIST\n") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(text.ends_with("#EXT-X-ENDLIST\n"), "{text}");
    assert_eq!(fetch().await, text, "settled playlist must be stable");
    // The journal learns of verification by polling, so it may lag.
    let j = journal.clone();
    wait_for("journal shows all verified", || {
        j.segments(id)
            .unwrap()
            .iter()
            .all(|r| r.state == SegmentState::Verified)
    })
    .await;
    assert_eq!(text.matches("#EXT-X-MAP:").count(), 3, "{text}");
    assert_eq!(text.matches("#EXT-X-DISCONTINUITY").count(), 2);
    // 1 s GOPs: one fragment per second of video.
    assert_eq!(text.matches("#EXTINF:").count(), 10, "{text}");

    // Decode it. The media URIs answer with a redirect to storage; resolve
    // them once and hand ffmpeg a local copy.
    if std::process::Command::new("ffmpeg")
        .arg("-version")
        .output()
        .is_ok()
    {
        let mut local = text.clone();
        for i in 0..3 {
            let uri = format!("segments/{i}/media");
            let resp = viewer
                .get(srv.url(&format!("/v1/sessions/{id}/{uri}")))
                .bearer_auth(VIEWER_TOKEN)
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), reqwest::StatusCode::FOUND);
            assert_eq!(resp.headers()["cache-control"], "no-store");
            let location = resp.headers()["location"].to_str().unwrap().to_owned();
            local = local.replace(&format!("\"{uri}\""), &format!("\"{location}\""));
            local = local.replace(&format!("\n{uri}\n"), &format!("\n{location}\n"));
        }
        assert!(!local.contains("/media"), "{local}");
        let m3u8 = tmp.path().join("local.m3u8");
        std::fs::write(&m3u8, &local).unwrap();
        // Off the runtime thread: storage is served by this same runtime.
        let out = tokio::task::spawn_blocking(move || {
            std::process::Command::new("ffmpeg")
                .args(["-v", "error", "-protocol_whitelist", "file,http,tcp"])
                .arg("-i")
                .arg(&m3u8)
                .args(["-f", "null", "-"])
                .output()
        })
        .await
        .unwrap()
        .unwrap();
        // Only the exit status: ffmpeg builds differ in what they print at
        // `-v error` for streams that decode fine.
        assert!(
            out.status.success(),
            "ffmpeg: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    stop.cancel();
    task.await.unwrap().unwrap();
}

/// Uploads `data` as segment `index` of `session` through the API, the way
/// another client would.
async fn upload_directly(api: &ApiClient, session: SessionId, index: u32, data: &[u8]) {
    let r = scan(&mut Cursor::new(data)).unwrap();
    let info = SegmentInfo {
        session_id: session,
        index,
        start_hns: r.fragments[0].start_hns,
        duration_hns: r.duration_hns(),
        size_bytes: data.len() as u64,
        sha256: hex::encode(Sha256::digest(data)),
        recovered: false,
    };
    let events = b"{\"t_hns\":0,\"type\":\"key_down\"}\n";
    let start = api
        .start_upload(
            &info,
            events.len() as u64,
            &hex::encode(Sha256::digest(events)),
            5 * MIB,
        )
        .await
        .unwrap();
    let mut parts = Vec::new();
    for p in &start.video_parts {
        let chunk = &data[p.offset as usize..(p.offset + p.size) as usize];
        let etag = api
            .put_presigned_bytes(&p.url, chunk.to_vec().into())
            .await
            .unwrap();
        parts.push((p.part_number, etag));
    }
    api.put_presigned_bytes(&start.events_url, events.to_vec().into())
        .await
        .unwrap();
    api.complete_upload(session, index, &start.upload_id, &parts)
        .await
        .unwrap();
}

#[tokio::test]
async fn conflict_is_retried_not_lost() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let token = token(&srv).await;
    let fx = Fixture::new();
    // Someone already uploaded a different file for index 0.
    let api = ApiClient::new(&srv.base_url, &token);
    api.register_session(&meta(fx.session)).await.unwrap();
    let other = synth::simple_segment(2, 60, 1234, 0);
    upload_directly(&api, fx.session, 0, &other).await;

    fx.seal(0, 1000);
    fx.seal(1, 1000);
    // max_retries 0: a single rejection would lose the segment.
    let (stop, task, _handle) = start_uploader(&srv, &token, &fx.journal, 0);
    wait_for("segment 1 verified", || {
        fx.state(1) == SegmentState::Verified
    })
    .await;
    // Give segment 0 time to hit the conflict (and retry) a few times.
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_ne!(fx.state(0), SegmentState::Lost);
    assert_ne!(fx.state(0), SegmentState::Verified);
    let st = api.segment_status(fx.session, 0).await.unwrap();
    assert!(
        matches!(st.state.as_str(), "uploaded" | "verified"),
        "{st:?}"
    );
    stop.cancel();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn segment_lost_on_the_server_is_lost_locally() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let token = token(&srv).await;
    let fx = Fixture::new();
    let api = ApiClient::new(&srv.base_url, &token);
    api.register_session(&meta(fx.session)).await.unwrap();
    api.post_event(
        fx.session,
        "segment_lost",
        &serde_json::json!({"index": 0, "reason": "disk wiped"}),
        1_000_000,
    )
    .await
    .unwrap();

    fx.seal(0, 1000);
    fx.seal(1, 1000);
    let (stop, task, _handle) = start_uploader(&srv, &token, &fx.journal, 3);
    wait_for("segment 0 lost, 1 verified", || {
        fx.state(0) == SegmentState::Lost && fx.state(1) == SegmentState::Verified
    })
    .await;
    let row = fx.journal.segment(fx.session, 0).unwrap().unwrap();
    assert!(
        format!("{row:?}").contains("disk wiped"),
        "server's reason is kept: {row:?}"
    );
    stop.cancel();
    task.await.unwrap().unwrap();
}
