//! A server that refuses the device token. Runs against a raw TCP "server"
//! that answers every request with 401 until it is told to accept; no
//! database needed.

use segcap_core::journal::Journal;
use segcap_core::model::{
    events_file_name, segment_file_name, SegmentInfo, SegmentState, SessionId, SessionMeta,
    VideoCodec,
};
use segcap_uploader::{CancellationToken, Uploader, UploaderConfig};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// What the fake server saw: the request line of every request.
#[derive(Default)]
struct Seen {
    lines: Mutex<Vec<String>>,
    accept: AtomicBool,
}

impl Seen {
    fn lines(&self) -> Vec<String> {
        self.lines.lock().unwrap().clone()
    }
    fn about_sessions(&self) -> usize {
        self.lines()
            .iter()
            .filter(|l| l.contains("/v1/sessions/"))
            .count()
    }
    fn heartbeats(&self) -> usize {
        self.lines()
            .iter()
            .filter(|l| l.contains("/v1/heartbeat"))
            .count()
    }
}

async fn server(seen: Arc<Seen>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let (sock, _) = listener.accept().await.unwrap();
            tokio::spawn(serve(sock, seen.clone()));
        }
    });
    url
}

async fn serve(mut sock: TcpStream, seen: Arc<Seen>) {
    loop {
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            if sock.read(&mut byte).await.unwrap_or(0) == 0 {
                return;
            }
            head.push(byte[0]);
        }
        let head = String::from_utf8_lossy(&head).to_string();
        let len: usize = head
            .lines()
            .find_map(|l| {
                l.to_ascii_lowercase()
                    .strip_prefix("content-length:")
                    .map(|v| v.trim().parse().unwrap())
            })
            .unwrap_or(0);
        let mut body = vec![0u8; len];
        if sock.read_exact(&mut body).await.is_err() {
            return;
        }
        let line = head.lines().next().unwrap_or_default().to_string();
        seen.lines.lock().unwrap().push(line.clone());
        let answer = if !seen.accept.load(Ordering::SeqCst) {
            let body = r#"{"error":"unauthorized","message":"unknown device token"}"#;
            format!(
                "HTTP/1.1 401 Unauthorized\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
                body.len()
            )
        } else if line.contains("/v1/heartbeat") {
            "HTTP/1.1 204 No Content\r\ncontent-length: 0\r\n\r\n".to_string()
        } else {
            // Enough to see that requests about sessions flow again.
            let body = r#"{"error":"unavailable","message":"not in this test"}"#;
            format!(
                "HTTP/1.1 503 Service Unavailable\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
                body.len()
            )
        };
        if sock.write_all(answer.as_bytes()).await.is_err() {
            return;
        }
    }
}

fn sealed_session(journal: &Journal, root: &Path) -> (SessionId, std::path::PathBuf) {
    let id = SessionId::new();
    let dir = root.join(id.to_string());
    std::fs::create_dir_all(&dir).unwrap();
    journal
        .create_session(
            &SessionMeta {
                session_id: id,
                started_at: "2026-01-01T00:00:00Z".into(),
                device_name: "DESKTOP-AUTH".into(),
                os_version: "Windows 11".into(),
                width: 64,
                height: 64,
                fps: 30,
                video_codec: VideoCodec::H264,
                encoder_name: "test".into(),
                hardware_encoder: false,
                audio: false,
                input_events: true,
                segment_target_hns: 40_000_000,
            },
            &dir,
        )
        .unwrap();
    let path = dir.join(segment_file_name(0));
    let events = dir.join(events_file_name(0));
    let data = vec![7u8; 4096];
    std::fs::write(&path, &data).unwrap();
    std::fs::write(&events, b"").unwrap();
    journal.begin_segment(id, 0, &path, &events).unwrap();
    journal
        .seal_segment(&SegmentInfo {
            session_id: id,
            index: 0,
            start_hns: 0,
            duration_hns: 40_000_000,
            size_bytes: data.len() as u64,
            sha256: hex::encode(Sha256::digest(&data)),
            recovered: false,
        })
        .unwrap();
    (id, path)
}

async fn wait_for(what: &str, mut cond: impl FnMut() -> bool) {
    for _ in 0..400 {
        if cond() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("timed out waiting for {what}");
}

#[tokio::test]
async fn a_refused_token_stops_the_requests_and_keeps_the_backlog() {
    let seen = Arc::new(Seen::default());
    let url = server(seen.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let journal = Journal::open(&dir.path().join("journal.db")).unwrap();
    let (first, first_file) = sealed_session(&journal, dir.path());

    let mut cfg = UploaderConfig::new(&url, "sct_revoked", journal.clone());
    cfg.auth_probe_delay = Duration::from_millis(400);
    let up = Uploader::new(cfg).unwrap();
    let handle = up.handle();
    let stop = CancellationToken::new();
    let task = tokio::spawn(up.run(stop.clone()));

    let mut stats = handle.stats();
    tokio::time::timeout(
        Duration::from_secs(10),
        stats.wait_for(|s| s.auth_rejected.is_some()),
    )
    .await
    .expect("the refusal was never noticed")
    .unwrap();
    // Whatever was under way when the first 401 arrived has ended.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let before = seen.about_sessions();
    let heartbeats_before = seen.heartbeats();

    // The recorder keeps sealing and waking the uploader, as it does
    // every four seconds for hours.
    let mut later = Vec::new();
    for _ in 0..5 {
        later.push(sealed_session(&journal, dir.path()));
        handle.notify();
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    assert_eq!(
        seen.about_sessions(),
        before,
        "nothing about sessions or segments is sent while the token is refused: {:?}",
        seen.lines()
    );
    // Only the probe went out: a heartbeat, on a schedule that slows
    // down (0.4 s, then 0.8 s: two at most in this time, not one per
    // wake).
    let probes = seen.heartbeats() - heartbeats_before;
    assert!(
        (1..=2).contains(&probes),
        "{probes} probes: {:?}",
        seen.lines()
    );
    // The backlog is exactly as it was sealed: nothing given up, nothing
    // counted as a failed attempt, every file in place.
    assert_eq!(handle.stats().borrow().backlog_segments, 6);
    for (id, path) in later.iter().chain([&(first, first_file.clone())]) {
        let row = journal.segment(*id, 0).unwrap().unwrap();
        assert_eq!(row.state, SegmentState::Sealed);
        assert_eq!(row.attempts, 0);
        assert!(path.is_file());
    }

    // The server accepts the token again: the next probe finds out, and
    // the sessions are taken up without waiting out any park.
    seen.accept.store(true, Ordering::SeqCst);
    tokio::time::timeout(
        Duration::from_secs(10),
        stats.wait_for(|s| s.auth_rejected.is_none()),
    )
    .await
    .expect("the lockout never ended")
    .unwrap();
    wait_for("requests about sessions to flow again", || {
        seen.about_sessions() > before
    })
    .await;
    wait_for("the parks made by the refusals to be lifted", || {
        handle.stats().borrow().parked_sessions.is_empty()
    })
    .await;

    stop.cancel();
    task.await.unwrap().unwrap();
}
