//! Journal-driven end-to-end tests: real journal, real uploader, real
//! server (in-process) and s3s-fs storage. Need `TEST_DATABASE_URL`;
//! skipped otherwise.
//!
//! Most tests use synthetic fMP4 files and the server's own scanner as the
//! prober so they can shape files precisely. `recorder_to_playlist` runs
//! the real recorder pipeline (segmenter over checked-in H.264/AAC
//! fixtures) and the production prober (`segcap_core::fmp4::probe`).

use segcap_core::fmp4::ProbeReport;
use segcap_core::journal::{Journal, PartRow, SegmentFile};
use segcap_core::model::{
    events_file_name, segment_file_name, SegmentInfo, SegmentState, SessionId, SessionMeta,
    SessionState, VideoCodec,
};
use segcap_server::mp4scan::{scan, synth};
use segcap_server::testing::{TestOptions, TestServer, ENROLL_KEY, VIEWER_TOKEN};
use segcap_server::verify::SegmentProber;
use segcap_uploader::{
    enroll, ApiClient, CancellationToken, UploadLimits, Uploader, UploaderConfig,
};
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
    _dirs: Vec<Arc<tempfile::TempDir>>,
    journal: Journal,
    session: SessionId,
    session_dir: std::path::PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = Arc::new(tempfile::tempdir().unwrap());
        let journal = Journal::open(&dir.path().join("journal.db")).unwrap();
        Self::session_in(journal, dir.path().to_owned(), vec![dir])
    }

    /// The session directory is a link to storage elsewhere, as when
    /// recordings are kept on another (removable, network) volume: when
    /// that storage cannot be seen, the directory may only be away.
    /// `storage_dir` is where the files really are.
    #[cfg(unix)]
    fn with_recordings_elsewhere() -> (Self, std::path::PathBuf) {
        let dir = Arc::new(tempfile::tempdir().unwrap());
        let elsewhere = Arc::new(tempfile::tempdir().unwrap());
        let journal = Journal::open(&dir.path().join("journal.db")).unwrap();
        let session = SessionId::new();
        let storage_dir = elsewhere.path().join(session.to_string());
        std::fs::create_dir_all(&storage_dir).unwrap();
        let session_dir = dir.path().join(session.to_string());
        std::os::unix::fs::symlink(&storage_dir, &session_dir).unwrap();
        journal
            .create_session(&meta(session), &session_dir)
            .unwrap();
        let fx = Self {
            _dirs: vec![dir, elsewhere],
            journal,
            session,
            session_dir,
        };
        (fx, storage_dir)
    }

    /// One more session in the same journal, started after this one.
    fn another_session(&self) -> Self {
        // UUIDv7 ids order by creation time, to the millisecond.
        std::thread::sleep(Duration::from_millis(2));
        let root = self.session_dir.parent().unwrap().to_owned();
        Self::session_in(self.journal.clone(), root, self._dirs.clone())
    }

    fn session_in(
        journal: Journal,
        root: std::path::PathBuf,
        dirs: Vec<Arc<tempfile::TempDir>>,
    ) -> Self {
        let session = SessionId::new();
        let session_dir = root.join(session.to_string());
        std::fs::create_dir_all(&session_dir).unwrap();
        journal
            .create_session(&meta(session), &session_dir)
            .unwrap();
        Self {
            _dirs: dirs,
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

    /// Like [`Fixture::finish`], with the given events file (or none).
    fn finish_with_events(&self, index: u32, events: Option<&str>) -> SegmentInfo {
        let path = self.session_dir.join(segment_file_name(index));
        let events_path = self.session_dir.join(events_file_name(index));
        let data = synth::simple_segment(2, 60, 1000, index as u64 * 360_000);
        std::fs::write(&path, &data).unwrap();
        if let Some(e) = events {
            std::fs::write(&events_path, e).unwrap();
        }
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
        info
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
    start_uploader_with(srv, token, journal, |cfg| cfg.max_retries = max_retries)
}

fn start_uploader_with(
    srv: &TestServer,
    token: &str,
    journal: &Journal,
    tweak: impl FnOnce(&mut UploaderConfig),
) -> (
    CancellationToken,
    tokio::task::JoinHandle<anyhow::Result<()>>,
    segcap_uploader::UploaderHandle,
) {
    let mut cfg = UploaderConfig::new(&srv.base_url, token, journal.clone());
    cfg.part_size = 5 * MIB;
    cfg.max_retries = 3;
    // The product waits an hour for a file that is gone before it gives
    // it up, and looks once a minute. Tests of what happens after the
    // wait run with a short one; tests of the wait itself set their own.
    cfg.absence_grace = Duration::from_millis(300);
    cfg.absence_relook = Duration::from_millis(100);
    tweak(&mut cfg);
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
#[cfg(unix)]
#[tokio::test]
async fn unreachable_session_directory_is_retried_not_lost() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let token = token(&srv).await;
    let (fx, storage_dir) = Fixture::with_recordings_elsewhere();
    fx.seal(0, 1000);
    let away = storage_dir.with_extension("away");
    std::fs::rename(&storage_dir, &away).unwrap();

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

    std::fs::rename(&away, &storage_dir).unwrap();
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
#[cfg(unix)]
#[tokio::test]
async fn directory_missing_while_uploading_recovers() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let token = token(&srv).await;
    let (fx, storage_dir) = Fixture::with_recordings_elsewhere();
    let (info, _) = fx.seal(0, 1000);
    begin_upload(&srv, &token, &fx, &info).await;
    let away = storage_dir.with_extension("away");
    std::fs::rename(&storage_dir, &away).unwrap();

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

    std::fs::rename(&away, &storage_dir).unwrap();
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
    // The row says why the segment does not move.
    let row = fx.journal.segment(fx.session, 0).unwrap().unwrap();
    assert!(
        row.last_error
            .as_deref()
            .unwrap_or("")
            .contains("server conflict"),
        "{:?}",
        row.last_error
    );
    assert!(row.attempts >= 1);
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

/// A session directory deleted from under a recordings root that is still
/// there is not "away": its segments are lost, and the server is told.
/// A session directory that is deleted from a recordings root that is
/// there costs its segments, but not at once: a directory that is being
/// renamed or moved looks exactly the same. The first look that finds
/// the files gone is written to the journal, and only when they have
/// stayed gone for the grace period are the segments given up.
#[tokio::test]
async fn deleted_session_directory_is_lost() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let token = token(&srv).await;
    let fx = Fixture::new();
    fx.seal(0, 1000);
    fx.seal(1, 1000);
    std::fs::remove_dir_all(&fx.session_dir).unwrap();

    let grace = Duration::from_millis(2500);
    let (stop, task, handle) = start_uploader_with(&srv, &token, &fx.journal, |cfg| {
        cfg.absence_grace = grace;
    });
    let gone_since = |i: u32| fx.journal.absence(fx.session, i).unwrap().video_gone_ms;
    wait_for("the absence written down", || {
        gone_since(0).is_some() && gone_since(1).is_some()
    })
    .await;
    // Within the grace period nothing is given up and the server is
    // told nothing.
    let seen = unix_ms();
    assert!(
        seen - gone_since(0).unwrap() < 1500,
        "the test was too slow"
    );
    assert_eq!(fx.state(0), SegmentState::Sealed);
    assert_eq!(fx.state(1), SegmentState::Sealed);
    assert!(events_of_kind(&fx, "segment_lost").is_empty());
    let mut rx = handle.stats();
    tokio::time::timeout(
        Duration::from_secs(2),
        rx.wait_for(|s| s.waiting_for_files_segments == 2),
    )
    .await
    .expect("stats never showed the segments that wait")
    .unwrap();

    wait_for("both segments lost", || {
        fx.state(0) == SegmentState::Lost && fx.state(1) == SegmentState::Lost
    })
    .await;
    for i in 0..2 {
        let waited = unix_ms() - gone_since(i).expect("the tombstone forgot why");
        assert!(
            waited >= grace.as_millis() as i64,
            "segment {i} was given up after {waited} ms"
        );
    }
    let api = ApiClient::new(&srv.base_url, &token);
    wait_for_async("tombstones on the server", || async {
        api.session_watermark(fx.session, None, None, None)
            .await
            .ok()
            .flatten()
            .is_some_and(|w| w.final_through == 2 && w.lost_in_prefix == 2)
    })
    .await;
    stop.cancel();
    task.await.unwrap().unwrap();
}

fn unix_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

/// A session directory that is renamed and renamed back within the
/// grace period costs nothing: its segments wait, are never marked
/// lost, and are uploaded when the directory is back.
#[tokio::test]
async fn a_session_directory_that_comes_back_in_time_costs_nothing() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let token = token(&srv).await;
    let fx = Fixture::new();
    fx.seal(0, 1000);
    fx.seal(1, 1000);
    let aside = fx.session_dir.with_extension("renamed");
    std::fs::rename(&fx.session_dir, &aside).unwrap();

    let (stop, task, handle) = start_uploader_with(&srv, &token, &fx.journal, |cfg| {
        cfg.absence_grace = Duration::from_secs(3600);
    });
    // Several looks, each written to the journal as a look and not as
    // a failed upload: the row says once what it waits for, and the
    // waiting counts no attempt.
    wait_for("looks while the directory is away", || {
        (0..2).all(|i| {
            let row = fx.journal.segment(fx.session, i).unwrap().unwrap();
            assert_eq!(row.state, SegmentState::Sealed, "{:?}", row.last_error);
            fx.journal.absence(fx.session, i).unwrap().video_waited_ms >= 300
        })
    })
    .await;
    let row = fx.journal.segment(fx.session, 0).unwrap().unwrap();
    let said = row.last_error.clone().unwrap_or_default();
    assert!(said.contains("segment file is missing"), "{said:?}");
    assert_eq!(row.attempts, 0, "waiting for a file counted as attempts");
    let look = fx.journal.absence(fx.session, 0).unwrap().video_look_ms;
    wait_for("another look", || {
        fx.journal.absence(fx.session, 0).unwrap().video_look_ms > look
    })
    .await;
    let row = fx.journal.segment(fx.session, 0).unwrap().unwrap();
    assert_eq!(row.attempts, 0);
    assert_eq!(row.last_error.as_deref(), Some(said.as_str()));
    assert!(events_of_kind(&fx, "segment_lost").is_empty());
    let mut rx = handle.stats();
    tokio::time::timeout(
        Duration::from_secs(5),
        rx.wait_for(|s| s.waiting_for_files_segments == 2),
    )
    .await
    .expect("stats never showed the segments that wait")
    .unwrap();

    std::fs::rename(&aside, &fx.session_dir).unwrap();
    wait_for("both verified", || verified_in(&fx) == 2).await;
    for i in 0..2 {
        assert_eq!(
            fx.journal.absence(fx.session, i).unwrap().video_gone_ms,
            None,
            "the wait was not ended"
        );
    }
    assert!(events_of_kind(&fx, "segment_lost").is_empty());
    let mut rx = handle.stats();
    tokio::time::timeout(
        Duration::from_secs(5),
        rx.wait_for(|s| s.waiting_for_files_segments == 0),
    )
    .await
    .expect("stats still show segments that wait")
    .unwrap();
    stop.cancel();
    task.await.unwrap().unwrap();
}

/// Segments that were given up for a missing file while the server was
/// out of reach, and whose files are back when the uploader next runs.
/// One tombstone never left: that segment is taken up again and
/// uploaded. The other reached the server, where a loss is final: that
/// segment stays lost, its file stays on disk, and the uploader says so.
#[tokio::test]
async fn a_lost_segment_whose_file_is_back_is_uploaded_unless_the_server_has_its_tombstone() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let token = token(&srv).await;
    let fx = Fixture::new();
    for i in 0..3 {
        fx.seal(i, 1000);
    }
    // An earlier run: 0 and 1 given up for a missing file, and the
    // tombstone of 1 delivered.
    let api = ApiClient::new(&srv.base_url, &token);
    api.register_session(&meta(fx.session)).await.unwrap();
    fx.journal.mark_session_registered(fx.session).unwrap();
    for i in 0..2 {
        fx.journal
            .note_gone(fx.session, i, SegmentFile::Video, Duration::from_secs(60))
            .unwrap();
        let event = fx
            .journal
            .mark_lost_absent(fx.session, i, "segment file is missing")
            .unwrap();
        if i == 1 {
            let detail = serde_json::json!({"index": 1, "reason": "segment file is missing"});
            api.post_event(fx.session, "segment_lost", &detail, event)
                .await
                .unwrap();
            fx.journal.mark_event_sent(event).unwrap();
        }
    }
    assert_eq!(
        api.segment_status(fx.session, 1).await.unwrap().state,
        "lost"
    );
    fx.journal
        .set_session_state(fx.session, SessionState::Stopped)
        .unwrap();

    let (stop, task, handle) = start_uploader_with(&srv, &token, &fx.journal, |cfg| {
        cfg.local_retention = Some(Duration::ZERO);
        cfg.prune_interval = Duration::from_millis(100);
    });
    wait_for("segments 0 and 2 verified", || {
        fx.state(0) == SegmentState::Verified && fx.state(2) == SegmentState::Verified
    })
    .await;
    let mut rx = handle.stats();
    let stats = tokio::time::timeout(
        Duration::from_secs(10),
        rx.wait_for(|s| !s.lost_files_kept.is_empty()),
    )
    .await
    .expect("stats never showed the file that is kept")
    .unwrap()
    .clone();
    assert_eq!(stats.lost_files_kept.len(), 1);
    assert_eq!(
        (
            stats.lost_files_kept[0].session_id,
            stats.lost_files_kept[0].index
        ),
        (fx.session, 1)
    );
    // The server: 0 and 2 verified, 1 lost, the session complete.
    wait_for_async("the session complete on the server", || async {
        let d = session_detail(&srv, fx.session).await;
        d["final_through"] == 3 && d["segment_counts"]["verified"] == 2
    })
    .await;
    assert_eq!(
        api.segment_status(fx.session, 0).await.unwrap().state,
        "verified"
    );
    assert_eq!(
        api.segment_status(fx.session, 1).await.unwrap().state,
        "lost"
    );
    // The journal: the tombstone of 0 was withdrawn, not sent.
    assert_eq!(fx.state(1), SegmentState::Lost);
    let lost: Vec<_> = events_of_kind(&fx, "segment_lost")
        .iter()
        .map(|d| d["index"].clone())
        .collect();
    assert_eq!(lost, [serde_json::json!(1)]);
    let recovered = events_of_kind(&fx, "segment_recovered");
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0]["index"], 0);
    // Pruning goes on around the kept file, which is never deleted and
    // is reported once.
    wait_for("0 and 2 pruned", || {
        !fx.path(0).exists() && !fx.path(2).exists()
    })
    .await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(fx.path(1).exists(), "the file of the lost segment is gone");
    assert!(fx.session_dir.join(events_file_name(1)).exists());
    let kept = events_of_kind(&fx, "lost_file_kept");
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert_eq!(kept[0]["index"], 1);
    let hb = heartbeat_where(&srv, |hb| {
        hb["lost_files_kept"]
            .as_array()
            .is_some_and(|l| !l.is_empty())
    })
    .await;
    assert_eq!(hb["lost_files_kept"][0]["index"], 1);
    assert_eq!(
        hb["lost_files_kept"][0]["session_id"],
        fx.session.to_string()
    );
    stop.cancel();
    task.await.unwrap().unwrap();
}

