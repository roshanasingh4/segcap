//! Crash recovery, run once at startup before recording or uploading.
//!
//! CONTRACT:
//! For every session still in `Recording` (the process died mid-session):
//! - each segment in `Recording` is salvaged with `fmp4::salvage`: the file
//!   is truncated to its last complete fragment and sealed with
//!   `recovered = true`; if nothing playable remains it is marked `Lost`
//!   and the file deleted. Its events sidecar is truncated to the last
//!   complete line.
//! - the session becomes `Interrupted` and a `crash_recovered` event is
//!   logged, plus one `segment_lost` event per lost segment with detail
//!   `{"index": n, "reason": "..."}` (forwarded to the server by the uploader).
//!
//! Sealed segments whose file is missing are marked `Lost` the same way.
//! Files in a session dir that match the segcap naming pattern but are
//! unknown to the journal are deleted; any other file is left alone.
//! Segments already sealed or uploading are left for the uploader to resume.
//! The caller must hold the single-instance lock: recovery truncates files
//! and must never run against a live recorder.
//!
//! Implementation notes
//! - Idempotent by construction: every step either moves a journal row out
//!   of the state that triggers it, or deletes files that are already
//!   unreferenced. A crash during recovery is repaired by the next run: a
//!   truncated-but-unsealed file is simply salvaged again (a no-op
//!   truncation), and a file left behind after `Lost` is an orphan.
//! - Each journal change that the server must hear about is committed in
//!   the same transaction as its event (`mark_lost_with_event`,
//!   `interrupt_session`), so events are never lost or duplicated.
//! - `crash_recovered` detail: `{"salvaged": [indices], "lost": [indices],
//!   "bytes_dropped": n}`, covering what this run changed in the session.
//! - Segments in `Uploading` whose file is missing are also marked `Lost`:
//!   the upload cannot finish without the bytes. `Uploaded` and `Verified`
//!   segments no longer need their local file.

use crate::fmp4;
use crate::fsutil;
use crate::journal::{Journal, SegmentRow};
use crate::model::{SegmentIndex, SegmentInfo, SegmentState, SessionId, SessionState};
use anyhow::Context;
use std::collections::HashSet;
use std::ffi::OsString;
use std::io::ErrorKind;
use std::path::Path;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RecoveryReport {
    pub sessions_interrupted: Vec<SessionId>,
    pub segments_salvaged: Vec<(SessionId, SegmentIndex, u64 /* bytes dropped */)>,
    pub segments_lost: Vec<(SessionId, SegmentIndex)>,
    pub orphan_files_removed: usize,
}

impl RecoveryReport {
    /// True if recovery found nothing to do.
    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }
}

pub fn recover(journal: &Journal) -> anyhow::Result<RecoveryReport> {
    let mut report = RecoveryReport::default();
    for session in journal.sessions()? {
        let id = session.meta.session_id;
        let mut salvaged = Vec::new();
        let mut lost = Vec::new();
        let mut bytes_dropped = 0u64;

        for seg in journal.segments(id)? {
            match seg.state {
                SegmentState::Recording => match salvage_segment(journal, &seg)? {
                    Ok(dropped) => {
                        tracing::info!(%id, index = seg.index, dropped, "segment salvaged");
                        report.segments_salvaged.push((id, seg.index, dropped));
                        salvaged.push(seg.index);
                        bytes_dropped += dropped;
                    }
                    Err(reason) => {
                        lose_segment(journal, &seg, reason)?;
                        report.segments_lost.push((id, seg.index));
                        lost.push(seg.index);
                    }
                },
                SegmentState::Sealed | SegmentState::Uploading if !exists(&seg.path)? => {
                    lose_segment(journal, &seg, "segment file missing")?;
                    report.segments_lost.push((id, seg.index));
                    lost.push(seg.index);
                }
                _ => {}
            }
        }

        let detail = serde_json::json!({
            "salvaged": salvaged,
            "lost": lost,
            "bytes_dropped": bytes_dropped,
        });
        if session.state == SessionState::Recording {
            journal.interrupt_session(id, "crash_recovered", &detail)?;
            report.sessions_interrupted.push(id);
            tracing::warn!(%id, ?salvaged, ?lost, "recording session was interrupted");
        } else if !salvaged.is_empty() || !lost.is_empty() {
            // A finished session can still have had a file go missing.
            journal.log_event(id, "crash_recovered", &detail)?;
        }

        report.orphan_files_removed += remove_orphans(journal, id, &session.dir)?;
    }
    Ok(report)
}

