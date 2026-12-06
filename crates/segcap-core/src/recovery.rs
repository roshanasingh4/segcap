//! Crash recovery, run once at startup before recording or uploading.
//!
//! # Contract
//!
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
//! Sealed segments whose file is missing are not decided here: they are
//! listed as deferred and left to the uploader, which gives a missing
//! file a grace period (kept in the journal) before it gives it up.
//! Files in a session dir that match the segcap naming pattern but are
//! unknown to the journal are deleted; any other file is left alone.
//! Segments already sealed or uploading are left for the uploader to resume.
//! The caller must hold the single-instance lock
//! ([`crate::instance::InstanceLock`]): recovery truncates files and must
//! never run against a live recorder.
//!
//! # Safety rules (what recovery will never do)
//!
//! - Never tombstone anything in a session whose directory is missing (an
//!   unmounted drive, a renamed folder). The session is reported in
//!   `sessions_skipped`, marked `Interrupted` if it was recording, and its
//!   segments are left untouched for a later run.
//! - A segment that was being recorded and whose file is missing is
//!   tombstoned only if the file's own directory exists, so "cannot see
//!   it" is never mistaken for "gone". A segment that was sealed is never
//!   tombstoned here for a missing file (see above).
//! - Never delete a file that any journal row refers to, including rows
//!   tombstoned because their file was missing: if such a file reappears it
//!   is kept for a human to look at.
//! - One failing segment or session does not stop the others. Failures are
//!   collected in `errors`, the affected rows stay as they were, and the
//!   next run retries them. A recording session is still marked
//!   `Interrupted`. Callers should log errors and start recording anyway.
//!
//! # Implementation notes
//!
//! - Idempotent: every step either moves a row out of the state that
//!   triggers it, or deletes unreferenced files. A crash during recovery is
//!   repaired by the next run (a truncated but unsealed file is salvaged
//!   again, which truncates nothing). Unsalvageable files are deleted
//!   before their row is tombstoned, so no referenced leftovers remain.
//! - Each journal change the server must hear about is committed in the
//!   same transaction as its event (`mark_lost_with_event`,
//!   `interrupt_session`), so events are never lost or duplicated.
//! - `crash_recovered` detail: `{"salvaged": [indices], "lost": [indices],
//!   "deferred": [indices], "bytes_dropped": n}` for what this run did in
//!   that session; `deferred` lists segments left for a later run.
//! - Segments in `Uploading` whose file is missing are left to the
//!   uploader like sealed ones. `Uploaded` and `Verified` segments no
//!   longer need their local file.
//! - Only sessions that can need work are loaded
//!   ([`Journal::sessions_needing_recovery`]), so startup cost does not grow
//!   with history.

use crate::fmp4;
use crate::fsutil;
use crate::journal::{Journal, SegmentRow, SessionRow};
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
    /// Sessions left alone because their directory is not reachable.
    pub sessions_skipped: Vec<(SessionId, String)>,
    /// Failures that did not stop recovery; the affected rows are retried
    /// on the next run.
    pub errors: Vec<String>,
}

impl RecoveryReport {
    /// True if recovery found nothing to do.
    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }
}

/// Repair the journal and files after a crash. Returns `Err` only if the
/// journal itself cannot be read; everything else is collected in
/// [`RecoveryReport::errors`].
pub fn recover(journal: &Journal) -> anyhow::Result<RecoveryReport> {
    let mut report = RecoveryReport::default();
    for session in journal.sessions_needing_recovery()? {
        let id = session.meta.session_id;
        if let Err(e) = recover_session(journal, &session, &mut report) {
            tracing::error!(%id, error = %format!("{e:#}"), "session recovery failed");
            report.errors.push(format!("session {id}: {e:#}"));
        }
    }
    Ok(report)
}

/// What happened to one session's segments in this run.
#[derive(Default)]
struct SessionOutcome {
    salvaged: Vec<SegmentIndex>,
    lost: Vec<SegmentIndex>,
    deferred: Vec<SegmentIndex>,
    bytes_dropped: u64,
}