/// The device's last heartbeat as the server shows it, once it
/// satisfies `ready`.
async fn heartbeat_where(
    srv: &TestServer,
    ready: impl Fn(&serde_json::Value) -> bool,
) -> serde_json::Value {
    let viewer = reqwest::Client::new();
    for _ in 0..600 {
        let devices: serde_json::Value = viewer
            .get(srv.url("/v1/devices"))
            .bearer_auth(VIEWER_TOKEN)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let hb = devices["devices"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["name"] == "DESKTOP-E2E")
            .map(|d| d["last_heartbeat"].clone())
            .unwrap_or_default();
        if ready(&hb) {
            return hb;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("no heartbeat with what was waited for");
}

async fn wait_for_async<F, Fut>(what: &str, mut cond: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    for _ in 0..600 {
        if cond().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for {what}");
}

fn verified_in(fx: &Fixture) -> usize {
    fx.journal
        .segments(fx.session)
        .unwrap()
        .iter()
        .filter(|r| r.state == SegmentState::Verified)
        .count()
}

/// A backlog from an earlier session must not delay the recording in
/// progress: one slot is kept for the live session, which is served
/// newest segment first.
#[tokio::test]
async fn backlog_does_not_delay_the_live_session() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let token = token(&srv).await;
    // An earlier session with a backlog of eight segments (about 180 kB
    // each), then the session being recorded.
    let old = Fixture::new();
    for i in 0..8 {
        old.seal(i, 1500);
    }
    old.journal
        .set_session_state(old.session, SessionState::Stopped)
        .unwrap();
    let live = old.another_session();
    assert!(live.session > old.session);
    for i in 0..3 {
        live.seal(i, 1500);
    }

    // Two slots, and a link slow enough that the backlog takes a while.
    let (stop, task, handle) = start_uploader_with(&srv, &token, &old.journal, |cfg| {
        cfg.max_concurrent_segments = 2;
        cfg.bandwidth_limit_bytes_per_sec = Some(200_000);
    });

    // The live session's newest segment goes first: the server has
    // verified it while the oldest has not even left.
    let api = ApiClient::new(&srv.base_url, &token);
    wait_for_async("newest live segment verified on the server", || async {
        api.segment_status(live.session, 2)
            .await
            .is_ok_and(|s| s.state == "verified")
    })
    .await;
    assert!(
        matches!(
            live.state(0),
            SegmentState::Sealed | SegmentState::Uploading
        ),
        "the live lane is newest first, yet segment 0 is {:?}",
        live.state(0)
    );
    wait_for("live session caught up", || verified_in(&live) == 3).await;
    let behind = 8 - verified_in(&old);
    assert!(
        behind >= 3,
        "the live session waited for the backlog: only {behind} backlog segments left"
    );

    // A segment sealed now does not queue behind the backlog either.
    live.seal(3, 1500);
    handle.notify();
    wait_for("fresh live segment verified", || {
        live.state(3) == SegmentState::Verified
    })
    .await;
    assert!(
        verified_in(&old) < 8,
        "the fresh segment was only verified after the whole backlog"
    );

    // And the backlog still gets done, oldest first.
    wait_for("backlog verified", || verified_in(&old) == 8).await;
    stop.cancel();
    task.await.unwrap().unwrap();
}

/// 404 "session not found" (the server's database was restored from
/// before the session existed): the session is registered again and the
/// upload goes on.
#[tokio::test]
async fn session_unknown_to_the_server_is_registered_again() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let token = token(&srv).await;
    let fx = Fixture::new();
    fx.seal(0, 1000);
    let (stop, task, handle) = start_uploader(&srv, &token, &fx.journal, 3);
    wait_for("segment 0 verified", || {
        fx.state(0) == SegmentState::Verified
    })
    .await;

    // The server forgets the session.
    assert_eq!(
        srv.sql("DELETE FROM sessions WHERE id = $1", fx.session.0)
            .await,
        1
    );
    fx.seal(1, 1000);
    handle.notify();
    wait_for("segment 1 verified after registering again", || {
        fx.state(1) == SegmentState::Verified
    })
    .await;
    assert!(fx.journal.session(fx.session).unwrap().unwrap().registered);
    let detail = session_detail(&srv, fx.session).await;
    assert_eq!(detail["state"], "recording");
    assert_eq!(detail["segment_counts"]["verified"], 1);
    stop.cancel();
    task.await.unwrap().unwrap();
}

/// 403: the session is parked with a reason that shows in the stats and
/// in the heartbeat, nothing is retried in a loop, and work resumes once
/// the park runs out and the server no longer objects.
#[tokio::test]
async fn refused_session_is_parked_with_a_reason() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let token = token(&srv).await;
    let other = enroll(&srv.base_url, ENROLL_KEY, "DESKTOP-OTHER", "Windows 11")
        .await
        .unwrap();
    let refused = Fixture::new();
    refused.seal(0, 1000);
    // Another device already holds this session id on the server.
    ApiClient::new(&srv.base_url, &other.token)
        .register_session(&meta(refused.session))
        .await
        .unwrap();
    // A second session of ours is unaffected.
    let fine = refused.another_session();
    fine.seal(0, 1000);

    let (stop, task, handle) = start_uploader_with(&srv, &token, &refused.journal, |cfg| {
        cfg.park_retry = Duration::from_secs(2);
    });
    let mut rx = handle.stats();
    let stats = tokio::time::timeout(
        Duration::from_secs(10),
        rx.wait_for(|s| !s.parked_sessions.is_empty()),
    )
    .await
    .expect("the session was never parked")
    .unwrap()
    .clone();
    assert_eq!(stats.parked_sessions.len(), 1);
    assert_eq!(stats.parked_sessions[0].session_id, refused.session);
    assert!(
        stats.parked_sessions[0].reason.contains("403"),
        "{:?}",
        stats.parked_sessions
    );
    wait_for("the other session verified", || {
        fine.state(0) == SegmentState::Verified
    })
    .await;
    assert_eq!(refused.state(0), SegmentState::Sealed);
    assert_eq!(
        refused
            .journal
            .segment(refused.session, 0)
            .unwrap()
            .unwrap()
            .attempts,
        0,
        "a parked session's segments are not retried"
    );

    // The server stops objecting; when the park runs out, work resumes.
    srv.sql(
        "UPDATE sessions SET device_id = (SELECT id FROM devices WHERE name = 'DESKTOP-E2E')
          WHERE id = $1",
        refused.session.0,
    )
    .await;
    wait_for("the parked session verified", || {
        refused.state(0) == SegmentState::Verified
    })
    .await;
    let stats = tokio::time::timeout(
        Duration::from_secs(5),
        rx.wait_for(|s| s.parked_sessions.is_empty()),
    )
    .await
    .expect("the park was never lifted")
    .unwrap()
    .clone();
    assert!(stats.parked_sessions.is_empty());
    stop.cancel();
    task.await.unwrap().unwrap();
}