/// Salvage one `Recording` segment. The outer error is an I/O or journal
/// failure (abort recovery, retry next start); the inner `Err` is the reason
/// the segment is unrecoverable.
fn salvage_segment(
    journal: &Journal,
    seg: &SegmentRow,
) -> anyhow::Result<Result<u64, &'static str>> {
    let before = match std::fs::metadata(&seg.path) {
        Ok(m) => m.len(),
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return Ok(Err("segment file never reached the disk"))
        }
        Err(e) => return Err(e).with_context(|| format!("stat {}", seg.path.display())),
    };
    let Some(probe) = fmp4::salvage(&seg.path)? else {
        return Ok(Err("no complete fragment survived the crash"));
    };
    // The sidecar must be valid JSON Lines; a torn last line is dropped. If
    // it never made it to disk, an empty one is still a valid sidecar.
    if !exists(&seg.events_path)? {
        std::fs::File::create(&seg.events_path)
            .and_then(|f| f.sync_all())
            .with_context(|| format!("create {}", seg.events_path.display()))?;
    }
    fsutil::truncate_to_last_line(&seg.events_path)?;
    let sha256 = fsutil::sha256_file(&seg.path)?;
    if let Some(dir) = seg.path.parent() {
        fsutil::sync_dir(dir)?;
    }
    journal.seal_segment(&SegmentInfo {
        session_id: seg.session_id,
        index: seg.index,
        start_hns: probe.start_hns,
        duration_hns: probe.duration_hns,
        size_bytes: probe.complete_len,
        sha256,
        recovered: true,
    })?;
    Ok(Ok(before.saturating_sub(probe.complete_len)))
}

/// Tombstone a segment (journal first, with its event), then delete its files.
fn lose_segment(journal: &Journal, seg: &SegmentRow, reason: &str) -> anyhow::Result<()> {
    tracing::warn!(session = %seg.session_id, index = seg.index, reason, "segment lost");
    journal.mark_lost_with_event(seg.session_id, seg.index, reason)?;
    fsutil::remove_file_if_exists(&seg.path)?;
    fsutil::remove_file_if_exists(&seg.events_path)?;
    Ok(())
}

fn exists(p: &Path) -> anyhow::Result<bool> {
    match std::fs::metadata(p) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).with_context(|| format!("stat {}", p.display())),
    }
}

/// `seg_NNNNNN.mp4` or `seg_NNNNNN.events.jsonl` (6 or more digits).
pub fn is_segcap_file_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("seg_") else {
        return false;
    };
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    digits >= 6 && matches!(&rest[digits..], ".mp4" | ".events.jsonl")
}