fn recover_session(
    journal: &Journal,
    session: &SessionRow,
    report: &mut RecoveryReport,
) -> anyhow::Result<()> {
    let id = session.meta.session_id;
    let mut out = SessionOutcome::default();
    let dir_present = exists(&session.dir)?;
    let segments = journal.segments(id)?;

    if !dir_present {
        let why = format!("session directory {} not found", session.dir.display());
        tracing::warn!(
            %id,
            dir = %session.dir.display(),
            "session directory not found; leaving the session for a later run"
        );
        report.sessions_skipped.push((id, why));
        out.deferred = segments
            .iter()
            .filter(|s| needs_file(s.state))
            .map(|s| s.index)
            .collect();
    } else {
        for seg in &segments {
            if let Err(e) = recover_segment(journal, seg, &mut out, report) {
                let msg = format!("segment {id}/{}: {e:#}", seg.index);
                tracing::error!(
                    %id,
                    index = seg.index,
                    error = %format!("{e:#}"),
                    "segment could not be recovered"
                );
                report.errors.push(msg);
                out.deferred.push(seg.index);
            }
        }
    }

    let detail = serde_json::json!({
        "salvaged": out.salvaged,
        "lost": out.lost,
        "deferred": out.deferred,
        "bytes_dropped": out.bytes_dropped,
    });
    if session.state == SessionState::Recording {
        journal.interrupt_session(id, "crash_recovered", &detail)?;
        report.sessions_interrupted.push(id);
        tracing::warn!(%id, salvaged = ?out.salvaged, lost = ?out.lost, "session was interrupted");
    } else if !out.salvaged.is_empty() || !out.lost.is_empty() {
        // A finished session can still have a segment repaired late (its
        // directory came back) or a file go missing.
        journal.log_event(id, "crash_recovered", &detail)?;
    }

    if dir_present {
        report.orphan_files_removed += remove_orphans(journal, id, &session.dir)?;
    }
    Ok(())
}

/// States in which a segment's local file is still needed.
fn needs_file(state: SegmentState) -> bool {
    matches!(
        state,
        SegmentState::Recording | SegmentState::Sealed | SegmentState::Uploading
    )
}

fn recover_segment(
    journal: &Journal,
    seg: &SegmentRow,
    out: &mut SessionOutcome,
    report: &mut RecoveryReport,
) -> anyhow::Result<()> {
    if !needs_file(seg.state) {
        return Ok(());
    }
    let id = seg.session_id;
    // "Missing" only counts if we can see the directory it should be in.
    let file_dir_present = match seg.path.parent() {
        Some(d) => exists(d)?,
        None => false,
    };
    let file_present = exists(&seg.path)?;
    if !file_present && !file_dir_present {
        anyhow::bail!(
            "directory of {} is not reachable; leaving the segment as is",
            seg.path.display()
        );
    }
    match seg.state {
        SegmentState::Recording => {
            if !file_present {
                fsutil::remove_file_if_exists(&seg.events_path)?;
                lose_segment(journal, seg, "segment file never reached the disk")?;
            } else if let Some(dropped) = salvage_segment(journal, seg)? {
                tracing::info!(%id, index = seg.index, dropped, "segment salvaged");
                report.segments_salvaged.push((id, seg.index, dropped));
                out.salvaged.push(seg.index);
                out.bytes_dropped += dropped;
                return Ok(());
            } else {
                // Nothing playable: delete first, then tombstone. A crash in
                // between leaves a Recording row without a file, which the
                // next run tombstones; no referenced leftovers.
                fsutil::remove_file_if_exists(&seg.path)?;
                fsutil::remove_file_if_exists(&seg.events_path)?;
                lose_segment(journal, seg, "no complete fragment survived the crash")?;
            }
        }
        _ if !file_present => {
            // Sealed or uploading, and the file is not there right now.
            // Not decided here: a file that is briefly out of its folder
            // at startup would be tombstoned within the second. The
            // uploader gives it its grace period, measured from the
            // first look that found it gone and kept in the journal.
            tracing::warn!(%id, index = seg.index, "sealed segment file not found; left to the uploader");
            out.deferred.push(seg.index);
            return Ok(());
        }
        _ => return Ok(()),
    }
    report.segments_lost.push((id, seg.index));
    out.lost.push(seg.index);
    Ok(())
}