/// The heartbeat carries the recorded head and the parked sessions.
#[tokio::test]
async fn heartbeat_reports_the_recorded_head_and_parked_sessions() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let token = token(&srv).await;
    let other = enroll(&srv.base_url, ENROLL_KEY, "DESKTOP-OTHER", "Windows 11")
        .await
        .unwrap();
    let fx = Fixture::new();
    let (info, _) = fx.seal(0, 1000);
    let (info1, _) = fx.seal(1, 1000);
    let parked = fx.another_session();
    parked
        .journal
        .set_session_state(parked.session, SessionState::Stopped)
        .unwrap();
    ApiClient::new(&srv.base_url, &other.token)
        .register_session(&meta(parked.session))
        .await
        .unwrap();

    let (stop, task, _handle) = start_uploader(&srv, &token, &fx.journal, 3);
    wait_for("verified", || verified_in(&fx) == 2).await;
    stop.cancel();
    task.await.unwrap().unwrap();
    // The first heartbeat may predate the park; a second run sends one
    // with everything in it.
    let (stop, task, handle) = start_uploader(&srv, &token, &fx.journal, 3);
    let mut rx = handle.stats();
    tokio::time::timeout(
        Duration::from_secs(10),
        rx.wait_for(|s| !s.parked_sessions.is_empty()),
    )
    .await
    .expect("never parked")
    .unwrap();
    stop.cancel();
    task.await.unwrap().unwrap();
    let (stop, task, _handle) = start_uploader_with(&srv, &token, &fx.journal, |_| {});
    let viewer = reqwest::Client::new();
    let mut hb = serde_json::Value::Null;
    for _ in 0..200 {
        let devices: serde_json::Value = viewer
            .get(srv.url("/v1/devices"))
            .bearer_auth(VIEWER_TOKEN)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let row = devices["devices"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["name"] == "DESKTOP-E2E")
            .unwrap()
            .clone();
        hb = row["last_heartbeat"].clone();
        if hb["parked"].as_array().is_some_and(|p| !p.is_empty()) {
            assert_eq!(row["watermark"]["lag_seconds"], 0.0);
            assert_eq!(
                row["watermark"]["recorded_head"]["last_sealed_index"], 1,
                "{row}"
            );
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(hb["session_id"], fx.session.to_string(), "{hb}");
    assert_eq!(hb["last_sealed_index"], 1);
    assert_eq!(
        hb["sealed_hns"],
        info1.start_hns + info1.duration_hns,
        "{hb}"
    );
    assert!(info.duration_hns > 0);
    assert_eq!(hb["parked"][0]["session_id"], parked.session.to_string());
    assert!(hb["parked"][0]["reason"].as_str().unwrap().contains("403"));
    stop.cancel();
    task.await.unwrap().unwrap();
}

/// Local files are deleted only below the server's watermark and after
/// the retention time; a finished session with nothing left on disk
/// leaves the journal once the server holds it complete.
#[tokio::test]
async fn verified_files_are_pruned_below_the_watermark() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let token = token(&srv).await;
    let fx = Fixture::new();
    let (info0, _) = fx.seal(0, 1000);
    // Segment 1 is still being recorded: the watermark stops before it.
    fx.begin(1);
    fx.seal(2, 1000);
    let events0 = std::fs::metadata(fx.session_dir.join(events_file_name(0)))
        .unwrap()
        .len();

    // Retention off: nothing is ever deleted.
    let (stop, task, _handle) = start_uploader_with(&srv, &token, &fx.journal, |cfg| {
        cfg.local_retention = None;
        cfg.prune_interval = Duration::from_millis(100);
    });
    wait_for("0 and 2 verified", || verified_in(&fx) == 2).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(fx.path(0).exists() && fx.path(2).exists());
    stop.cancel();
    task.await.unwrap().unwrap();

    // Retention not yet over: nothing is deleted either.
    let (stop, task, handle) = start_uploader_with(&srv, &token, &fx.journal, |cfg| {
        cfg.local_retention = Some(Duration::from_secs(3600));
        cfg.prune_interval = Duration::from_millis(100);
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(fx.path(0).exists() && fx.path(2).exists());
    assert_eq!(handle.stats().borrow().pruned_bytes, 0);
    stop.cancel();
    task.await.unwrap().unwrap();

    // Retention over: segment 0 goes, segment 2 stays although verified,
    // because the server's watermark has not passed it.
    let (stop, task, handle) = start_uploader_with(&srv, &token, &fx.journal, |cfg| {
        cfg.local_retention = Some(Duration::ZERO);
        cfg.prune_interval = Duration::from_millis(100);
    });
    wait_for("segment 0 pruned", || !fx.path(0).exists()).await;
    assert!(!fx.session_dir.join(events_file_name(0)).exists());
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(fx.path(2).exists(), "above the watermark");
    assert_eq!(fx.state(0), SegmentState::Verified, "the row stays");
    let mut rx = handle.stats();
    let stats = tokio::time::timeout(
        Duration::from_secs(5),
        rx.wait_for(|s| s.pruned_segments == 1),
    )
    .await
    .expect("stats never showed the pruned segment")
    .unwrap()
    .clone();
    assert_eq!(stats.pruned_bytes, info0.size_bytes + events0);

    // Segment 1 arrives, the watermark passes everything, the session
    // ends: all files go, and then the session's rows.
    fx.finish(1, 1000);
    fx.journal
        .set_session_state(fx.session, SessionState::Stopped)
        .unwrap();
    handle.notify();
    wait_for("all files pruned", || {
        !fx.path(1).exists() && !fx.path(2).exists()
    })
    .await;
    wait_for("session pruned from the journal", || {
        fx.journal.session(fx.session).unwrap().is_none()
    })
    .await;
    // The directory goes after the rows, on purpose (a recorder that
    // resumes the session must never lose it), so a moment later.
    wait_for("the session directory removed", || !fx.session_dir.exists()).await;
    // The server still has all of it.
    let detail = session_detail(&srv, fx.session).await;
    assert_eq!(detail["segment_counts"]["verified"], 3);
    assert_eq!(detail["final_through"], 3);
    stop.cancel();
    task.await.unwrap().unwrap();
}

/// Stop the session and wait until the server holds it complete.
async fn finish_session(srv: &TestServer, fx: &Fixture, handle: &segcap_uploader::UploaderHandle) {
    fx.journal
        .set_session_state(fx.session, SessionState::Stopped)
        .unwrap();
    handle.notify();
    wait_for_async("the session complete on the server", || async {
        session_detail(srv, fx.session).await["state"] == "stopped"
    })
    .await;
}

fn unpruned(fx: &Fixture) -> Vec<u32> {
    fx.journal
        .verified_with_files(Duration::ZERO)
        .unwrap()
        .iter()
        .filter(|r| r.session_id == fx.session)
        .map(|r| r.index)
        .collect()
}

/// The server's database is restored from a backup taken before this
/// session's segments arrived, while the uploader that saw them verified
/// keeps running. What that uploader remembers about the watermark must
/// not delete anything: the local files are the only copy the restored
/// server can be given again.
#[tokio::test]
async fn a_restored_server_database_costs_no_local_files() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let token = token(&srv).await;
    let fx = Fixture::new();
    fx.seal(0, 1000);
    fx.seal(1, 1000);
    let (stop, task, handle) = start_uploader_with(&srv, &token, &fx.journal, |cfg| {
        // Long enough for the "restore" below to happen first.
        cfg.local_retention = Some(Duration::from_secs(3));
        cfg.prune_interval = Duration::from_millis(100);
    });
    wait_for("both verified", || verified_in(&fx) == 2).await;
    finish_session(&srv, &fx, &handle).await;
    // The uploader has seen the session complete with a watermark of 2.
    assert_eq!(session_detail(&srv, fx.session).await["final_through"], 2);

    // The restore: the session is there, its segments and its watermark
    // are not.
    assert_eq!(
        srv.sql("DELETE FROM segments WHERE session_id = $1", fx.session.0)
            .await,
        2
    );
    srv.sql(
        "UPDATE sessions SET final_through = 0, lost_in_prefix = 0, watermark_hns = 0,
                watermark_at = NULL WHERE id = $1",
        fx.session.0,
    )
    .await;

    // Well past the retention time and many prune passes.
    tokio::time::sleep(Duration::from_secs(6)).await;
    for i in 0..2 {
        assert!(fx.path(i).exists(), "segment {i} was deleted");
        assert!(fx.session_dir.join(events_file_name(i)).exists());
    }
    assert!(
        fx.journal.session(fx.session).unwrap().is_some(),
        "the session was deleted from the journal"
    );
    assert_eq!(unpruned(&fx), vec![0, 1], "recorded as pruned");
    assert_eq!(handle.stats().borrow().pruned_segments, 0);
    stop.cancel();
    task.await.unwrap().unwrap();
}

/// The watermark alone is not enough: each segment's files go only if
/// the server, asked at that moment, holds a verified copy with the
/// SHA-256 the journal recorded for that index.
#[tokio::test]
async fn files_stay_unless_the_server_holds_the_same_verified_bytes() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let token = token(&srv).await;
    let fx = Fixture::new();
    for i in 0..4 {
        fx.seal(i, 1000);
    }
    let (stop, task, handle) = start_uploader_with(&srv, &token, &fx.journal, |cfg| {
        cfg.local_retention = Some(Duration::from_secs(3));
        cfg.prune_interval = Duration::from_millis(100);
    });
    wait_for("all verified", || verified_in(&fx) == 4).await;
    finish_session(&srv, &fx, &handle).await;

    // The watermark still says 4, but the server's rows no longer back
    // it: another file at index 0, index 1 not verified, index 2 gone.
    srv.sql(
        "UPDATE segments SET sha256 = repeat('0', 64) WHERE session_id = $1 AND idx = 0",
        fx.session.0,
    )
    .await;
    srv.sql(
        "UPDATE segments SET state = 'uploaded' WHERE session_id = $1 AND idx = 1",
        fx.session.0,
    )
    .await;
    srv.sql(
        "DELETE FROM segments WHERE session_id = $1 AND idx = 2",
        fx.session.0,
    )
    .await;

    wait_for("segment 3 pruned", || !fx.path(3).exists()).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    for i in 0..3 {
        assert!(fx.path(i).exists(), "segment {i} was deleted");
    }
    assert_eq!(unpruned(&fx), vec![0, 1, 2]);
    assert_eq!(handle.stats().borrow().pruned_segments, 1);
    assert!(
        fx.journal.session(fx.session).unwrap().is_some(),
        "a session with files left stays in the journal"
    );
    stop.cancel();
    task.await.unwrap().unwrap();
}

/// Recordings on a volume that is detached when the pruner comes by:
/// nothing is deleted, nothing is recorded as pruned, and the session
/// stays in the journal. When the volume is back, pruning goes on.
#[cfg(unix)]
#[tokio::test]
async fn a_detached_volume_is_not_taken_for_pruned_files() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let token = token(&srv).await;
    let (fx, storage_dir) = Fixture::with_recordings_elsewhere();
    fx.seal(0, 1000);
    fx.seal(1, 1000);
    let (stop, task, handle) = start_uploader_with(&srv, &token, &fx.journal, |cfg| {
        cfg.local_retention = None;
    });
    wait_for("both verified", || verified_in(&fx) == 2).await;
    finish_session(&srv, &fx, &handle).await;
    stop.cancel();
    task.await.unwrap().unwrap();

    // The volume goes away; then the pruner runs, with retention over.
    let away = storage_dir.with_extension("away");
    std::fs::rename(&storage_dir, &away).unwrap();
    assert!(
        !fx.path(0).exists(),
        "the test needs the files out of sight"
    );
    let (stop, task, handle) = start_uploader_with(&srv, &token, &fx.journal, |cfg| {
        cfg.local_retention = Some(Duration::ZERO);
        cfg.prune_interval = Duration::from_millis(100);
    });
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(unpruned(&fx), vec![0, 1], "recorded as pruned while away");
    assert!(
        fx.journal.session(fx.session).unwrap().is_some(),
        "the session was deleted from the journal while its files were away"
    );
    assert_eq!(handle.stats().borrow().pruned_segments, 0);
    stop.cancel();
    task.await.unwrap().unwrap();

    // Back, with everything on it.
    std::fs::rename(&away, &storage_dir).unwrap();
    assert!(fx.path(0).exists() && fx.path(1).exists());
    let (stop, task, _handle) = start_uploader_with(&srv, &token, &fx.journal, |cfg| {
        cfg.local_retention = Some(Duration::ZERO);
        cfg.prune_interval = Duration::from_millis(100);
    });
    wait_for("files pruned once the volume is back", || {
        !fx.path(0).exists() && !fx.path(1).exists()
    })
    .await;
    wait_for("session pruned from the journal", || {
        fx.journal.session(fx.session).unwrap().is_none()
    })
    .await;
    stop.cancel();
    task.await.unwrap().unwrap();
}

/// Which segments the server lost is taken from its rows, not from a
/// count. Here both sides have one lost segment below the watermark, but
/// not the same one: the journal gave up index 0 (which the server has
/// verified), and the server lost index 1 (which the journal holds as
/// uploaded). Index 1 must end up lost here, never verified.
#[tokio::test]
async fn lost_segments_are_matched_by_index_not_by_count() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let token = token(&srv).await;
    let fx = Fixture::new();
    let api = ApiClient::new(&srv.base_url, &token);
    api.register_session(&meta(fx.session)).await.unwrap();
    let (_, data0) = fx.seal(0, 1000);
    fx.seal(1, 1000);
    upload_directly(&api, fx.session, 0, &data0).await;
    api.post_event(
        fx.session,
        "segment_lost",
        &serde_json::json!({"index": 1, "reason": "lost on the server side"}),
        1_000_000,
    )
    .await
    .unwrap();
    wait_for_async("the server's watermark at 2", || async {
        let d = session_detail(&srv, fx.session).await;
        d["final_through"] == 2 && d["lost_in_prefix"] == 1
    })
    .await;
    // The journal's view: 0 given up, 1 uploaded and waiting for a verdict.
    fx.journal
        .mark_lost(fx.session, 0, "given up locally")
        .unwrap();
    fx.journal.start_upload(fx.session, 1, "upload-1").unwrap();
    fx.journal.mark_uploaded(fx.session, 1).unwrap();

    let (stop, task, handle) = start_uploader(&srv, &token, &fx.journal, 3);
    wait_for("segment 1 settled", || {
        fx.state(1) != SegmentState::Uploaded
    })
    .await;
    assert_eq!(fx.state(1), SegmentState::Lost);
    let row = fx.journal.segment(fx.session, 1).unwrap().unwrap();
    assert!(
        format!("{row:?}").contains("lost on the server side"),
        "{row:?}"
    );
    assert_eq!(handle.stats().borrow().verified_segments, 0);
    assert!(
        fx.path(1).exists(),
        "a lost segment's file is never deleted"
    );
    stop.cancel();
    task.await.unwrap().unwrap();
}