/// Delete segcap-named files in `dir` that no live journal row refers to.
/// Files of `Lost` segments count as unreferenced.
fn remove_orphans(journal: &Journal, id: SessionId, dir: &Path) -> anyhow::Result<usize> {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e).with_context(|| format!("list {}", dir.display())),
    };
    let known: HashSet<OsString> = journal
        .segments(id)?
        .iter()
        .filter(|s| s.state != SegmentState::Lost)
        .flat_map(|s| [s.path.file_name(), s.events_path.file_name()])
        .flatten()
        .map(|n| n.to_os_string())
        .collect();
    let mut removed = 0;
    for entry in entries {
        let entry = entry.with_context(|| format!("list {}", dir.display()))?;
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue; // not ours: segcap names are ASCII
        };
        if !is_segcap_file_name(name_str) || known.contains(&name) {
            continue;
        }
        if !entry.file_type()?.is_file() {
            continue;
        }
        if fsutil::remove_file_if_exists(&entry.path())? {
            tracing::info!(path = %entry.path().display(), "removed orphan file");
            removed += 1;
        }
    }
    if removed > 0 {
        fsutil::sync_dir(dir)?;
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fmp4::Fmp4Writer;
    use crate::media::{EncodedSample, TrackKind, VideoTrackConfig};
    use crate::model::{events_file_name, segment_file_name, SessionMeta, VideoCodec, HNS_PER_SEC};
    use std::io::Write;
    use std::path::PathBuf;

    // Field order matters on Windows: the journal must close before the
    // temp dir is removed, and fields drop in declaration order.
    struct Fixture {
        journal: Journal,
        id: SessionId,
        sdir: PathBuf,
        _dir: tempfile::TempDir,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let journal = Journal::open(&dir.path().join("journal.db")).unwrap();
        let id = SessionId::new();
        let sdir = dir.path().join("sessions").join(id.to_string());
        std::fs::create_dir_all(&sdir).unwrap();
        let meta = SessionMeta {
            session_id: id,
            started_at: "2026-01-01T00:00:00Z".into(),
            device_name: "t".into(),
            os_version: "t".into(),
            width: 64,
            height: 64,
            fps: 30,
            video_codec: VideoCodec::H264,
            encoder_name: "t".into(),
            hardware_encoder: false,
            audio: false,
            input_events: true,
            segment_target_hns: 2 * HNS_PER_SEC,
        };
        journal.create_session(&meta, &sdir).unwrap();
        Fixture {
            journal,
            id,
            sdir,
            _dir: dir,
        }
    }

    fn video_cfg() -> VideoTrackConfig {
        VideoTrackConfig {
            width: 64,
            height: 64,
            fps: 30,
            sps: vec![0x67, 0x42, 0xc0, 0x1e, 0xda],
            pps: vec![0x68, 0xce, 0x3c, 0x80],
        }
    }

    /// Begin segment `index` and write `fragments` one-second GOPs into it,
    /// plus `torn` bytes of a partial fragment. Returns the complete length.
    fn write_segment(f: &Fixture, index: SegmentIndex, fragments: i64, torn: usize) -> u64 {
        let path = f.sdir.join(segment_file_name(index));
        let events = f.sdir.join(events_file_name(index));
        f.journal
            .begin_segment(f.id, index, &path, &events)
            .unwrap();
        let mut w = Fmp4Writer::create(&path, &video_cfg(), None).unwrap();
        let base = i64::from(index) * 100;
        for g in 0..fragments {
            let samples: Vec<_> = (0..30)
                .map(|i| {
                    let dts = (base + g * 30 + i) * HNS_PER_SEC / 30;
                    EncodedSample {
                        track: TrackKind::Video,
                        pts: dts,
                        dts,
                        duration: 0,
                        keyframe: i == 0,
                        data: vec![7; 40],
                    }
                })
                .collect();
            w.write_fragment(&samples).unwrap();
        }
        let complete = w.len();
        drop(w);
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        file.write_all(&vec![0xab; torn]).unwrap();
        std::fs::write(
            &events,
            b"{\"t_hns\":1,\"type\":\"mouse_move\",\"x\":1,\"y\":2}\n{\"t_h",
        )
        .unwrap();
        complete
    }

    fn seal_normally(f: &Fixture, index: SegmentIndex) {
        let path = f.sdir.join(segment_file_name(index));
        f.journal
            .seal_segment(&SegmentInfo {
                session_id: f.id,
                index,
                start_hns: 0,
                duration_hns: 1,
                size_bytes: std::fs::metadata(&path).unwrap().len(),
                sha256: fsutil::sha256_file(&path).unwrap(),
                recovered: false,
            })
            .unwrap();
    }

    fn event_kinds(f: &Fixture) -> Vec<(String, serde_json::Value)> {
        f.journal
            .events(f.id)
            .unwrap()
            .into_iter()
            .map(|(_, k, d)| (k, d))
            .collect()
    }

    #[test]
    fn segcap_names() {
        assert!(is_segcap_file_name("seg_000001.mp4"));
        assert!(is_segcap_file_name("seg_000001.events.jsonl"));
        assert!(is_segcap_file_name("seg_1000000.mp4"));
        assert!(!is_segcap_file_name("seg_01.mp4"));
        assert!(!is_segcap_file_name("seg_000001.mp4.bak"));
        assert!(!is_segcap_file_name("notes.txt"));
        assert!(!is_segcap_file_name("seg_abcdef.mp4"));
    }

    #[test]
    fn salvages_truncates_and_interrupts() {
        let f = fixture();
        write_segment(&f, 0, 2, 0);
        seal_normally(&f, 0);
        let complete = write_segment(&f, 1, 2, 500);
        let r = recover(&f.journal).unwrap();
        assert_eq!(r.sessions_interrupted, vec![f.id]);
        assert_eq!(r.segments_salvaged, vec![(f.id, 1, 500)]);
        assert!(r.segments_lost.is_empty());

        let row = f.journal.segment(f.id, 1).unwrap().unwrap();
        assert_eq!(row.state, SegmentState::Sealed);
        let info = row.info.unwrap();
        assert!(info.recovered);
        assert_eq!(info.size_bytes, complete);
        assert_eq!(std::fs::metadata(&row.path).unwrap().len(), complete);
        assert_eq!(info.sha256, fsutil::sha256_file(&row.path).unwrap());
        assert_eq!(info.start_hns, 100 * HNS_PER_SEC / 30);
        assert!((info.duration_hns - 2 * HNS_PER_SEC).abs() <= 112);
        // Torn sidecar line dropped.
        let ev = std::fs::read_to_string(&row.events_path).unwrap();
        assert!(ev.ends_with('\n') && ev.lines().count() == 1);
        // Already sealed segment untouched.
        assert!(
            !f.journal
                .segment(f.id, 0)
                .unwrap()
                .unwrap()
                .info
                .unwrap()
                .recovered
        );

        let session = f.journal.session(f.id).unwrap().unwrap();
        assert_eq!(session.state, SessionState::Interrupted);
        let events = event_kinds(&f);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].0, "crash_recovered");
        assert_eq!(events[0].1["salvaged"], serde_json::json!([1]));
        assert_eq!(events[0].1["lost"], serde_json::json!([]));

        // Idempotent.
        assert!(recover(&f.journal).unwrap().is_empty());
        assert_eq!(event_kinds(&f).len(), 1);
    }

    #[test]
    fn unsalvageable_segments_are_lost_with_events() {
        let f = fixture();
        // Init only, no fragment.
        write_segment(&f, 0, 0, 100);
        // Journal row exists but the file never reached the disk.
        let missing = f.sdir.join(segment_file_name(1));
        f.journal
            .begin_segment(f.id, 1, &missing, &f.sdir.join(events_file_name(1)))
            .unwrap();
        // Sealed earlier but the file has since vanished.
        write_segment(&f, 2, 1, 0);
        seal_normally(&f, 2);
        std::fs::remove_file(f.sdir.join(segment_file_name(2))).unwrap();

        let r = recover(&f.journal).unwrap();
        assert_eq!(r.segments_lost, vec![(f.id, 0), (f.id, 1), (f.id, 2)]);
        for i in 0..3 {
            let row = f.journal.segment(f.id, i).unwrap().unwrap();
            assert_eq!(row.state, SegmentState::Lost);
            assert!(row.last_error.is_some());
            assert!(!row.path.exists());
            assert!(!row.events_path.exists());
        }
        let events = event_kinds(&f);
        let lost: Vec<_> = events.iter().filter(|(k, _)| k == "segment_lost").collect();
        assert_eq!(lost.len(), 3);
        assert_eq!(lost[0].1["index"], 0);
        assert!(lost[0].1["reason"].is_string());
        let crash = events.iter().find(|(k, _)| k == "crash_recovered").unwrap();
        assert_eq!(crash.1["lost"], serde_json::json!([0, 1, 2]));

        assert!(recover(&f.journal).unwrap().is_empty());
        assert_eq!(event_kinds(&f).len(), events.len());
    }

    #[test]
    fn removes_only_segcap_named_orphans() {
        let f = fixture();
        write_segment(&f, 0, 1, 0);
        seal_normally(&f, 0);
        f.journal
            .set_session_state(f.id, SessionState::Stopped)
            .unwrap();
        std::fs::write(f.sdir.join(segment_file_name(7)), b"stale").unwrap();
        std::fs::write(f.sdir.join(events_file_name(7)), b"stale").unwrap();
        std::fs::write(f.sdir.join("notes.txt"), b"keep me").unwrap();
        std::fs::create_dir(f.sdir.join("seg_000009.mp4")).unwrap(); // a directory: leave it

        let r = recover(&f.journal).unwrap();
        assert_eq!(r.orphan_files_removed, 2);
        assert!(r.sessions_interrupted.is_empty());
        assert!(f.sdir.join(segment_file_name(0)).exists());
        assert!(f.sdir.join(events_file_name(0)).exists());
        assert!(f.sdir.join("notes.txt").exists());
        assert!(f.sdir.join("seg_000009.mp4").is_dir());
        assert!(!f.sdir.join(segment_file_name(7)).exists());
        // A stopped session with nothing to repair gets no event.
        assert!(event_kinds(&f).is_empty());
        assert!(recover(&f.journal).unwrap().is_empty());
    }

    #[test]
    fn leftover_files_of_lost_segments_are_orphans() {
        let f = fixture();
        write_segment(&f, 0, 1, 0);
        // Simulate a crash between `mark_lost` and the file deletion.
        f.journal.mark_lost(f.id, 0, "test").unwrap();
        let r = recover(&f.journal).unwrap();
        assert_eq!(r.orphan_files_removed, 2);
        assert!(r.segments_lost.is_empty());
    }
}