/// Salvage one `Recording` segment whose file exists. `None` means nothing
/// playable is left.
fn salvage_segment(journal: &Journal, seg: &SegmentRow) -> anyhow::Result<Option<u64>> {
    let before = std::fs::metadata(&seg.path)
        .with_context(|| format!("stat {}", seg.path.display()))?
        .len();
    let Some(probe) = fmp4::salvage(&seg.path)? else {
        return Ok(None);
    };
    // The sidecar must be valid JSON Lines; a torn last line is dropped. If
    // it never made it to disk, an empty one is still a valid sidecar.
    if !exists(&seg.events_path)? {
        std::fs::File::create(&seg.events_path)
            .with_context(|| format!("create {}", seg.events_path.display()))?;
    }
    // Truncates if needed and always fsyncs.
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
    Ok(Some(before.saturating_sub(probe.complete_len)))
}

/// Tombstone a segment, together with its `segment_lost` event.
fn lose_segment(journal: &Journal, seg: &SegmentRow, reason: &str) -> anyhow::Result<()> {
    tracing::warn!(session = %seg.session_id, index = seg.index, reason, "segment lost");
    journal.mark_lost_with_event(seg.session_id, seg.index, reason)?;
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

/// Delete segcap-named regular files in `dir` that no journal row of the
/// session refers to (in any state).
fn remove_orphans(journal: &Journal, id: SessionId, dir: &Path) -> anyhow::Result<usize> {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e).with_context(|| format!("list {}", dir.display())),
    };
    let known: HashSet<OsString> = journal
        .segments(id)?
        .iter()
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
        let journal = Journal::open(&dir.path().join(crate::journal::JOURNAL_FILE_NAME)).unwrap();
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
                        data: crate::fmp4::test_avcc(40, 7),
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
        assert_eq!(r.segments_lost, vec![(f.id, 0), (f.id, 1)]);
        for i in 0..2 {
            let row = f.journal.segment(f.id, i).unwrap().unwrap();
            assert_eq!(row.state, SegmentState::Lost);
            assert!(row.last_error.is_some());
            assert!(!row.path.exists());
            // Crash leftovers are deleted.
            assert!(!row.events_path.exists());
        }
        // The sealed segment whose video vanished is not decided at
        // startup: the uploader gives the file its grace period. Its
        // sidecar is kept (never delete what a row names).
        let row = f.journal.segment(f.id, 2).unwrap().unwrap();
        assert_eq!(row.state, SegmentState::Sealed);
        assert!(row.events_path.exists());
        let events = event_kinds(&f);
        let lost: Vec<_> = events.iter().filter(|(k, _)| k == "segment_lost").collect();
        assert_eq!(lost.len(), 2);
        assert_eq!(lost[0].1["index"], 0);
        assert!(lost[0].1["reason"].is_string());
        let crash = events.iter().find(|(k, _)| k == "crash_recovered").unwrap();
        assert_eq!(crash.1["lost"], serde_json::json!([0, 1]));
        assert_eq!(crash.1["deferred"], serde_json::json!([2]));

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
    fn files_of_lost_rows_are_never_deleted() {
        let f = fixture();
        write_segment(&f, 0, 1, 0);
        seal_normally(&f, 0);
        // Tombstoned because the file was missing, then the file came back.
        f.journal
            .mark_lost(f.id, 0, "segment file missing")
            .unwrap();
        let r = recover(&f.journal).unwrap();
        assert_eq!(r.orphan_files_removed, 0);
        assert!(r.segments_lost.is_empty());
        assert!(f.sdir.join(segment_file_name(0)).exists());
        assert!(f.sdir.join(events_file_name(0)).exists());
    }

    #[test]
    fn unreachable_session_dir_is_skipped_not_tombstoned() {
        let f = fixture();
        write_segment(&f, 0, 2, 0);
        seal_normally(&f, 0);
        let complete = write_segment(&f, 1, 1, 77);
        let sessions = f.sdir.parent().unwrap().to_path_buf();
        let away = sessions.with_file_name("sessions.away");
        std::fs::rename(&sessions, &away).unwrap();

        let r = recover(&f.journal).unwrap();
        assert_eq!(r.sessions_skipped.len(), 1);
        assert_eq!(r.sessions_skipped[0].0, f.id);
        assert!(r.segments_lost.is_empty() && r.segments_salvaged.is_empty());
        assert_eq!(r.sessions_interrupted, vec![f.id]);
        assert_eq!(
            f.journal.segment(f.id, 0).unwrap().unwrap().state,
            SegmentState::Sealed
        );
        assert_eq!(
            f.journal.segment(f.id, 1).unwrap().unwrap().state,
            SegmentState::Recording
        );
        let crash = event_kinds(&f);
        assert_eq!(crash[0].1["deferred"], serde_json::json!([0, 1]));

        // The directory comes back: the open segment is salvaged, nothing lost.
        std::fs::rename(&away, &sessions).unwrap();
        let r = recover(&f.journal).unwrap();
        assert!(r.sessions_skipped.is_empty() && r.segments_lost.is_empty());
        assert_eq!(r.segments_salvaged, vec![(f.id, 1, 77)]);
        let row = f.journal.segment(f.id, 1).unwrap().unwrap();
        assert_eq!(row.info.unwrap().size_bytes, complete);
        assert!(f.sdir.join(segment_file_name(0)).exists());
        assert!(recover(&f.journal).unwrap().is_empty());
        assert!(event_kinds(&f).iter().all(|(k, _)| k != "segment_lost"));
    }

    #[test]
    fn moving_the_data_dir_keeps_everything() {
        let f = fixture();
        write_segment(&f, 0, 2, 0);
        seal_normally(&f, 0);
        write_segment(&f, 1, 1, 10);
        let Fixture {
            journal, id, _dir, ..
        } = f;
        drop(journal);
        let root = _dir.path().to_path_buf();
        let moved = root.with_file_name(format!(
            "{}-moved",
            root.file_name().unwrap().to_str().unwrap()
        ));
        std::fs::rename(&root, &moved).unwrap();
        let result = std::panic::catch_unwind(|| {
            let j = Journal::open(&moved.join(crate::journal::JOURNAL_FILE_NAME)).unwrap();
            let r = recover(&j).unwrap();
            assert!(r.segments_lost.is_empty(), "{r:?}");
            assert!(r.sessions_skipped.is_empty(), "{r:?}");
            assert_eq!(r.segments_salvaged, vec![(id, 1, 10)]);
            let rows = j.segments(id).unwrap();
            assert!(rows
                .iter()
                .all(|s| s.path.starts_with(&moved) && s.path.exists()));
        });
        std::fs::rename(&moved, &root).unwrap();
        result.unwrap();
    }

    #[test]
    fn one_bad_segment_does_not_stop_the_rest() {
        let f = fixture();
        // Segment 0's "file" is a directory: reading it fails with an I/O
        // error (not a format error), on every platform.
        let p0 = f.sdir.join(segment_file_name(0));
        std::fs::create_dir(&p0).unwrap();
        f.journal
            .begin_segment(f.id, 0, &p0, &f.sdir.join(events_file_name(0)))
            .unwrap();
        write_segment(&f, 1, 1, 5);

        let r = recover(&f.journal).unwrap();
        assert_eq!(r.errors.len(), 1, "{r:?}");
        assert!(r.errors[0].contains("segment"));
        assert_eq!(r.segments_salvaged, vec![(f.id, 1, 5)]);
        assert_eq!(r.sessions_interrupted, vec![f.id]);
        assert_eq!(
            f.journal.segment(f.id, 0).unwrap().unwrap().state,
            SegmentState::Recording
        );
        assert_eq!(event_kinds(&f)[0].1["deferred"], serde_json::json!([0]));
        assert!(p0.is_dir());
    }
}