/// One segment the server will not take (here: over its size limit) is
/// set aside with its reason; the session is not parked, the segments
/// around it are uploaded and verified, nothing is marked lost and no
/// file is touched.
#[tokio::test]
async fn a_refused_segment_does_not_hold_up_its_session() {
    let Some(srv) = TestServer::start_with(TestOptions {
        limits: segcap_server::config::Limits {
            max_segment_bytes: 200_000,
            ..Default::default()
        },
        ..Default::default()
    })
    .await
    else {
        return;
    };
    let token = token(&srv).await;
    let fx = Fixture::new();
    fx.seal(0, 1000);
    let (big, _) = fx.seal(1, 3000);
    assert!(big.size_bytes > 200_000, "{}", big.size_bytes);
    fx.seal(2, 1000);

    let (stop, task, handle) = start_uploader_with(&srv, &token, &fx.journal, |cfg| {
        cfg.park_retry = Duration::from_secs(2);
    });
    let mut rx = handle.stats();
    let stats = tokio::time::timeout(
        Duration::from_secs(10),
        rx.wait_for(|s| !s.refused_segments.is_empty()),
    )
    .await
    .expect("the refusal never showed in the stats")
    .unwrap()
    .clone();
    assert_eq!(stats.refused_segments.len(), 1);
    let refused = &stats.refused_segments[0];
    assert_eq!((refused.session_id, refused.index), (fx.session, 1));
    assert!(refused.reason.contains("413"), "{refused:?}");
    assert!(refused.reason.contains("limit_exceeded"), "{refused:?}");

    wait_for("the segments around it verified", || {
        fx.state(0) == SegmentState::Verified && fx.state(2) == SegmentState::Verified
    })
    .await;
    assert!(handle.stats().borrow().parked_sessions.is_empty());

    // It is offered again once per park interval, and refused again,
    // without a second event and without changing state.
    wait_for("a second try", || {
        fx.journal.segment(fx.session, 1).unwrap().unwrap().attempts >= 2
    })
    .await;
    let row = fx.journal.segment(fx.session, 1).unwrap().unwrap();
    assert_eq!(row.state, SegmentState::Sealed, "not lost, not dropped");
    assert!(
        row.last_error
            .as_deref()
            .unwrap_or("")
            .contains("refused by the server"),
        "{:?}",
        row.last_error
    );
    assert!(fx.path(1).exists(), "the refused segment's file stays");
    let events = fx.journal.events(fx.session).unwrap();
    let refusals: Vec<_> = events.iter().filter(|e| e.1 == "segment_refused").collect();
    assert_eq!(refusals.len(), 1, "{events:?}");
    assert_eq!(refusals[0].2["index"], 1);
    assert!(events.iter().all(|e| e.1 != "segment_lost"), "{events:?}");

    // The server knows: from the event and from the heartbeat.
    wait_for_async("the refusal on the server", || async {
        let detail = session_detail(&srv, fx.session).await;
        let event = detail["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["kind"] == "segment_refused" && e["detail"]["index"] == 1);
        let devices: serde_json::Value = reqwest::Client::new()
            .get(srv.url("/v1/devices"))
            .bearer_auth(VIEWER_TOKEN)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let hb = &devices["devices"][0]["last_heartbeat"];
        let reported = hb["refused"].as_array().is_some_and(|r| {
            r.iter()
                .any(|r| r["session_id"] == fx.session.to_string() && r["index"] == 1)
        });
        event && reported
    })
    .await;
    let detail = session_detail(&srv, fx.session).await;
    assert_eq!(detail["segment_counts"]["verified"], 2);
    assert_eq!(detail["segment_counts"]["lost"], 0);
    stop.cancel();
    task.await.unwrap().unwrap();
}

/// What the recorder knows about the events file travels with the upload
/// and ends up, checked, on the server.
#[tokio::test]
async fn events_integrity_reaches_the_server() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let token = token(&srv).await;
    let fx = Fixture::new();
    // 0: as sealed. 1: no events file at all. 2: a line lost after sealing.
    // 3: input logging was switched off. 4: the recorder discarded events.
    for i in 0..5 {
        fx.begin(i);
    }
    let events = |i: u32| fx.session_dir.join(events_file_name(i));
    fx.finish(0, 1000);
    fx.finish_with_events(1, None);
    fx.finish_with_events(
        2,
        Some("{\"t_hns\":1,\"type\":\"key\"}\n{\"t_hns\":2,\"type\":\"key\"}\n"),
    );
    std::fs::write(events(2), "{\"t_hns\":1,\"type\":\"key\"}\n").unwrap();
    fx.finish_with_events(
        3,
        Some("{\"t_hns\":1,\"type\":\"input_logging\",\"enabled\":false}\n"),
    );
    fx.finish_with_events(
        4,
        Some("{\"t_hns\":1,\"type\":\"key\"}\n{\"t_hns\":2,\"type\":\"events_dropped\",\"count\":12}\n"),
    );
    assert_eq!(
        fx.journal
            .events_digest(fx.session, 0)
            .unwrap()
            .unwrap()
            .count,
        1
    );
    assert!(fx.journal.events_digest(fx.session, 1).unwrap().is_none());

    let (stop, task, _handle) = start_uploader(&srv, &token, &fx.journal, 3);
    wait_for("all verified", || verified_in(&fx) == 5).await;
    stop.cancel();
    task.await.unwrap().unwrap();
    let detail = session_detail(&srv, fx.session).await;
    let got: Vec<(i64, String)> = detail["segments"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| {
            (
                s["events_count"].as_i64().unwrap(),
                s["events_status"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert_eq!(
        got,
        vec![
            (1, "ok".to_owned()),
            (0, "missing".to_owned()),
            (1, "count_mismatch".to_owned()),
            (1, "paused".to_owned()),
            (2, "dropped:12".to_owned()),
        ]
    );
}

/// The server's row for one segment, as the device reads it.
async fn remote_segment(
    srv: &TestServer,
    token: &str,
    session: SessionId,
    index: u32,
) -> segcap_uploader::client::RemoteSegment {
    ApiClient::new(&srv.base_url, token)
        .session_segments(session, index, 1)
        .await
        .unwrap()
        .segments
        .into_iter()
        .find(|s| s.index == index)
        .expect("the server has no row for the segment")
}

fn events_of_kind(fx: &Fixture, kind: &str) -> Vec<serde_json::Value> {
    fx.journal
        .events(fx.session)
        .unwrap()
        .into_iter()
        .filter(|e| e.1 == kind)
        .map(|e| e.2)
        .collect()
}

/// An events file the journal sealed with events in it is moved away
/// while the segment is uploaded and put back later. The segment must
/// not be uploaded with an empty events file in its place: the server
/// would verify it, and the pruner would then delete the only copy of
/// the events together with the video.
#[tokio::test]
async fn events_moved_away_are_not_replaced_by_an_empty_file() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let token = token(&srv).await;
    let fx = Fixture::new();
    fx.seal(0, 1000);
    let events_path = fx.session_dir.join(events_file_name(0));
    let events = std::fs::read(&events_path).unwrap();
    assert!(!events.is_empty());
    let aside = fx.session_dir.join("moved-away.jsonl");
    std::fs::rename(&events_path, &aside).unwrap();

    let (stop, task, handle) = start_uploader_with(&srv, &token, &fx.journal, |cfg| {
        cfg.local_retention = Some(Duration::ZERO);
        cfg.prune_interval = Duration::from_millis(100);
        // The file is back well within the grace period.
        cfg.absence_grace = Duration::from_secs(3600);
    });
    // Tried, several times, and not uploaded: the journal knows the
    // segment had events.
    wait_for("looks while the events file is away", || {
        let row = fx.journal.segment(fx.session, 0).unwrap().unwrap();
        assert_eq!(
            row.state,
            SegmentState::Sealed,
            "uploaded without its events file"
        );
        fx.journal.absence(fx.session, 0).unwrap().events_waited_ms >= 200
    })
    .await;
    let row = fx.journal.segment(fx.session, 0).unwrap().unwrap();
    assert_eq!(row.attempts, 0, "waiting for a file counted as attempts");
    assert!(
        row.last_error
            .as_deref()
            .unwrap_or("")
            .contains("events file is missing"),
        "{:?}",
        row.last_error
    );
    assert!(events_of_kind(&fx, "segment_lost").is_empty());
    assert!(fx.path(0).exists());
    assert!(fx
        .journal
        .absence(fx.session, 0)
        .unwrap()
        .events_gone_ms
        .is_some());

    // The file is put back: uploaded as sealed, verified, and only then
    // pruned, with the server holding the very bytes that were deleted.
    std::fs::rename(&aside, &events_path).unwrap();
    handle.notify();
    wait_for("segment verified", || fx.state(0) == SegmentState::Verified).await;
    wait_for("files pruned", || {
        !fx.path(0).exists() && !events_path.exists()
    })
    .await;
    let remote = remote_segment(&srv, &token, fx.session, 0).await;
    assert_eq!(remote.state, "verified");
    assert_eq!(remote.events_status.as_deref(), Some("ok"));
    assert_eq!(remote.events_size, Some(events.len() as u64));
    assert_eq!(
        remote.events_sha256.as_deref(),
        Some(hex::encode(Sha256::digest(&events)).as_str())
    );
    // Nothing was given up, and the journal has forgotten the wait.
    assert!(events_of_kind(&fx, "events_lost").is_empty());
    assert!(handle.stats().borrow().events_lost_segments.is_empty());
    stop.cancel();
    task.await.unwrap().unwrap();
}

/// An events file is deleted for good. That must cost the events of one
/// segment and nothing else: after the grace period the video goes up
/// with an empty events file declared `missing`, the server verifies
/// it, the watermark passes it, and the rest of the session follows.
/// The loss is said once, with what was sealed. The video of that
/// segment is never pruned (the server does not hold its events), and
/// an events file that turns up later is kept with it.
#[tokio::test]
async fn a_lost_events_file_costs_one_segments_events_and_nothing_else() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let token = token(&srv).await;
    let fx = Fixture::new();
    for i in 0..3 {
        fx.seal(i, 1000);
    }
    let events_path = fx.session_dir.join(events_file_name(0));
    let events = std::fs::read(&events_path).unwrap();
    let sealed = fx.journal.events_digest(fx.session, 0).unwrap().unwrap();
    assert_eq!((sealed.count, sealed.size_bytes), (1, events.len() as u64));
    std::fs::remove_file(&events_path).unwrap();
    fx.journal
        .set_session_state(fx.session, SessionState::Stopped)
        .unwrap();

    let (stop, task, handle) = start_uploader_with(&srv, &token, &fx.journal, |cfg| {
        cfg.local_retention = Some(Duration::ZERO);
        cfg.prune_interval = Duration::from_millis(100);
        cfg.absence_grace = Duration::from_millis(1500);
    });
    wait_for("all three verified", || verified_in(&fx) == 3).await;
    // The server: everything verified, the watermark at the end, the
    // session complete, segment 0 without events and saying so.
    wait_for_async("the session complete on the server", || async {
        let d = session_detail(&srv, fx.session).await;
        d["final_through"] == 3 && d["state"] == "stopped" && d["segment_counts"]["verified"] == 3
    })
    .await;
    let api = ApiClient::new(&srv.base_url, &token);
    let w = api
        .session_watermark(fx.session, None, None, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!((w.final_through, w.lost_in_prefix), (3, 0));
    assert!(w.complete);
    let remote = remote_segment(&srv, &token, fx.session, 0).await;
    assert_eq!(remote.state, "verified");
    assert_eq!(remote.events_status.as_deref(), Some("missing"));
    assert_eq!(remote.events_size, Some(0));
    for i in 1..3 {
        let remote = remote_segment(&srv, &token, fx.session, i).await;
        assert_eq!(remote.events_status.as_deref(), Some("ok"), "segment {i}");
    }
    // Said exactly once, with what was sealed, and the server has it.
    let said = events_of_kind(&fx, "events_lost");
    assert_eq!(said.len(), 1, "{said:?}");
    assert_eq!(
        said[0],
        serde_json::json!({
            "index": 0,
            "sealed_count": 1,
            "sealed_size": events.len(),
            "sealed_sha256": sealed.sha256,
        })
    );
    wait_for_async("the events_lost event on the server", || async {
        let d = session_detail(&srv, fx.session).await;
        let listed: Vec<&serde_json::Value> = d["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["kind"] == "events_lost")
            .collect();
        listed.len() == 1 && listed[0]["detail"] == said[0]
    })
    .await;
    assert!(events_of_kind(&fx, "segment_lost").is_empty());
    // The seal-time record stays, and with it the video of segment 0:
    // the others are pruned, this one never.
    assert_eq!(
        fx.journal.events_digest(fx.session, 0).unwrap(),
        Some(sealed)
    );
    wait_for("segments 1 and 2 pruned", || {
        !fx.path(1).exists() && !fx.path(2).exists()
    })
    .await;
    let mut rx = handle.stats();
    let stats = tokio::time::timeout(
        Duration::from_secs(10),
        rx.wait_for(|s| {
            s.prune_unconfirmed_segments == 1
                && s.pruned_segments == 2
                && !s.events_lost_segments.is_empty()
        }),
    )
    .await
    .expect("stats never showed the segment without events")
    .unwrap()
    .clone();
    assert_eq!(stats.events_lost_segments.len(), 1);
    let listed = &stats.events_lost_segments[0];
    assert_eq!((listed.session_id, listed.index), (fx.session, 0));
    assert_eq!(
        (listed.sealed_count, listed.sealed_size),
        (1, events.len() as u64)
    );
    assert!(!listed.file_returned);
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(fx.path(0).exists(), "the video without events was pruned");
    assert_eq!(unpruned(&fx), vec![0]);
    let hb = heartbeat_where(&srv, |hb| {
        hb["events_lost"].as_array().is_some_and(|l| !l.is_empty())
    })
    .await;
    assert_eq!(hb["events_lost"][0]["index"], 0);
    assert_eq!(hb["events_lost"][0]["sealed_count"], 1);
    assert_eq!(hb["events_lost"][0]["file_returned"], false);

    // The events file turns up after all. Nothing is uploaded again and
    // nothing is deleted: the stats say it is back.
    std::fs::write(&events_path, &events).unwrap();
    let mut rx = handle.stats();
    tokio::time::timeout(
        Duration::from_secs(10),
        rx.wait_for(|s| s.events_lost_segments.iter().any(|e| e.file_returned)),
    )
    .await
    .expect("stats never showed the events file that is back")
    .unwrap();
    stop.cancel();
    task.await.unwrap().unwrap();

    // A new run looks at the segment afresh, with both files on disk:
    // the server holds an empty events file, not this one, so both stay.
    let (stop, task, handle) = start_uploader_with(&srv, &token, &fx.journal, |cfg| {
        cfg.local_retention = Some(Duration::ZERO);
        cfg.prune_interval = Duration::from_millis(100);
    });
    let mut rx = handle.stats();
    tokio::time::timeout(
        Duration::from_secs(10),
        rx.wait_for(|s| {
            s.prune_unconfirmed_segments == 1
                && s.events_lost_segments.iter().any(|e| e.file_returned)
        }),
    )
    .await
    .expect("the new run never looked at the segment")
    .unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(fx.path(0).exists(), "the video was pruned");
    assert_eq!(std::fs::read(&events_path).unwrap(), events);
    assert_eq!(fx.state(0), SegmentState::Verified);
    assert_eq!(events_of_kind(&fx, "events_lost").len(), 1);
    assert_eq!(handle.stats().borrow().pruned_segments, 0);
    let remote = remote_segment(&srv, &token, fx.session, 0).await;
    assert_eq!(remote.events_status.as_deref(), Some("missing"));
    stop.cancel();
    task.await.unwrap().unwrap();
}

/// The grace period of a missing events file is kept in the journal,
/// and it counts time in which the file was looked for. An uploader
/// that is restarted in the middle of it does not start it over, and
/// the time it was not running does not count: a machine that was off
/// for longer than the grace period does not give the file up on the
/// first look after it is back on.
#[tokio::test]
async fn the_grace_period_survives_a_restart() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let token = token(&srv).await;
    let fx = Fixture::new();
    fx.seal(0, 1000);
    std::fs::remove_file(fx.session_dir.join(events_file_name(0))).unwrap();
    let grace = Duration::from_secs(3);
    let relook = Duration::from_millis(100);
    let record = || fx.journal.absence(fx.session, 0).unwrap();

    let (stop, task, _handle) = start_uploader_with(&srv, &token, &fx.journal, |cfg| {
        cfg.absence_grace = grace;
        cfg.absence_relook = relook;
    });
    wait_for("the absence written down", || {
        record().events_gone_ms.is_some()
    })
    .await;
    let first = record().events_gone_ms.unwrap();
    wait_for("some of the grace period waited", || {
        record().events_waited_ms >= 500
    })
    .await;
    stop.cancel();
    task.await.unwrap().unwrap();
    assert_eq!(fx.state(0), SegmentState::Sealed);
    assert!(events_of_kind(&fx, "events_lost").is_empty());
    let before = record();
    assert!(
        before.events_waited_ms < 2000,
        "the test was too slow: {before:?}"
    );

    // The uploader is not running for longer than the grace period;
    // then a new one starts.
    tokio::time::sleep(grace + Duration::from_millis(500)).await;
    let restarted = unix_ms();
    let (stop, task, _handle) = start_uploader_with(&srv, &token, &fx.journal, |cfg| {
        cfg.absence_grace = grace;
        cfg.absence_relook = relook;
    });
    // It has looked. It did not give the file up on sight, though the
    // file was first seen gone more than a grace period ago: nobody
    // looked in between. And it did not start the wait again.
    wait_for("the new run to look at the segment", || {
        record().events_look_ms > before.events_look_ms
    })
    .await;
    let after = record();
    assert!(unix_ms() - first > grace.as_millis() as i64);
    assert_eq!(fx.state(0), SegmentState::Sealed, "the grace was skipped");
    assert!(
        events_of_kind(&fx, "events_lost").is_empty(),
        "the time the uploader was not running was counted"
    );
    assert_eq!(after.events_gone_ms, Some(first));
    assert!(
        after.events_waited_ms >= before.events_waited_ms,
        "the grace was started over: {before:?} then {after:?}"
    );

    wait_for("the events file given up", || {
        !events_of_kind(&fx, "events_lost").is_empty()
    })
    .await;
    let given_up = unix_ms();
    // What was left of the grace period was waited out after the
    // restart: all of it but the part the first run had watched and
    // the little a single look may add (three relooks).
    let left = grace.as_millis() as i64 - before.events_waited_ms - 3 * relook.as_millis() as i64;
    assert!(
        given_up - restarted >= left,
        "given up {} ms after the restart with {left} ms of the grace left",
        given_up - restarted
    );
    // Still the wait that began with the first look of the first run.
    assert_eq!(record().events_gone_ms, Some(first));
    wait_for("segment verified", || fx.state(0) == SegmentState::Verified).await;
    let remote = remote_segment(&srv, &token, fx.session, 0).await;
    assert_eq!(remote.events_status.as_deref(), Some("missing"));
    stop.cancel();
    task.await.unwrap().unwrap();
}

/// Like [`upload_directly`], with the events file given: what an
/// uploader had done when it stopped just before writing `Uploaded` to
/// its journal.
async fn upload_with_events(api: &ApiClient, info: &SegmentInfo, data: &[u8], events: &[u8]) {
    let start = api
        .start_upload(
            info,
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
    api.complete_upload(info.session_id, info.index, &start.upload_id, &parts)
        .await
        .unwrap();
}

/// The server holds segments complete, with the events that were
/// sealed, but the journal never got to say `Uploaded` (the uploader
/// stopped, or the answer was lost, right after the upload was
/// completed). Before the next run the events files are deleted for
/// good. There is nothing to send any more: the empty events file the
/// uploader has left to offer is refused, for ever, because the server
/// holds another one. The segments must not stay `sealed` over that,
/// and nothing may say their events were lost: the server has them.
///
/// Segment 0 is found like that by this build. Segment 1 also carries
/// the verdict of a run that had given its events up before asking the
/// server: that is taken back and said.
#[tokio::test]
async fn a_segment_the_server_already_holds_is_not_stuck_without_its_events_file() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let token = token(&srv).await;
    let fx = Fixture::new();
    let api = ApiClient::new(&srv.base_url, &token);
    api.register_session(&meta(fx.session)).await.unwrap();
    let mut sealed_events = Vec::new();
    for i in 0..2 {
        let (info, data) = fx.seal(i, 1000);
        let events_path = fx.session_dir.join(events_file_name(i));
        let events = std::fs::read(&events_path).unwrap();
        assert!(!events.is_empty());
        upload_with_events(&api, &info, &data, &events).await;
        std::fs::remove_file(&events_path).unwrap();
        assert_eq!(fx.state(i), SegmentState::Sealed);
        sealed_events.push(events);
    }
    assert!(fx.journal.mark_events_lost(fx.session, 1).unwrap());
    fx.seal(2, 1000);
    fx.journal
        .set_session_state(fx.session, SessionState::Stopped)
        .unwrap();

    let (stop, task, handle) = start_uploader_with(&srv, &token, &fx.journal, |_| {});
    wait_for("all three verified", || verified_in(&fx) == 3).await;
    wait_for_async("the session complete on the server", || async {
        let d = session_detail(&srv, fx.session).await;
        d["final_through"] == 3 && d["segment_counts"]["verified"] == 3
    })
    .await;
    // The server still holds the events it was given.
    for (i, events) in sealed_events.iter().enumerate() {
        let remote = remote_segment(&srv, &token, fx.session, i as u32).await;
        assert_eq!(remote.state, "verified");
        assert_eq!(remote.events_status.as_deref(), Some("ok"), "segment {i}");
        assert_eq!(
            remote.events_sha256.as_deref(),
            Some(hex::encode(Sha256::digest(events)).as_str())
        );
    }
    // Nothing was lost, and nothing says so: no verdict for segment 0,
    // and the one segment 1 came with is taken back.
    let lost: Vec<_> = events_of_kind(&fx, "events_lost")
        .iter()
        .map(|d| d["index"].clone())
        .collect();
    assert_eq!(lost, [serde_json::json!(1)]);
    let found: Vec<_> = events_of_kind(&fx, "events_found")
        .iter()
        .map(|d| d["index"].clone())
        .collect();
    assert_eq!(found, [serde_json::json!(1)]);
    for i in 0..2 {
        let record = fx.journal.absence(fx.session, i).unwrap();
        assert!(!record.events_lost, "segment {i}: {record:?}");
    }
    assert!(fx.journal.events_lost_segments().unwrap().is_empty());
    assert!(events_of_kind(&fx, "segment_lost").is_empty());
    let mut rx = handle.stats();
    tokio::time::timeout(
        Duration::from_secs(10),
        rx.wait_for(|s| s.events_lost_segments.is_empty() && s.waiting_for_files_segments == 0),
    )
    .await
    .expect("stats still show events that are not lost")
    .unwrap();
    stop.cancel();
    task.await.unwrap().unwrap();
}

/// A segment was given up for a missing file while the server was out
/// of reach, and its file is being copied back when the uploader next
/// runs: it is there, but shorter than what was sealed. That is not
/// "another file": the tombstone is held back until the copy is done,
/// and then the segment is uploaded.
#[tokio::test]
async fn a_file_that_is_still_being_copied_back_keeps_its_tombstone_held() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let token = token(&srv).await;
    let fx = Fixture::new();
    let (_, data) = fx.seal(0, 1000);
    let api = ApiClient::new(&srv.base_url, &token);
    api.register_session(&meta(fx.session)).await.unwrap();
    fx.journal.mark_session_registered(fx.session).unwrap();
    fx.journal
        .note_gone(fx.session, 0, SegmentFile::Video, Duration::from_secs(60))
        .unwrap();
    fx.journal
        .mark_lost_absent(fx.session, 0, "segment file is missing")
        .unwrap();
    // The copy has got half way.
    std::fs::write(fx.path(0), &data[..data.len() / 2]).unwrap();

    let (stop, task, _handle) = start_uploader_with(&srv, &token, &fx.journal, |cfg| {
        cfg.absence_grace = Duration::from_secs(3600);
    });
    // Many looks later the tombstone has still not left.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(fx.journal.unsent_events().unwrap().len(), 1);
    assert_eq!(fx.state(0), SegmentState::Lost);
    let status = api.segment_status(fx.session, 0).await.map(|s| s.state);
    assert_ne!(
        status.as_deref().ok(),
        Some("lost"),
        "the tombstone was sent"
    );

    // The copy goes on, and finishes.
    std::fs::write(fx.path(0), &data[..data.len() - 1]).unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(fx.state(0), SegmentState::Lost);
    std::fs::write(fx.path(0), &data).unwrap();
    wait_for("segment verified", || fx.state(0) == SegmentState::Verified).await;
    assert!(events_of_kind(&fx, "segment_lost").is_empty());
    assert_eq!(events_of_kind(&fx, "segment_recovered").len(), 1);
    assert_eq!(
        api.segment_status(fx.session, 0).await.unwrap().state,
        "verified"
    );
    stop.cancel();
    task.await.unwrap().unwrap();
}

/// The server holds a segment's video from an upload the journal never
/// got to write down, and its events file is not the one this uploader
/// has to offer. Uploaded events are never replaced, so every offer is
/// refused. The segment must end, and end by what the server holds:
///
/// - Segment 0: the server holds other events, and the sidecar is gone.
/// - Segment 1: the server holds other events, and the sidecar is here.
/// - Segment 2: the server holds an empty events file, and the sidecar
///   is here.
///
/// 0 and 1 are `Uploaded` with one `events_mismatch` event each, and no
/// claim that events were lost or found. 2 went up without its events:
/// that is flagged and said, like a sidecar given up. None of the three
/// is ever pruned: the server does not hold the events sealed here.
#[tokio::test]
async fn a_segment_the_server_holds_with_other_events_ends_by_what_the_server_holds() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let token = token(&srv).await;
    let fx = Fixture::new();
    let api = ApiClient::new(&srv.base_url, &token);
    api.register_session(&meta(fx.session)).await.unwrap();
    let other: &[u8] = b"{\"t_hns\":7,\"type\":\"key_down\"}\n{\"t_hns\":8,\"type\":\"key_up\"}\n";
    let mut sealed = Vec::new();
    for i in 0..3 {
        let (info, data) = fx.seal(i, 1000);
        let held: &[u8] = if i == 2 { b"" } else { other };
        upload_with_events(&api, &info, &data, held).await;
        sealed.push(std::fs::read(fx.session_dir.join(events_file_name(i))).unwrap());
    }
    std::fs::remove_file(fx.session_dir.join(events_file_name(0))).unwrap();
    fx.journal
        .set_session_state(fx.session, SessionState::Stopped)
        .unwrap();

    let (stop, task, handle) = start_uploader_with(&srv, &token, &fx.journal, |cfg| {
        cfg.local_retention = Some(Duration::ZERO);
        cfg.prune_interval = Duration::from_millis(100);
    });
    wait_for("all three verified", || verified_in(&fx) == 3).await;
    // What the server held, it still holds.
    for i in 0..3u32 {
        let remote = remote_segment(&srv, &token, fx.session, i).await;
        let held: &[u8] = if i == 2 { b"" } else { other };
        assert_eq!(remote.state, "verified");
        assert_eq!(
            remote.events_sha256.as_deref(),
            Some(hex::encode(Sha256::digest(held)).as_str()),
            "segment {i}"
        );
    }
    // 0 and 1: said once each, with what the server holds and what was
    // sealed, and neither lost nor found.
    let mut mismatches = events_of_kind(&fx, "events_mismatch");
    mismatches.sort_by_key(|m| m["index"].as_u64());
    assert_eq!(mismatches.len(), 2, "{mismatches:?}");
    for (i, m) in mismatches.iter().enumerate() {
        assert_eq!(m["index"], i);
        assert_eq!(
            m["server_events_sha256"],
            hex::encode(Sha256::digest(other))
        );
        assert_eq!(m["server_events_size"], other.len());
        assert_eq!(
            m["sealed_events_sha256"],
            hex::encode(Sha256::digest(&sealed[i]))
        );
        assert_eq!(m["local_events"], ["missing", "present"][i]);
    }
    // 2: the server has it without its events.
    let lost = events_of_kind(&fx, "events_lost");
    assert_eq!(lost.len(), 1, "{lost:?}");
    assert_eq!(lost[0]["index"], 2);
    assert!(events_of_kind(&fx, "events_found").is_empty());
    assert!(events_of_kind(&fx, "segment_lost").is_empty());
    for i in 0..3 {
        let record = fx.journal.absence(fx.session, i).unwrap();
        assert_eq!(record.events_lost, i == 2, "segment {i}: {record:?}");
        // No wait is left running; a sidecar that was given up keeps
        // the time it was given up.
        assert_eq!(
            record.events_gone_ms.is_some(),
            i == 2,
            "segment {i}: {record:?}"
        );
    }
    // Nothing is pruned, and the files that were here are here.
    let mut rx = handle.stats();
    tokio::time::timeout(
        Duration::from_secs(10),
        rx.wait_for(|s| s.prune_unconfirmed_segments == 3),
    )
    .await
    .expect("the pruner never looked at the three")
    .unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(unpruned(&fx), vec![0, 1, 2]);
    for i in 0..3 {
        assert!(fx.path(i).exists(), "the video of segment {i} was pruned");
    }
    for (i, sealed) in sealed.iter().enumerate().skip(1) {
        let on_disk = std::fs::read(fx.session_dir.join(events_file_name(i as u32))).unwrap();
        assert_eq!(&on_disk, sealed, "the events file of segment {i}");
    }
    assert_eq!(handle.stats().borrow().pruned_segments, 0);
    // And it stays so: a new run does not say any of it again.
    stop.cancel();
    task.await.unwrap().unwrap();
    let (stop, task, _handle) = start_uploader_with(&srv, &token, &fx.journal, |_| {});
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(events_of_kind(&fx, "events_mismatch").len(), 2);
    assert_eq!(events_of_kind(&fx, "events_lost").len(), 1);
    assert_eq!(verified_in(&fx), 3);
    stop.cancel();
    task.await.unwrap().unwrap();
}

/// A segment given up for a missing file, with its tombstone not sent
/// yet: the state the tests below start from.
async fn given_up_unsent(srv: &TestServer, token: &str, fx: &Fixture) -> Vec<u8> {
    let (_, data) = fx.seal(0, 1000);
    let api = ApiClient::new(&srv.base_url, token);
    api.register_session(&meta(fx.session)).await.unwrap();
    fx.journal.mark_session_registered(fx.session).unwrap();
    fx.journal
        .note_gone(fx.session, 0, SegmentFile::Video, Duration::from_secs(60))
        .unwrap();
    fx.journal
        .mark_lost_absent(fx.session, 0, "segment file is missing")
        .unwrap();
    data
}

/// A copy that gives the file its full size first and fills it in
/// afterwards: for as long as it runs, the file has the sealed size and
/// other bytes. That is not "another file" either while it is being
/// written. The tombstone is held back, and the segment is uploaded
/// when the copy is done.
#[tokio::test]
async fn a_preallocated_copy_in_progress_keeps_its_tombstone_held() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let token = token(&srv).await;
    let fx = Fixture::new();
    let data = given_up_unsent(&srv, &token, &fx).await;
    let api = ApiClient::new(&srv.base_url, &token);
    // The sealed size from the start, the bytes arriving a tenth at a
    // time.
    let partial = |tenths: usize| {
        let mut bytes = vec![0u8; data.len()];
        let done = data.len() * tenths / 10;
        bytes[..done].copy_from_slice(&data[..done]);
        bytes
    };
    std::fs::write(fx.path(0), partial(1)).unwrap();

    let (stop, task, _handle) = start_uploader_with(&srv, &token, &fx.journal, |cfg| {
        cfg.absence_grace = Duration::from_secs(3600);
    });
    for tenths in 2..10 {
        // Slower than the uploader looks, faster than it takes a file
        // that has stopped changing for another one.
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(fx.state(0), SegmentState::Lost);
        assert_eq!(
            fx.journal.unsent_events().unwrap().len(),
            1,
            "the tombstone left with the copy at {tenths} tenths"
        );
        std::fs::write(fx.path(0), partial(tenths)).unwrap();
    }
    let status = api.segment_status(fx.session, 0).await.map(|s| s.state);
    assert_ne!(
        status.as_deref().ok(),
        Some("lost"),
        "the tombstone was sent"
    );
    assert!(
        fx.journal
            .absence(fx.session, 0)
            .unwrap()
            .returned_waited_ms
            > 0,
        "the hold was not timed"
    );

    std::fs::write(fx.path(0), &data).unwrap();
    wait_for("segment verified", || fx.state(0) == SegmentState::Verified).await;
    assert!(events_of_kind(&fx, "segment_lost").is_empty());
    assert_eq!(events_of_kind(&fx, "segment_recovered").len(), 1);
    stop.cancel();
    task.await.unwrap().unwrap();
}

