//! Kill a live recorder mid-segment (SIGKILL / TerminateProcess) and check
//! that crash recovery leaves a consistent, honest, playable result.

mod common;

use segcap_core::fmp4;
use segcap_core::journal::{Journal, JOURNAL_FILE_NAME};
use segcap_core::model::{SegmentState, SessionId, SessionState, HNS_PER_SEC};
use segcap_core::recovery;
use std::collections::HashSet;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

const SIM: &str = env!("CARGO_BIN_EXE_segcap-sim");

#[test]
fn kill_mid_segment_then_recover() {
    let tmp = tempfile::tempdir().unwrap();
    let fx = common::fixtures(tmp.path());
    let data = tmp.path().join("data");

    let mut child = Command::new(SIM)
        .args(["record", "--data-dir"])
        .arg(&data)
        .arg("--h264")
        .arg(&fx.h264)
        .arg("--aac")
        .arg(&fx.aac)
        .args([
            "--fps",
            "30",
            "--segment-secs",
            "2",
            "--realtime",
            "--loop-secs",
            "60",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn segcap-sim");

    // Read sealed-segment lines on a thread so the wait can time out.
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let mut sealed: Vec<serde_json::Value> = Vec::new();
    while sealed.len() < 2 {
        match rx.recv_timeout(Duration::from_secs(60)) {
            Ok(line) => sealed.push(serde_json::from_str(&line).expect("JSON line")),
            Err(e) => {
                let _ = child.kill();
                panic!("segcap-sim produced {} segments before {e:?}", sealed.len());
            }
        }
    }
    // The live recorder holds the data directory: recovery refuses to run.
    let busy = Command::new(SIM)
        .args(["recover", "--data-dir"])
        .arg(&data)
        .output()
        .unwrap();
    assert!(!busy.status.success());
    assert!(String::from_utf8_lossy(&busy.stderr).contains("another segcap process"));
    // Segment 2 opened at t = 4 s. 1.5 s later it holds one complete
    // fragment (written at t = 5 s) and a half-collected GOP.
    std::thread::sleep(Duration::from_millis(1500));
    child.kill().expect("kill");
    child.wait().expect("reap"); // on Windows, handles close only after exit
    while let Ok(line) = rx.try_recv() {
        sealed.push(serde_json::from_str(&line).unwrap());
    }
    let session_id: SessionId = sealed[0]["session_id"].as_str().unwrap().parse().unwrap();
    let sealed_before: HashSet<u64> = sealed
        .iter()
        .map(|v| v["index"].as_u64().unwrap())
        .collect();

    let journal = Journal::open(&data.join(JOURNAL_FILE_NAME)).unwrap();
    let before = journal.segments(session_id).unwrap();
    let open: Vec<_> = before
        .iter()
        .filter(|s| s.state == SegmentState::Recording)
        .collect();
    // Usually one segment is being written; zero if the kill landed between
    // sealing one segment and journaling the next.
    assert!(open.len() <= 1, "at most one segment was being written");
    let partial = open.first().map(|s| s.index);
    let partial_len_before = open
        .first()
        .and_then(|s| std::fs::metadata(&s.path).map(|m| m.len()).ok());

    let report = recovery::recover(&journal).unwrap();
    assert_eq!(report.sessions_interrupted, vec![session_id]);

    let session = journal.session(session_id).unwrap().unwrap();
    assert_eq!(session.state, SessionState::Interrupted);
    let rows = journal.segments(session_id).unwrap();

    for row in &rows {
        if sealed_before.contains(&u64::from(row.index)) {
            // Segments sealed before the crash are untouched and intact.
            assert_eq!(row.state, SegmentState::Sealed);
            let info = row.info.as_ref().unwrap();
            assert!(!info.recovered);
            assert_eq!(std::fs::metadata(&row.path).unwrap().len(), info.size_bytes);
            assert_eq!(
                segcap_core::fsutil::sha256_file(&row.path).unwrap(),
                info.sha256
            );
            let p = fmp4::probe(&row.path).unwrap();
            assert_eq!(p.complete_len, info.size_bytes);
            // 2 s segments of 30 fps video (x264 may add a scene-cut IDR,
            // so derive the count from the duration rather than assume 60).
            let frame = HNS_PER_SEC / 30;
            assert_eq!(
                i64::from(p.video_samples),
                (info.duration_hns + frame / 2) / frame
            );
            assert!(info.duration_hns >= 2 * HNS_PER_SEC - frame / 2);
        }
    }

    if let Some(partial) = partial {
        check_partial(&rows, partial, partial_len_before, &report, session_id);
    } else {
        assert!(report.segments_salvaged.is_empty() && report.segments_lost.is_empty());
    }

    assert_no_orphans(&session.dir, &rows);
    let events = journal.events(session_id).unwrap();
    let crash = events
        .iter()
        .find(|(_, kind, _)| kind == "crash_recovered")
        .expect("crash_recovered event");
    assert!(crash.2["salvaged"].is_array() && crash.2["lost"].is_array());

    // Second run, through the CLI: nothing left to do.
    drop(journal);
    let out = Command::new(SIM)
        .args(["recover", "--data-dir"])
        .arg(&data)
        .output()
        .unwrap();
    assert!(out.status.success());
    let second: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(second["sessions_interrupted"], serde_json::json!([]));
    assert_eq!(second["segments_salvaged"], serde_json::json!([]));
    assert_eq!(second["segments_lost"], serde_json::json!([]));
    assert_eq!(second["orphan_files_removed"], 0);
    let journal = Journal::open(&data.join(JOURNAL_FILE_NAME)).unwrap();
    assert_eq!(journal.segments(session_id).unwrap(), rows);
    assert_eq!(journal.events(session_id).unwrap().len(), events.len());
}

fn assert_no_orphans(dir: &Path, rows: &[segcap_core::journal::SegmentRow]) {
    let known: HashSet<_> = rows
        .iter()
        .filter(|r| r.state != SegmentState::Lost)
        .flat_map(|r| [r.path.clone(), r.events_path.clone()])
        .collect();
    for entry in std::fs::read_dir(dir).unwrap() {
        let p = entry.unwrap().path();
        assert!(known.contains(&p), "orphan file {}", p.display());
    }
}

fn check_partial(
    rows: &[segcap_core::journal::SegmentRow],
    partial: u32,
    partial_len_before: Option<u64>,
    report: &recovery::RecoveryReport,
    session_id: SessionId,
) {
    let use_ffprobe = common::have_tool("ffprobe");
    let row = rows.iter().find(|r| r.index == partial).unwrap();
    eprintln!(
        "partial segment {partial}: {:?}, report {report:?}",
        row.state
    );
    match row.state {
        SegmentState::Sealed => {
            let info = row.info.as_ref().unwrap();
            assert!(info.recovered);
            assert_eq!(report.segments_salvaged.len(), 1);
            let (_, idx, dropped) = report.segments_salvaged[0];
            assert_eq!(idx, partial);
            assert_eq!(Some(info.size_bytes + dropped), partial_len_before);
            let p = fmp4::probe(&row.path).unwrap();
            assert!(p.fragments >= 1);
            assert_eq!(p.complete_len, info.size_bytes);
            assert_eq!(std::fs::metadata(&row.path).unwrap().len(), info.size_bytes);
            assert_eq!(
                segcap_core::fsutil::sha256_file(&row.path).unwrap(),
                info.sha256
            );
            // Continues the previous segment's timeline.
            let prev = rows.iter().find(|r| r.index + 1 == partial).unwrap();
            let prev_info = prev.info.as_ref().unwrap();
            assert!((p.start_hns - (prev_info.start_hns + prev_info.duration_hns)).abs() <= 112);
            // Sidecar is whole JSON lines.
            let ev = std::fs::read_to_string(&row.events_path).unwrap();
            assert!(ev.is_empty() || ev.ends_with('\n'));
            for line in ev.lines() {
                serde_json::from_str::<serde_json::Value>(line).unwrap();
            }
            if use_ffprobe {
                let streams = common::ffprobe(&row.path);
                let v = streams.iter().find(|s| s.codec_type == "video").unwrap();
                assert_eq!(v.frames, u64::from(p.video_samples));
            }
        }
        SegmentState::Lost => {
            assert_eq!(report.segments_lost, vec![(session_id, partial)]);
            assert!(!row.path.exists());
        }
        other => panic!("partial segment left in {other:?}"),
    }
}