/// A file of the sealed size with other bytes that nobody writes to is
/// another file: after a few looks that find it unchanged, the loss
/// stands and the server is told, long before the grace period is over.
#[tokio::test]
async fn a_file_of_the_sealed_size_with_other_bytes_that_stays_so_is_another_file() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let token = token(&srv).await;
    let fx = Fixture::new();
    let data = given_up_unsent(&srv, &token, &fx).await;
    let api = ApiClient::new(&srv.base_url, &token);
    let mut other = data.clone();
    let last = other.len() - 1;
    other[last] ^= 1;
    std::fs::write(fx.path(0), &other).unwrap();

    let (stop, task, _handle) = start_uploader_with(&srv, &token, &fx.journal, |cfg| {
        cfg.absence_grace = Duration::from_secs(3600);
    });
    wait_for_async("the tombstone on the server", || async {
        api.segment_status(fx.session, 0)
            .await
            .is_ok_and(|s| s.state == "lost")
    })
    .await;
    assert_eq!(fx.state(0), SegmentState::Lost);
    assert_eq!(std::fs::read(fx.path(0)).unwrap(), other);
    stop.cancel();
    task.await.unwrap().unwrap();
}

/// The looks that decide that a file of the sealed size with other
/// bytes is another file are a relook apart, however often the
/// uploader's loop is woken in between (every sealed segment and every
/// finished task wakes it, and a held tombstone asks for a look on
/// every pass). Woken every 50 ms with a relook of 500 ms, the
/// tombstone of an unchanged file must stay held for two relooks, not
/// for three passes of the loop.
#[tokio::test]
async fn waking_the_uploader_does_not_shorten_the_looks_at_a_returned_file() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let token = token(&srv).await;
    let fx = Fixture::new();
    let data = given_up_unsent(&srv, &token, &fx).await;
    let api = ApiClient::new(&srv.base_url, &token);
    let mut other = data.clone();
    let last = other.len() - 1;
    other[last] ^= 1;
    std::fs::write(fx.path(0), &other).unwrap();
    let relook = Duration::from_millis(500);
    let lost_on_server = || async {
        api.segment_status(fx.session, 0)
            .await
            .is_ok_and(|s| s.state == "lost")
    };

    let started = std::time::Instant::now();
    let (stop, task, handle) = start_uploader_with(&srv, &token, &fx.journal, |cfg| {
        cfg.absence_grace = Duration::from_secs(3600);
        cfg.absence_relook = relook;
    });
    let waker = tokio::spawn(async move {
        loop {
            handle.notify();
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    });
    // Well into the second relook, and many passes of the loop later,
    // the tombstone has not left.
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(fx.journal.unsent_events().unwrap().len(), 1);
    assert!(
        !lost_on_server().await,
        "the tombstone left after {:?}",
        started.elapsed()
    );
    // It leaves once the third look, two relooks after the first, has
    // found the same bytes again.
    wait_for_async("the tombstone on the server", lost_on_server).await;
    assert!(
        started.elapsed() >= 2 * relook,
        "the tombstone left after {:?}",
        started.elapsed()
    );
    assert_eq!(fx.state(0), SegmentState::Lost);
    assert_eq!(std::fs::read(fx.path(0)).unwrap(), other);
    waker.abort();
    let _ = waker.await;
    stop.cancel();
    task.await.unwrap().unwrap();
}

/// A segment sealed without a record of its events file (the file
/// could not be read then, or the journal is older than the record),
/// with no events file on disk now, that the server already holds with
/// an events file. Nothing here says which events the segment had, so
/// nothing says the server's are wrong: the segment is `Uploaded`, and
/// no mismatch, loss or error is reported.
#[tokio::test]
async fn a_segment_without_a_seal_record_that_the_server_holds_is_not_called_a_mismatch() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let token = token(&srv).await;
    let fx = Fixture::new();
    let api = ApiClient::new(&srv.base_url, &token);
    api.register_session(&meta(fx.session)).await.unwrap();
    fx.begin(0);
    let info = fx.finish_with_events(0, None);
    assert_eq!(fx.journal.events_digest(fx.session, 0).unwrap(), None);
    let data = std::fs::read(fx.path(0)).unwrap();
    let held: &[u8] = b"{\"t_hns\":7,\"type\":\"key_down\"}\n";
    upload_with_events(&api, &info, &data, held).await;
    assert_eq!(fx.state(0), SegmentState::Sealed);

    let (stop, task, handle) = start_uploader_with(&srv, &token, &fx.journal, |_| {});
    wait_for("segment verified", || fx.state(0) == SegmentState::Verified).await;
    let remote = remote_segment(&srv, &token, fx.session, 0).await;
    assert_eq!(
        remote.events_sha256.as_deref(),
        Some(hex::encode(Sha256::digest(held)).as_str())
    );
    for kind in [
        "events_mismatch",
        "events_lost",
        "events_found",
        "segment_lost",
    ] {
        assert!(events_of_kind(&fx, kind).is_empty(), "{kind} was logged");
    }
    assert!(!fx.journal.absence(fx.session, 0).unwrap().events_lost);
    tokio::time::sleep(Duration::from_millis(700)).await;
    let stats = handle.stats().borrow().clone();
    assert_eq!(stats.last_error, None, "an error was reported");
    assert!(stats.events_lost_segments.is_empty());
    stop.cancel();
    task.await.unwrap().unwrap();
}

/// A tombstone is not held back for ever by a file that never becomes
/// the sealed one, whatever that file does and however often the
/// uploader is restarted. Here the file stays too short and something
/// keeps writing to it, so it never looks the same twice; and the
/// uploader is stopped and started again before the grace period is
/// over. The hold is timed in the journal across both, and when it has
/// lasted the grace period the loss stands and the server is told.
///
/// The hold counts the time the file was looked for, each look adding
/// at most three relooks (here 3 x 100 ms) since the one before, so a
/// stalled runner makes it slower on the clock, never faster. What is
/// checked is therefore the hold in the journal, not the clock: it never
/// goes back after the restart, the tombstone is not sent before it has
/// reached the grace period, and it is sent before the hold could have
/// gone on much past it (which a hold started over by the restart
/// would). The clock only gives the lower bound.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tombstone_is_not_held_for_ever_by_a_file_that_keeps_changing_or_a_restart() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let token = token(&srv).await;
    let fx = Fixture::new();
    let data = given_up_unsent(&srv, &token, &fx).await;
    let api = ApiClient::new(&srv.base_url, &token);
    let path = fx.path(0);
    let half = data[..data.len() / 2].to_vec();
    std::fs::write(&path, &half).unwrap();
    // On a thread of its own: its blocking writes never hold up the
    // uploader's runtime. It stops when the test ends, also by a panic
    // (the guard), and a write that fails once the test's files are
    // gone is no error of its own.
    struct StopOnDrop(Arc<std::sync::atomic::AtomicBool>);
    impl Drop for StopOnDrop {
        fn drop(&mut self) {
            self.0.store(false, std::sync::atomic::Ordering::SeqCst);
        }
    }
    let touching = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let stop_touching = StopOnDrop(touching.clone());
    let toucher = {
        let (path, half, touching) = (path.clone(), half.clone(), touching.clone());
        std::thread::spawn(move || {
            let mut n = 0u8;
            while touching.load(std::sync::atomic::Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(40));
                n = n.wrapping_add(1);
                // Another size and another modification time each time.
                let mut bytes = half.clone();
                bytes.extend(std::iter::repeat_n(n, usize::from(n % 7) + 1));
                let _ = std::fs::write(&path, bytes);
            }
        })
    };
    let grace = Duration::from_secs(3);
    let grace_ms = grace.as_millis() as i64;
    // The most one look adds to the hold: three relooks of 100 ms (see
    // `start_uploader_with`).
    let look_gap_ms = 300;
    let held = || {
        fx.journal
            .absence(fx.session, 0)
            .unwrap()
            .returned_waited_ms
    };
    let lost_on_server = || async {
        api.segment_status(fx.session, 0)
            .await
            .is_ok_and(|s| s.state == "lost")
    };

    let (stop, task, _handle) = start_uploader_with(&srv, &token, &fx.journal, |cfg| {
        cfg.absence_grace = grace;
    });
    wait_for("some of the hold timed", || held() >= 1000).await;
    stop.cancel();
    task.await.unwrap().unwrap();
    let before = held();
    assert!(
        before < grace_ms - 2 * look_gap_ms,
        "the test was too slow: {before} ms"
    );
    assert_eq!(fx.journal.unsent_events().unwrap().len(), 1);
    assert!(!lost_on_server().await, "the tombstone was sent too early");

    let restarted = unix_ms();
    let (stop, task, _handle) = start_uploader_with(&srv, &token, &fx.journal, |cfg| {
        cfg.absence_grace = grace;
    });
    // The hold is read before the server is asked: a hold that was over
    // when read was over when the server answered, and the tombstone
    // leaves on the pass after the look that ended the hold, with no
    // look in between.
    // A generous bound on the clock, so that looks that came far less
    // often than every relook (say only on the idle wake) fail here
    // rather than pass slowly: then each look adds at most one gap, and
    // what was left of the hold takes far longer than this.
    let deadline = std::time::Instant::now() + 10 * grace;
    let took = loop {
        let now_held = held();
        // The hold went on from where the first run left it.
        assert!(
            now_held >= before,
            "the hold was started over: {now_held} ms after {before} ms"
        );
        if lost_on_server().await {
            assert!(
                held() >= grace_ms,
                "the tombstone left before the hold was over: {} ms",
                held()
            );
            break unix_ms() - restarted;
        }
        assert!(
            now_held < grace_ms + 2 * look_gap_ms,
            "the hold went on to {now_held} ms without the tombstone being sent"
        );
        assert!(
            std::time::Instant::now() < deadline,
            "the tombstone did not leave within 10 x the grace period: looks are too rare"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    // Never sooner than what was left of the hold, less the one gap the
    // first look after the restart may count.
    assert!(
        took >= grace_ms - before - look_gap_ms,
        "the tombstone left {took} ms after the restart, with {before} ms held before"
    );
    assert_eq!(fx.state(0), SegmentState::Lost);
    drop(stop_touching);
    toucher.join().unwrap();
    assert!(path.exists(), "the file was deleted");
    stop.cancel();
    task.await.unwrap().unwrap();
}

/// The other end of that: a file that stays incomplete, unchanged, for
/// the whole grace period is not the segment coming back. The loss
/// stands, the server is told, and the file is left where it is.
#[tokio::test]
async fn a_file_that_stays_incomplete_does_not_hold_its_tombstone_for_ever() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let token = token(&srv).await;
    let fx = Fixture::new();
    let (_, data) = fx.seal(0, 1000);
    let api = ApiClient::new(&srv.base_url, &token);
    api.register_session(&meta(fx.session)).await.unwrap();
    fx.journal.mark_session_registered(fx.session).unwrap();
    fx.journal
        .note_gone(fx.session, 0, SegmentFile::Video, Duration::from_secs(60))
        .unwrap();
    fx.journal
        .mark_lost_absent(fx.session, 0, "segment file is missing")
        .unwrap();
    let half = &data[..data.len() / 2];
    std::fs::write(fx.path(0), half).unwrap();

    let (stop, task, _handle) = start_uploader_with(&srv, &token, &fx.journal, |cfg| {
        cfg.absence_grace = Duration::from_millis(600);
    });
    wait_for_async("the tombstone on the server", || async {
        api.segment_status(fx.session, 0)
            .await
            .is_ok_and(|s| s.state == "lost")
    })
    .await;
    assert_eq!(fx.state(0), SegmentState::Lost);
    assert_eq!(std::fs::read(fx.path(0)).unwrap(), half);
    stop.cancel();
    task.await.unwrap().unwrap();
}

/// Recordings on a detachable volume. A previous run left the segment
/// `Uploading` with its only part already stored; then the volume went
/// away and the uploader was started again. The resumed upload has no
/// part left to read from disk, so nothing but the checks before it
/// can notice that the files are out of sight: without them an empty
/// events file is uploaded and verified, and when the volume is back
/// the pruner deletes the video and the real events file.
#[cfg(unix)]
#[tokio::test]
async fn a_resumed_upload_checks_its_files_before_it_sends_anything() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let token = token(&srv).await;
    let (fx, storage_dir) = Fixture::with_recordings_elsewhere();
    let (info, data) = fx.seal(0, 1000);
    let events_path = fx.session_dir.join(events_file_name(0));
    let events = std::fs::read(&events_path).unwrap();

    // The previous run: upload started, the one part stored and journaled.
    let api = ApiClient::new(&srv.base_url, &token);
    api.register_session(&meta(fx.session)).await.unwrap();
    fx.journal.mark_session_registered(fx.session).unwrap();
    let start = api
        .start_upload(
            &info,
            events.len() as u64,
            &hex::encode(Sha256::digest(&events)),
            5 * MIB,
        )
        .await
        .unwrap();
    assert_eq!(start.video_parts.len(), 1, "the test needs a single part");
    let part = &start.video_parts[0];
    let etag = api
        .put_presigned_bytes(&part.url, data.clone().into())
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
                part_number: part.part_number,
                etag,
                size: part.size,
            },
        )
        .unwrap();

    // The volume goes away, the uploader starts.
    let away = storage_dir.with_extension("away");
    std::fs::rename(&storage_dir, &away).unwrap();
    let (stop, task, handle) = start_uploader_with(&srv, &token, &fx.journal, |cfg| {
        cfg.local_retention = Some(Duration::ZERO);
        cfg.prune_interval = Duration::from_millis(100);
    });
    wait_for("retries while the volume is away", || {
        let row = fx.journal.segment(fx.session, 0).unwrap().unwrap();
        assert!(
            matches!(row.state, SegmentState::Sealed | SegmentState::Uploading),
            "{:?} while its files were out of sight ({:?})",
            row.state,
            row.last_error
        );
        row.attempts >= 2
            && row
                .last_error
                .as_deref()
                .unwrap_or("")
                .contains("not reachable")
    })
    .await;
    let status = api.segment_status(fx.session, 0).await.unwrap();
    assert_eq!(status.state, "pending", "something was completed");

    // The volume is back with everything on it.
    std::fs::rename(&away, &storage_dir).unwrap();
    handle.notify();
    wait_for("segment verified", || fx.state(0) == SegmentState::Verified).await;
    let remote = remote_segment(&srv, &token, fx.session, 0).await;
    assert_eq!(remote.events_status.as_deref(), Some("ok"));
    assert_eq!(
        remote.events_sha256.as_deref(),
        Some(hex::encode(Sha256::digest(&events)).as_str())
    );
    assert_eq!(remote.events_size, Some(events.len() as u64));
    wait_for("files pruned", || {
        !fx.path(0).exists() && !events_path.exists()
    })
    .await;
    stop.cancel();
    task.await.unwrap().unwrap();
}

/// The video on the server is the one recorded here, but its events
/// file is not the one on disk: the journal has no seal-time digest for
/// the segment (as in rows written before the journal recorded one),
/// the events file was out of its directory when the segment went up,
/// so it went up as `missing`, and now the file is back. The pruner
/// hashes what is on disk, finds the server does not hold it, and keeps
/// both files; it says so once, and the other segments are pruned.
#[tokio::test]
async fn files_stay_when_the_server_holds_other_events() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let token = token(&srv).await;
    let fx = Fixture::new();
    // Sealed without an events file: no digest in the journal.
    fx.begin(0);
    fx.finish_with_events(0, None);
    fx.seal(1, 1000);
    assert!(fx.journal.events_digest(fx.session, 0).unwrap().is_none());
    let (stop, task, handle) = start_uploader_with(&srv, &token, &fx.journal, |cfg| {
        cfg.local_retention = None;
    });
    wait_for("both verified", || verified_in(&fx) == 2).await;
    finish_session(&srv, &fx, &handle).await;
    stop.cancel();
    task.await.unwrap().unwrap();
    let remote = remote_segment(&srv, &token, fx.session, 0).await;
    assert_eq!(remote.events_status.as_deref(), Some("missing"));
    assert_eq!(remote.events_size, Some(0));

    // The events file turns up.
    let events_path = fx.session_dir.join(events_file_name(0));
    let events = "{\"t_hns\":5,\"type\":\"key\"}\n";
    std::fs::write(&events_path, events).unwrap();

    let (stop, task, handle) = start_uploader_with(&srv, &token, &fx.journal, |cfg| {
        cfg.local_retention = Some(Duration::ZERO);
        cfg.prune_interval = Duration::from_millis(100);
    });
    wait_for("segment 1 pruned", || !fx.path(1).exists()).await;
    let mut rx = handle.stats();
    let stats = tokio::time::timeout(
        Duration::from_secs(10),
        rx.wait_for(|s| s.prune_unconfirmed_segments == 1),
    )
    .await
    .expect("stats never showed the segment that is kept")
    .unwrap()
    .clone();
    assert_eq!(stats.pruned_segments, 1);
    // Many prune passes later: still both files, said exactly once.
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(fx.path(0).exists(), "the video was deleted");
    assert_eq!(std::fs::read_to_string(&events_path).unwrap(), events);
    assert_eq!(unpruned(&fx), vec![0]);
    let said = events_of_kind(&fx, "prune_unconfirmed");
    assert_eq!(said.len(), 1, "{said:?}");
    assert_eq!(said[0]["index"], 0);
    assert_eq!(handle.stats().borrow().pruned_segments, 1);
    assert!(
        fx.journal.session(fx.session).unwrap().is_some(),
        "a session with files left stays in the journal"
    );
    stop.cancel();
    task.await.unwrap().unwrap();

    // Said once per segment, not once per run.
    let (stop, task, handle) = start_uploader_with(&srv, &token, &fx.journal, |cfg| {
        cfg.local_retention = Some(Duration::ZERO);
        cfg.prune_interval = Duration::from_millis(100);
    });
    let mut rx = handle.stats();
    tokio::time::timeout(
        Duration::from_secs(10),
        rx.wait_for(|s| s.prune_unconfirmed_segments == 1),
    )
    .await
    .expect("stats never showed the segment that is kept")
    .unwrap();
    assert_eq!(events_of_kind(&fx, "prune_unconfirmed").len(), 1);
    assert!(fx.path(0).exists() && events_path.exists());
    stop.cancel();
    task.await.unwrap().unwrap();
}

/// Files of one segment that cannot be deleted (here: its events path
/// is a directory, standing in for a file another program holds open)
/// do not stop the pruner at that segment: the others are pruned, and
/// the one that failed shows in the stats and is tried again later.
#[tokio::test]
async fn one_segment_that_cannot_be_deleted_does_not_stop_the_pruner() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let token = token(&srv).await;
    let fx = Fixture::new();
    for i in 0..3 {
        fx.seal(i, 1000);
    }
    let (stop, task, handle) = start_uploader_with(&srv, &token, &fx.journal, |cfg| {
        cfg.local_retention = None;
    });
    wait_for("all verified", || verified_in(&fx) == 3).await;
    finish_session(&srv, &fx, &handle).await;
    stop.cancel();
    task.await.unwrap().unwrap();

    let stuck = fx.session_dir.join(events_file_name(0));
    let kept = std::fs::read(&stuck).unwrap();
    std::fs::remove_file(&stuck).unwrap();
    std::fs::create_dir(&stuck).unwrap();

    let (stop, task, handle) = start_uploader_with(&srv, &token, &fx.journal, |cfg| {
        cfg.local_retention = Some(Duration::ZERO);
        cfg.prune_interval = Duration::from_millis(100);
    });
    wait_for("the segments behind it pruned", || {
        !fx.path(1).exists() && !fx.path(2).exists()
    })
    .await;
    let mut rx = handle.stats();
    let stats = tokio::time::timeout(
        Duration::from_secs(10),
        rx.wait_for(|s| s.prune_failed_segments == 1 && s.pruned_segments == 2),
    )
    .await
    .expect("stats never showed the segment that could not be pruned")
    .unwrap()
    .clone();
    assert!(
        stats.last_error.as_deref().unwrap_or("").contains("prune"),
        "{:?}",
        stats.last_error
    );
    assert!(fx.path(0).exists(), "half of a segment was deleted");
    assert_eq!(unpruned(&fx), vec![0]);

    // Whatever held the file lets go: the segment is pruned on a later try.
    std::fs::remove_dir(&stuck).unwrap();
    std::fs::write(&stuck, &kept).unwrap();
    wait_for("segment 0 pruned", || {
        !fx.path(0).exists() && !stuck.exists()
    })
    .await;
    stop.cancel();
    task.await.unwrap().unwrap();
}

/// The server stops accepting the device token (the device was removed
/// there). The uploader stops sending and says why; nothing in the
/// journal changes and no file is touched. After the device is enrolled
/// again, a new uploader on the same journal takes the backlog up: what
/// the server had not heard of goes up under the new device. A session
/// the server already holds under the old device is refused for the new
/// one (403): it is parked, its files stay, and it goes up once the
/// server's operator has given the session to the new device.
#[tokio::test]
async fn a_revoked_token_keeps_the_backlog_until_the_device_is_enrolled_again() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let old_token = token(&srv).await;
    let known = Fixture::new();
    known.seal(0, 1000);
    let (stop, task, handle) = start_uploader_with(&srv, &old_token, &known.journal, |cfg| {
        cfg.auth_probe_delay = Duration::from_millis(300);
    });
    wait_for("the first segment verified", || {
        known.state(0) == SegmentState::Verified
    })
    .await;

    // The device is removed on the server.
    srv.sql(
        "UPDATE devices SET token_hash = sha256(token_hash) WHERE $1::uuid IS NOT NULL",
        known.session.0,
    )
    .await;
    // Recording goes on: one more segment of the session the server
    // knows, and a session it has never heard of.
    known.seal(1, 1000);
    let fresh = known.another_session();
    fresh.seal(0, 1000);
    handle.notify();
    let mut rx = handle.stats();
    let stats = tokio::time::timeout(
        Duration::from_secs(20),
        rx.wait_for(|s| s.auth_rejected.is_some()),
    )
    .await
    .expect("the refused token was never noticed")
    .unwrap()
    .clone();
    assert!(stats.auth_rejected.unwrap().contains("401"));
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(known.state(1), SegmentState::Sealed);
    assert_eq!(fresh.state(0), SegmentState::Sealed);
    assert!(known.path(1).is_file() && fresh.path(0).is_file());
    assert_eq!(handle.stats().borrow().backlog_segments, 2);
    stop.cancel();
    task.await.unwrap().unwrap();

    // Enrolled again: a new device, a new token, the same journal.
    let again = enroll(&srv.base_url, ENROLL_KEY, "DESKTOP-E2E-AGAIN", "Windows 11")
        .await
        .unwrap();
    let (stop, task, handle) = start_uploader_with(&srv, &again.token, &known.journal, |cfg| {
        cfg.park_retry = Duration::from_secs(2);
    });
    wait_for("the unknown session uploaded under the new device", || {
        fresh.state(0) == SegmentState::Verified
    })
    .await;
    // The session of the old device is refused, not lost.
    let mut rx = handle.stats();
    tokio::time::timeout(
        Duration::from_secs(10),
        rx.wait_for(|s| {
            s.parked_sessions
                .iter()
                .any(|p| p.session_id == known.session)
        }),
    )
    .await
    .expect("the old device's session was never parked")
    .unwrap();
    assert!(handle.stats().borrow().auth_rejected.is_none());
    assert_eq!(known.state(1), SegmentState::Sealed);
    assert!(known.path(1).is_file());

    // The operator hands the session to the new device.
    srv.sql(
        "UPDATE sessions SET device_id = (SELECT id FROM devices WHERE name = 'DESKTOP-E2E-AGAIN')
          WHERE id = $1",
        known.session.0,
    )
    .await;
    wait_for("the rest of the old session verified", || {
        known.state(1) == SegmentState::Verified
    })
    .await;
    stop.cancel();
    task.await.unwrap().unwrap();
}

/// A pause that comes in the middle of a part ends that transfer at
/// once: no more bytes go out while paused. When uploads are let go
/// again the parts journaled before the pause are not sent again; only
/// the part that was cut off and the ones after it are.
#[tokio::test]
async fn a_pause_in_the_middle_of_a_part_stops_the_transfer_and_keeps_the_parts_done() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let token = token(&srv).await;
    let fx = Fixture::new();
    // About 12 MB: three 5 MiB parts.
    let (info, data) = fx.seal(0, 100_000);
    assert!(info.size_bytes > 10 * MIB, "{}", info.size_bytes);
    // Slow enough that the pause finds a part under way: 2 MiB/s, about
    // six seconds for the segment.
    let (stop, task, handle) = start_uploader_with(&srv, &token, &fx.journal, |cfg| {
        cfg.bandwidth_limit_bytes_per_sec = Some(2 * MIB);
    });
    let parts = || fx.journal.parts(fx.session, 0).unwrap();
    // Paused once a part is done and the next one has bytes on the wire
    // (the count is published every half second).
    let sum = |rows: &[PartRow]| rows.iter().map(|p| p.size).sum::<u64>();
    wait_for("a part done and the next under way", || {
        let done = parts();
        !done.is_empty() && handle.stats().borrow().bytes_uploaded > sum(&done) + 256 * 1024
    })
    .await;
    handle.set_limits(UploadLimits {
        paused: true,
        bytes_per_sec: 2 * MIB,
    });
    let done_at_pause = parts();
    assert!(
        done_at_pause.len() < 3,
        "every part was done before the pause: {done_at_pause:?}"
    );

    // The transfer under way ends: what was sent stops growing. (The
    // count is published every half second.)
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let paused_at = handle.stats().borrow().bytes_uploaded;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(handle.stats().borrow().bytes_uploaded, paused_at);
    assert!(paused_at < data.len() as u64, "{paused_at}");
    assert_ne!(fx.state(0), SegmentState::Verified);
    assert!(handle.stats().borrow().paused);
    // A part can finish in the moment the pause is taken; none is lost.
    let kept = parts();
    for done in &done_at_pause {
        assert!(kept.contains(done), "{done:?} not in {kept:?}");
    }

    // Let go: the segment is finished, and the parts journaled when the
    // pause came went over the wire once.
    handle.set_limits(UploadLimits::default());
    wait_for("the segment verified after a pause mid-part", || {
        fx.state(0) == SegmentState::Verified
    })
    .await;
    // Published every half second.
    tokio::time::sleep(Duration::from_millis(700)).await;
    let after = handle.stats().borrow().bytes_uploaded - paused_at;
    let kept_bytes: u64 = kept.iter().map(|p| p.size).sum();
    let events = std::fs::metadata(fx.session_dir.join(events_file_name(0)))
        .unwrap()
        .len();
    assert!(
        after <= data.len() as u64 - kept_bytes + events,
        "sent {after} after the pause; {kept_bytes} of {} were done",
        data.len()
    );
    // A part was under way when the pause came: more went out before it
    // than the parts that were done...
    assert!(
        paused_at > kept_bytes + events,
        "no part was cut off: {paused_at} sent, {kept_bytes} in done parts"
    );
    // ...and that part went out again, whole, with the ones after it.
    assert!(
        after >= data.len() as u64 - kept_bytes,
        "sent {after} after the pause; {} were left",
        data.len() as u64 - kept_bytes
    );
    let finished = parts();
    assert_eq!(finished.len(), 3, "{finished:?}");
    for done in &kept {
        assert!(finished.contains(done), "{done:?} was sent again");
    }
    stop.cancel();
    task.await.unwrap().unwrap();
}

/// Paused uploads send no segment bytes, keep the server informed, and
/// pick up where they were when they are let go again. A cap set while
/// running takes hold without a restart.
#[tokio::test]
async fn paused_uploads_wait_and_resume_and_the_cap_can_change_while_running() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let token = token(&srv).await;
    let fx = Fixture::new();
    // About 120 kB.
    let (info, _) = fx.seal(0, 1000);
    assert!(info.size_bytes > 100_000, "{}", info.size_bytes);
    let (stop, task, handle) = start_uploader_with(&srv, &token, &fx.journal, |cfg| {
        cfg.start_paused = true;
    });
    assert!(handle.limits().paused);
    // The session is registered and the backlog is known, but no
    // segment moves.
    let mut rx = handle.stats();
    tokio::time::timeout(
        Duration::from_secs(20),
        rx.wait_for(|s| s.paused && s.backlog_segments == 1),
    )
    .await
    .expect("the paused uploader never reported its backlog")
    .unwrap();
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(fx.state(0), SegmentState::Sealed);
    assert_eq!(handle.stats().borrow().bytes_uploaded, 0);

    // Let go, with a cap: the segment goes up, and not faster than the
    // cap allows (over 100 kB at 50 kB/s with one second of burst: a
    // second at least).
    let began = std::time::Instant::now();
    handle.set_limits(UploadLimits {
        paused: false,
        bytes_per_sec: 50_000,
    });
    wait_for("the segment verified after the pause", || {
        fx.state(0) == SegmentState::Verified
    })
    .await;
    assert!(
        began.elapsed() >= Duration::from_millis(900),
        "{:?}",
        began.elapsed()
    );
    assert!(!handle.stats().borrow().paused);

    // Paused again while more is sealed: it waits. The cap is lifted
    // with the same call that resumes.
    handle.set_limits(UploadLimits {
        paused: true,
        bytes_per_sec: 50_000,
    });
    fx.seal(1, 1000);
    handle.notify();
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(fx.state(1), SegmentState::Sealed);
    assert!(fx.path(1).is_file());
    handle.set_limits(UploadLimits::default());
    wait_for("the second segment verified", || {
        fx.state(1) == SegmentState::Verified
    })
    .await;
    stop.cancel();
    task.await.unwrap().unwrap();
}
