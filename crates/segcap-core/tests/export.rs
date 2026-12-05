//! Dataset export end to end: synthetic sessions recorded through the real
//! segmenter and journal, exported, and checked against the journal, the
//! manifest's own frame mapping and (when available) ffprobe.

mod common;

use segcap_core::export::{
    export_session, ExportError, ExportOptions, GapReason, Manifest, EVENTS_FILE, MANIFEST_FILE,
};
use segcap_core::fmp4;
use segcap_core::fsutil::sha256_file;
use segcap_core::journal::{Journal, JOURNAL_FILE_NAME};
use segcap_core::media::TrackKind;
use segcap_core::model::{
    events_file_name, segment_file_name, Hns, InputEvent, InputEventKind, Modifiers, MouseButton,
    SegmentInfo, SessionId, SessionMeta, VideoCodec, HNS_PER_SEC,
};
use segcap_core::segmenter::{Segmenter, SegmenterConfig};
use segcap_core::sim::SimInput;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const FPS: u32 = 30;
const TITLE: &str = "Secret Project.drp";

struct Session {
    tmp: tempfile::TempDir,
    journal: Journal,
    id: SessionId,
    cfg: SegmenterConfig,
    input: SimInput,
    /// Events pushed so far, by type.
    pushed: BTreeMap<&'static str, u64>,
}

fn nominal(n: u64) -> Hns {
    (n as i64) * HNS_PER_SEC / i64::from(FPS)
}

impl Session {
    /// A session with no segments yet. The checked-in fixture has a
    /// keyframe every 30 frames, so segments rotate every 4 s.
    fn new(audio: bool) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let base = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures");
        let aac = base.join("sine440_22050_mono_10s.aac");
        let input = SimInput::load(
            &base.join("testsrc2_160x90_30fps_10s.h264"),
            audio.then_some(aac.as_path()),
            FPS,
        )
        .unwrap();
        let journal = Journal::open(&tmp.path().join(JOURNAL_FILE_NAME)).unwrap();
        let id = SessionId::new();
        let dir = tmp.path().join("data").join(id.to_string());
        let target = 4 * HNS_PER_SEC;
        journal
            .create_session(
                &SessionMeta {
                    session_id: id,
                    started_at: "2026-01-01T00:00:00Z".into(),
                    device_name: "EDIT-BAY-7".into(),
                    os_version: "test".into(),
                    width: input.video.width,
                    height: input.video.height,
                    fps: FPS,
                    video_codec: VideoCodec::H264,
                    encoder_name: "x264".into(),
                    hardware_encoder: false,
                    audio,
                    input_events: true,
                    segment_target_hns: target,
                },
                &dir,
            )
            .unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = SegmenterConfig {
            session_id: id,
            dir,
            segment_target: target,
            video: input.video.clone(),
            audio: input.audio.clone(),
        };
        Self {
            tmp,
            journal,
            id,
            cfg,
            input,
            pushed: BTreeMap::new(),
        }
    }

    /// Record `count` frames as one run of the recorder. Frame `k` of the
    /// run is session frame `first + k` and is stamped `time_of(first + k)`.
    /// Audio (if any) keeps the simulator's own times, so sessions with
    /// audio must use `nominal` from frame 0.
    fn record(&mut self, first: u64, count: u64, time_of: impl Fn(u64) -> Hns) {
        let mut seg = Segmenter::new(self.cfg.clone(), self.journal.clone()).unwrap();
        let mut k = 0u64;
        let samples: Vec<_> = self.input.samples(count).collect();
        for mut s in samples {
            if s.track != TrackKind::Video {
                seg.push(s).unwrap();
                continue;
            }
            let n = first + k;
            k += 1;
            let t = time_of(n);
            s.dts = t;
            s.pts = t;
            seg.push(s).unwrap();
            let mut push = |kind: &'static str, t_hns: Hns, event: InputEventKind| {
                seg.push_event(InputEvent { t_hns, kind: event }).unwrap();
                *self.pushed.entry(kind).or_insert(0) += 1;
            };
            let x = (n * 7 % 1920) as i32;
            if n.is_multiple_of(3) {
                // Stamped with the frame's own time, like coalesced movement.
                push("mouse_move", t, InputEventKind::MouseMove { x, y: 540 });
            }
            if n % 10 == 4 {
                push(
                    "key",
                    t + 1_000,
                    InputEventKind::Key {
                        vk: 65,
                        scan: 30,
                        down: n % 20 == 4,
                        modifiers: Modifiers {
                            shift: true,
                            ..Default::default()
                        },
                    },
                );
            }
            if n % 15 == 7 {
                push(
                    "mouse_button",
                    t + 150_000,
                    InputEventKind::MouseButton {
                        x,
                        y: 540,
                        button: MouseButton::Left,
                        down: true,
                    },
                );
            }
            if n % 200 == 5 {
                push(
                    "focus_change",
                    t + 200_000,
                    InputEventKind::FocusChange {
                        app: "Resolve.exe".into(),
                        title: TITLE.into(),
                        pid: 42,
                    },
                );
            }
        }
        seg.finish().unwrap();
    }

    fn out(&self, name: &str) -> PathBuf {
        self.tmp.path().join("exports").join(name)
    }

    fn export(&self, name: &str, opts: ExportOptions) -> anyhow::Result<Manifest> {
        export_session(&self.journal, self.id, &self.out(name), &opts)
    }

    fn segment_path(&self, index: u32) -> PathBuf {
        self.cfg.dir.join(segment_file_name(index))
    }
}

fn gaps_allowed() -> ExportOptions {
    ExportOptions {
        include_lost_gaps: true,
        ..Default::default()
    }
}

fn segment_error(r: anyhow::Result<Manifest>) -> (u32, GapReason) {
    match r.unwrap_err().downcast::<ExportError>() {
        Ok(ExportError::Segment { index, reason, .. }) => (index, reason),
        other => panic!("expected a segment error, got {other:?}"),
    }
}

/// Every file under `dir`, as forward-slash relative path to bytes.
fn tree(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(root, &path, out);
            } else {
                let rel = path.strip_prefix(root).unwrap();
                let rel: Vec<_> = rel
                    .components()
                    .map(|c| c.as_os_str().to_str().unwrap())
                    .collect();
                out.insert(rel.join("/"), std::fs::read(&path).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(dir, dir, &mut out);
    out
}

fn read_events(out: &Path) -> Vec<Value> {
    std::fs::read_to_string(out.join(EVENTS_FILE))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

/// The manifest's `hns_to_ticks` rule, written independently of the exporter.
fn tick_of(t_hns: i64) -> i64 {
    assert!(t_hns >= 0);
    (t_hns * 9 + 500) / 1000
}

/// Checks that hold for every export: the manifest on disk is the one
/// returned, the file list is exact, clips are consistent, and every event
/// is in order and points at the frame the manifest's rule gives.
fn check_export(out: &Path, m: &Manifest) -> Vec<Value> {
    let files = tree(out);
    let on_disk: Manifest = serde_json::from_slice(&files[MANIFEST_FILE]).unwrap();
    assert_eq!(&on_disk, m);
    assert_eq!(m.schema_version, 1);

    // `files` lists everything but the manifest, with true sizes and hashes.
    let listed: Vec<&str> = m.files.iter().map(|f| f.path.as_str()).collect();
    let present: Vec<&str> = files
        .keys()
        .map(String::as_str)
        .filter(|p| *p != MANIFEST_FILE)
        .collect();
    assert_eq!(listed, present);
    for f in &m.files {
        assert_eq!(f.bytes, files[&f.path].len() as u64, "{}", f.path);
        assert_eq!(f.sha256, sha256_file(&out.join(&f.path)).unwrap());
    }
    assert_eq!(m.totals.bytes, m.files.iter().map(|f| f.bytes).sum::<u64>());

    // Clips: ordered, disjoint, frames numbered through.
    let mut frame = 0u64;
    let mut prev_end = 0u64;
    let mut frame_tables: Vec<Option<Vec<u64>>> = Vec::new();
    let ffprobe = common::have_tool("ffprobe");
    if !ffprobe {
        eprintln!("note: ffprobe not on PATH, skipping decoder validation");
    }
    for (i, c) in m.clips.iter().enumerate() {
        assert_eq!(c.index as usize, i);
        assert_eq!(c.first_frame, frame);
        assert!(c.frame_count > 0 && c.start_ticks >= prev_end && c.end_ticks > c.start_ticks);
        frame += c.frame_count;
        prev_end = c.end_ticks;
        assert_eq!(c.cfr, c.frame_duration_ticks.is_some());
        assert_eq!(c.cfr, c.frames_file.is_none());
        let table = c.frames_file.as_ref().map(|rel| {
            let lines: Vec<Value> = String::from_utf8(files[rel].clone())
                .unwrap()
                .lines()
                .map(|l| serde_json::from_str(l).unwrap())
                .collect();
            assert_eq!(lines.len() as u64, c.frame_count);
            for (k, l) in lines.iter().enumerate() {
                assert_eq!(l["clip"], i as u64);
                assert_eq!(l["clip_frame"], k as u64);
                assert_eq!(l["frame"], c.first_frame + k as u64);
            }
            let times: Vec<u64> = lines
                .iter()
                .map(|l| l["pts_ticks"].as_u64().unwrap())
                .collect();
            assert_eq!(times[0], c.start_ticks);
            assert!(times.windows(2).all(|w| w[0] < w[1]));
            times
        });
        frame_tables.push(table);

        // Our own parser accepts the joined file and agrees on its shape.
        let p = fmp4::probe_detailed(&out.join(&c.file)).unwrap();
        assert_eq!(
            p.report.complete_len,
            files[&c.file].len() as u64,
            "{} has bytes that are not whole fragments",
            c.file
        );
        assert_eq!(u64::from(p.report.video_samples), c.frame_count);
        assert_eq!(p.report.fragments, c.fragments);
        assert_eq!(p.report.start_hns, c.start_hns);
        assert_eq!(p.report.duration_hns, c.duration_hns);
        // Fragment sequence numbers were renumbered 1..N.
        for (k, f) in p.fragments.iter().enumerate() {
            let at = f.sequence_offset.unwrap() as usize;
            let seq = u32::from_be_bytes(files[&c.file][at..at + 4].try_into().unwrap());
            assert_eq!(seq as usize, k + 1);
        }

        if ffprobe {
            let streams = common::ffprobe(&out.join(&c.file));
            let v = streams.iter().find(|s| s.codec_type == "video").unwrap();
            assert_eq!(v.frames, c.frame_count, "{}", c.file);
            assert_eq!((v.width, v.height), (Some(c.width), Some(c.height)));
            let start = c.start_ticks as f64 / 90_000.0;
            assert!((v.start_time - start).abs() < 1e-3, "{}", c.file);
            assert_eq!(streams.iter().any(|s| s.codec_type == "audio"), c.has_audio);
        }
    }
    assert_eq!(m.totals.frames, frame);
    assert_eq!(m.totals.clips as usize, m.clips.len());
    assert_eq!(m.totals.gaps as usize, m.gaps.len());
    assert_eq!(
        m.totals.duration_hns,
        m.clips.iter().map(|c| c.duration_hns).sum::<i64>()
    );

    // Events.
    let events = read_events(out);
    assert_eq!(m.totals.events, events.len() as u64);
    let mut by_type: BTreeMap<String, u64> = BTreeMap::new();
    let mut without_frame = 0u64;
    let mut prev_t = i64::MIN;
    for e in &events {
        let t = e["t_hns"].as_i64().unwrap();
        assert!(t >= prev_t, "events out of order at {e}");
        prev_t = t;
        assert_eq!(e["t_s"].as_f64().unwrap(), t as f64 / 1e7);
        *by_type
            .entry(e["type"].as_str().unwrap().to_string())
            .or_insert(0) += 1;
        let tick = tick_of(t) as u64;
        let expected = m
            .clips
            .iter()
            .find(|c| c.start_ticks <= tick && tick < c.end_ticks)
            .map(|c| {
                let clip_frame = match c.frame_duration_ticks {
                    Some(d) => (tick - c.start_ticks) / d,
                    None => {
                        let table = frame_tables[c.index as usize].as_ref().unwrap();
                        table.partition_point(|&p| p <= tick) as u64 - 1
                    }
                };
                assert!(clip_frame < c.frame_count);
                (c.index, clip_frame, c.first_frame + clip_frame)
            });
        match expected {
            Some((clip, clip_frame, frame)) => {
                assert_eq!(e["clip"], clip, "{e}");
                assert_eq!(e["clip_frame"], clip_frame, "{e}");
                assert_eq!(e["frame"], frame, "{e}");
                assert!(frame < m.totals.frames);
            }
            None => {
                without_frame += 1;
                assert!(e["clip"].is_null() && e["clip_frame"].is_null() && e["frame"].is_null());
            }
        }
    }
    assert_eq!(m.totals.events_by_type, by_type);
    assert_eq!(m.totals.events_without_frame, without_frame);
    events
}

#[test]
fn totals_match_the_journal_and_events_align_with_frames() {
    let mut s = Session::new(true);
    s.record(0, 420, nominal);
    let m = s.export("a", ExportOptions::default()).unwrap();
    let events = check_export(&s.out("a"), &m);

    let rows = s.journal.segments(s.id).unwrap();
    assert_eq!(rows.len(), 4); // 4 + 4 + 4 + 2 s
    let infos: Vec<_> = rows.iter().map(|r| r.info.clone().unwrap()).collect();
    let journal_frames: u64 = rows
        .iter()
        .map(|r| u64::from(fmp4::probe(&r.path).unwrap().video_samples))
        .sum();
    assert_eq!(journal_frames, 420);
    assert_eq!(m.totals.frames, journal_frames);
    assert_eq!(
        m.totals.duration_hns,
        infos.iter().map(|i| i.duration_hns).sum::<i64>()
    );
    assert_eq!(
        m.totals.source_bytes,
        infos.iter().map(|i| i.size_bytes).sum::<u64>()
    );
    assert_eq!(m.totals.segments_exported, 4);
    assert_eq!(m.totals.segments_lost, 0);
    assert!(m.complete && m.gaps.is_empty() && m.skipped_recording_segments.is_empty());

    // One clip for the whole session: the init section once, then every
    // fragment of every segment.
    assert_eq!(m.clips.len(), 1);
    let c = &m.clips[0];
    assert_eq!((c.first_segment, c.last_segment), (0, 3));
    assert_eq!(c.starts_after, "session_start");
    assert_eq!((c.start_ticks, c.start_hns), (0, infos[0].start_hns));
    assert!(c.cfr && c.has_audio);
    assert_eq!(c.frame_duration_ticks, Some(3000));
    let init_len = fmp4::probe(&rows[0].path).unwrap().init_len;
    let clip_bytes = std::fs::metadata(s.out("a").join(&c.file)).unwrap().len();
    assert_eq!(
        clip_bytes,
        m.totals.source_bytes - init_len * (rows.len() as u64 - 1)
    );

    // Session facts come from the journal; the machine name stays behind.
    assert_eq!(m.session.session_id, s.id);
    assert_eq!((m.session.fps, m.session.state.as_str()), (FPS, "stopped"));
    assert_eq!((m.session.width, m.session.height), (160, 90));
    let manifest_text = std::fs::read_to_string(s.out("a").join(MANIFEST_FILE)).unwrap();
    assert!(!manifest_text.contains("EDIT-BAY-7"));
    assert!(!manifest_text.contains(s.tmp.path().to_str().unwrap()));

    // Nothing was dropped, and an event stamped with frame n's time is on frame n.
    let pushed: BTreeMap<String, u64> = s.pushed.iter().map(|(k, v)| (k.to_string(), *v)).collect();
    assert_eq!(m.totals.events_by_type, pushed);
    assert_eq!(m.totals.events_without_frame, 0);
    let moves: Vec<_> = events
        .iter()
        .filter(|e| e["type"] == "mouse_move")
        .collect();
    assert_eq!(moves.len(), 140);
    for (k, e) in moves.iter().enumerate() {
        assert_eq!(e["frame"], 3 * k as u64);
        assert_eq!(e["x"], (3 * k as u64 * 7) % 1920);
    }
    let key = events.iter().find(|e| e["type"] == "key").unwrap();
    assert_eq!(key["frame"], 4);
    assert_eq!(key["modifiers"]["shift"], true);
    let focus = events.iter().find(|e| e["type"] == "focus_change").unwrap();
    assert_eq!(
        (focus["app"].as_str(), focus["title"].as_str()),
        (Some("Resolve.exe"), Some(TITLE))
    );
}

#[test]
fn lost_middle_segment_gives_two_clips_and_one_gap() {
    let mut s = Session::new(true);
    s.record(0, 420, nominal);
    s.journal.mark_lost(s.id, 1, "test").unwrap();
    let lost = s.journal.segment(s.id, 1).unwrap().unwrap().info.unwrap();

    // By default a hole is an error, and nothing is left behind.
    assert_eq!(
        segment_error(s.export("strict", ExportOptions::default())),
        (1, GapReason::Lost)
    );
    assert!(!s.tmp.path().join("exports").join("strict").exists());
    assert_eq!(
        std::fs::read_dir(s.tmp.path().join("exports"))
            .unwrap()
            .count(),
        0
    );

    let m = s.export("gaps", gaps_allowed()).unwrap();
    let events = check_export(&s.out("gaps"), &m);
    assert!(!m.complete);
    assert_eq!(m.clips.len(), 2);
    assert_eq!((m.clips[0].first_segment, m.clips[0].last_segment), (0, 0));
    assert_eq!((m.clips[1].first_segment, m.clips[1].last_segment), (2, 3));
    assert_eq!(m.clips[1].starts_after, "gap");
    assert_eq!(m.clips[1].first_frame, 120);
    assert_eq!(m.clips[1].start_hns, 8 * HNS_PER_SEC);
    assert_eq!(m.totals.frames, 300);
    assert_eq!((m.totals.segments_exported, m.totals.segments_lost), (3, 1));

    assert_eq!(m.gaps.len(), 1);
    let g = &m.gaps[0];
    assert_eq!((g.first_segment, g.last_segment), (1, 1));
    assert_eq!(g.start_hns, Some(lost.start_hns));
    assert_eq!(g.duration_hns, Some(lost.duration_hns));
    assert_eq!(g.segments.len(), 1);
    assert_eq!(g.segments[0].reason, GapReason::Lost);

    // The lost segment's events are not exported.
    let (from, to) = (lost.start_hns, lost.start_hns + lost.duration_hns);
    assert!(events.iter().all(|e| {
        let t = e["t_hns"].as_i64().unwrap();
        t < from || t >= to
    }));
    assert!(events.iter().any(|e| e["clip"] == 1));
}

#[test]
fn damaged_and_missing_segments_are_detected() {
    let mut s = Session::new(false);
    s.record(0, 300, nominal);

    // Same size, one byte different: only the checksum can tell.
    let path = s.segment_path(1);
    let original = std::fs::read(&path).unwrap();
    let mut flipped = original.clone();
    let at = flipped.len() - 10;
    flipped[at] ^= 0x01;
    std::fs::write(&path, &flipped).unwrap();
    assert_eq!(
        segment_error(s.export("x", ExportOptions::default())),
        (1, GapReason::Sha256Mismatch)
    );
    assert!(!s.out("x").exists());
    let m = s.export("sha", gaps_allowed()).unwrap();
    check_export(&s.out("sha"), &m);
    assert_eq!(m.gaps[0].segments[0].reason, GapReason::Sha256Mismatch);
    assert_eq!(m.clips.len(), 2);

    let mut longer = original.clone();
    longer.push(0);
    std::fs::write(&path, &longer).unwrap();
    assert_eq!(
        segment_error(s.export("x", ExportOptions::default())),
        (1, GapReason::SizeMismatch)
    );

    std::fs::remove_file(&path).unwrap();
    assert_eq!(
        segment_error(s.export("x", ExportOptions::default())),
        (1, GapReason::MissingFile)
    );

    // A missing or unreadable sidecar makes the segment unusable too:
    // video without its actions is not training data.
    std::fs::write(&path, &original).unwrap();
    let sidecar = s.cfg.dir.join(events_file_name(2));
    let events = std::fs::read(&sidecar).unwrap();
    std::fs::write(&sidecar, b"{\"t_hns\":1,\"type\":\"key\"}\nnot json\n").unwrap();
    assert_eq!(
        segment_error(s.export("x", ExportOptions::default())),
        (2, GapReason::MalformedEvents)
    );
    std::fs::remove_file(&sidecar).unwrap();
    assert_eq!(
        segment_error(s.export("x", ExportOptions::default())),
        (2, GapReason::MissingEvents)
    );
    // A trailing gap takes its extent from the journal.
    let m = s.export("tail", gaps_allowed()).unwrap();
    check_export(&s.out("tail"), &m);
    assert_eq!((m.clips.len(), m.gaps.len()), (1, 1));
    assert_eq!(m.gaps[0].start_hns, Some(8 * HNS_PER_SEC));
    assert_eq!(m.gaps[0].duration_hns, Some(2 * HNS_PER_SEC));

    std::fs::write(&sidecar, &events).unwrap();
    let m = s.export("whole", ExportOptions::default()).unwrap();
    check_export(&s.out("whole"), &m);
    assert!(m.complete);

    // With every segment gone there is nothing to export, flag or not.
    for i in 0..3 {
        std::fs::remove_file(s.segment_path(i)).unwrap();
    }
    let err = s.export("none", gaps_allowed()).unwrap_err();
    assert!(matches!(
        err.downcast_ref::<ExportError>(),
        Some(ExportError::NothingToExport(_))
    ));
    assert!(!s.out("none").exists());
}

#[test]
fn export_is_deterministic() {
    let mut s = Session::new(true);
    s.record(0, 300, nominal);
    s.journal.mark_lost(s.id, 1, "test").unwrap();
    let a = s.export("a", gaps_allowed()).unwrap();
    let b = s.export("nested/deeper/b", gaps_allowed()).unwrap();
    assert_eq!(a, b);
    let (ta, tb) = (tree(&s.out("a")), tree(&s.out("nested/deeper/b")));
    assert_eq!(ta.keys().collect::<Vec<_>>(), tb.keys().collect::<Vec<_>>());
    for (path, bytes) in &ta {
        assert!(bytes == &tb[path], "{path} differs between two exports");
    }
    assert!(ta.contains_key("README.md") && ta.contains_key("video/clip_0001.mp4"));
}

#[test]
fn redaction_flags() {
    let mut s = Session::new(false);
    s.record(0, 300, nominal);
    let plain = s.export("plain", ExportOptions::default()).unwrap();
    assert!(!plain.redaction.keys_removed && !plain.redaction.titles_removed);
    let plain_events = check_export(&s.out("plain"), &plain);
    let keys = plain.totals.events_by_type["key"];
    assert!(keys > 0);

    let m = s
        .export(
            "nokeys",
            ExportOptions {
                no_keys: true,
                ..Default::default()
            },
        )
        .unwrap();
    let events = check_export(&s.out("nokeys"), &m);
    assert!(m.redaction.keys_removed && !m.redaction.titles_removed);
    assert!(!m.totals.events_by_type.contains_key("key"));
    assert_eq!(m.totals.events, plain.totals.events - keys);
    let text = std::fs::read_to_string(s.out("nokeys").join(EVENTS_FILE)).unwrap();
    assert!(!text.contains("\"vk\"") && !text.contains("\"scan\""));
    // Everything else is untouched, titles included.
    let kept: Vec<_> = plain_events.iter().filter(|e| e["type"] != "key").collect();
    assert_eq!(kept, events.iter().collect::<Vec<_>>());
    assert!(text.contains(TITLE));

    let m = s
        .export(
            "notitles",
            ExportOptions {
                no_titles: true,
                ..Default::default()
            },
        )
        .unwrap();
    let events = check_export(&s.out("notitles"), &m);
    assert!(!m.redaction.keys_removed && m.redaction.titles_removed);
    assert_eq!(m.totals.events_by_type, plain.totals.events_by_type);
    let focus: Vec<_> = events
        .iter()
        .filter(|e| e["type"] == "focus_change")
        .collect();
    assert_eq!(focus.len(), 2);
    for f in focus {
        assert_eq!(f["title"], "");
        assert_eq!(f["app"], "Resolve.exe");
        assert_eq!(f["pid"], 42);
    }
    for (path, bytes) in tree(&s.out("notitles")) {
        assert!(
            !String::from_utf8_lossy(&bytes).contains(TITLE),
            "{path} still holds a window title"
        );
    }
    // Redaction never touches the video.
    assert_eq!(
        sha256_file(&s.out("plain").join("video/clip_0000.mp4")).unwrap(),
        sha256_file(&s.out("notitles").join("video/clip_0000.mp4")).unwrap()
    );
}

#[test]
fn output_directory_is_never_overwritten() {
    let mut s = Session::new(false);
    s.record(0, 60, nominal);
    // An existing empty directory is fine.
    std::fs::create_dir_all(s.out("empty")).unwrap();
    s.export("empty", ExportOptions::default()).unwrap();
    // The finished export is not empty.
    let before = tree(&s.out("empty"));
    let err = s.export("empty", ExportOptions::default()).unwrap_err();
    assert!(matches!(
        err.downcast_ref::<ExportError>(),
        Some(ExportError::OutputExists(_))
    ));
    assert!(before == tree(&s.out("empty")));
    // Neither is a plain file.
    std::fs::write(s.out("file"), b"keep me").unwrap();
    assert!(s.export("file", ExportOptions::default()).is_err());
    assert_eq!(std::fs::read(s.out("file")).unwrap(), b"keep me");
    // No temporary directories survive, successful or not.
    let names: Vec<_> = std::fs::read_dir(s.tmp.path().join("exports"))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(names.len(), 2, "{names:?}");

    let unknown = export_session(
        &s.journal,
        SessionId::new(),
        &s.out("unknown"),
        &ExportOptions::default(),
    )
    .unwrap_err();
    assert!(matches!(
        unknown.downcast_ref::<ExportError>(),
        Some(ExportError::UnknownSession(_))
    ));
}

#[test]
fn a_segment_still_recording_is_skipped() {
    let mut s = Session::new(false);
    s.record(0, 240, nominal);
    // The recorder has opened segment 2 and written part of it.
    let (path, sidecar) = (s.segment_path(2), s.cfg.dir.join(events_file_name(2)));
    s.journal.begin_segment(s.id, 2, &path, &sidecar).unwrap();
    std::fs::copy(s.segment_path(1), &path).unwrap();
    std::fs::write(&sidecar, b"").unwrap();

    // Not an error even without --include-lost-gaps: nothing was lost.
    let m = s.export("live", ExportOptions::default()).unwrap();
    check_export(&s.out("live"), &m);
    assert_eq!(m.skipped_recording_segments, vec![2]);
    assert!(!m.complete && m.gaps.is_empty());
    assert_eq!(m.clips.len(), 1);
    assert_eq!(m.clips[0].last_segment, 1);
    assert_eq!(m.totals.frames, 240);
}

#[test]
fn uneven_frame_times_get_a_frame_table() {
    let mut s = Session::new(false);
    // Every other frame arrives 5 ms late.
    s.record(0, 300, |n| nominal(n) + (n as i64 % 2) * 50_000);
    let m = s.export("vfr", ExportOptions::default()).unwrap();
    let events = check_export(&s.out("vfr"), &m);
    assert_eq!(m.clips.len(), 1);
    let c = &m.clips[0];
    assert!(!c.cfr);
    assert_eq!(c.frame_duration_ticks, None);
    assert_eq!(
        c.frames_file.as_deref(),
        Some("video/clip_0000.frames.jsonl")
    );
    assert!(m
        .files
        .iter()
        .any(|f| f.path == "video/clip_0000.frames.jsonl"));
    // Movement stamped with a frame's own time still lands on that frame.
    for (k, e) in events
        .iter()
        .filter(|e| e["type"] == "mouse_move")
        .enumerate()
    {
        assert_eq!(e["frame"], 3 * k as u64);
    }
}

#[test]
fn a_pause_in_the_recording_splits_clips_without_a_gap() {
    let mut s = Session::new(false);
    s.record(0, 150, nominal);
    // The recorder is stopped and resumed 100 s later on the same session.
    s.record(3000, 150, nominal);
    // An event from the pause, written late into the resumed segment.
    let sidecar = s.cfg.dir.join(events_file_name(2));
    let mut text = std::fs::read_to_string(&sidecar).unwrap();
    text.push_str("{\"t_hns\":500000000,\"type\":\"input_logging\",\"enabled\":true}\n");
    std::fs::write(&sidecar, text).unwrap();

    let m = s.export("paused", ExportOptions::default()).unwrap();
    let events = check_export(&s.out("paused"), &m);
    assert!(m.complete && m.gaps.is_empty());
    assert_eq!(m.clips.len(), 2);
    assert_eq!(m.clips[1].starts_after, "time_discontinuity");
    assert_eq!(m.clips[1].start_hns, 100 * HNS_PER_SEC);
    assert_eq!(m.clips[1].first_frame, 150);
    assert_eq!(m.totals.duration_hns, 10 * HNS_PER_SEC);
    // The late event was merged into place, and has no frame.
    let paused: Vec<_> = events.iter().filter(|e| e["frame"].is_null()).collect();
    assert_eq!(paused.len(), 1);
    assert_eq!(paused[0]["type"], "input_logging");
    assert_eq!(m.totals.events_without_frame, 1);

    // An event older than what earlier segments already merged cannot be
    // placed in order: the export fails instead of writing unsorted events.
    let mut text = std::fs::read_to_string(&sidecar).unwrap();
    text.push_str("{\"t_hns\":10,\"type\":\"input_logging\",\"enabled\":true}\n");
    std::fs::write(&sidecar, text).unwrap();
    let err = s.export("unsorted", gaps_allowed()).unwrap_err();
    assert!(format!("{err:#}").contains("out of order"), "{err:#}");
    assert!(!s.out("unsorted").exists());
}

#[test]
fn hostile_segments_never_panic() {
    let mut s = Session::new(false);
    s.record(0, 240, nominal);
    let path = s.segment_path(1);
    let original = std::fs::read(&path).unwrap();
    let row = s.journal.segment(s.id, 1).unwrap().unwrap();
    assert_eq!(row.info.unwrap().size_bytes, original.len() as u64);
    // Corrupt every region of the file in turn. Whatever the bytes are,
    // the checksum catches it; the point is that no step before or after
    // the check panics, and that the output is never created.
    for at in (0..original.len()).step_by(original.len() / 40 + 1) {
        let mut bytes = original.clone();
        for b in bytes.iter_mut().skip(at).take(16) {
            *b = 0xff;
        }
        std::fs::write(&path, &bytes).unwrap();
        let r = s.export("hostile", ExportOptions::default());
        assert_eq!(segment_error(r), (1, GapReason::Sha256Mismatch));
        assert!(!s.out("hostile").exists());
    }
}

#[test]
fn sealed_but_unusable_segments_are_refused_or_become_gaps() {
    // Files whose checksum matches the journal but that are not segments
    // this exporter can join: the parser's verdict decides, never a panic.
    type Craft = fn(&[u8], usize) -> Vec<u8>;
    let cases: [(Craft, GapReason); 5] = [
        (
            |_, _| b"not an mp4 at all".to_vec(),
            GapReason::MalformedVideo,
        ),
        (|_, _| Vec::new(), GapReason::MalformedVideo),
        // Torn in the middle of the last fragment.
        (
            |good, _| good[..good.len() - 7].to_vec(),
            GapReason::MalformedVideo,
        ),
        // An init section and nothing else.
        (
            |good, init_len| good[..init_len].to_vec(),
            GapReason::MalformedVideo,
        ),
        // A real segment, but of a time that was already exported.
        (|good, _| good.to_vec(), GapReason::TimeOverlap),
    ];
    for (craft, reason) in cases {
        let mut s = Session::new(false);
        s.record(0, 240, nominal);
        let good = std::fs::read(s.segment_path(0)).unwrap();
        let init_len = fmp4::probe(&s.segment_path(0)).unwrap().init_len as usize;
        let bytes = craft(&good, init_len);
        let (path, sidecar) = (s.segment_path(2), s.cfg.dir.join(events_file_name(2)));
        s.journal.begin_segment(s.id, 2, &path, &sidecar).unwrap();
        std::fs::write(&path, &bytes).unwrap();
        std::fs::write(&sidecar, b"").unwrap();
        s.journal
            .seal_segment(&SegmentInfo {
                session_id: s.id,
                index: 2,
                start_hns: 8 * HNS_PER_SEC,
                duration_hns: HNS_PER_SEC,
                size_bytes: bytes.len() as u64,
                sha256: sha256_file(&path).unwrap(),
                recovered: false,
            })
            .unwrap();
        assert_eq!(
            segment_error(s.export("strict", ExportOptions::default())),
            (2, reason)
        );
        assert!(!s.out("strict").exists());
        let m = s.export("gaps", gaps_allowed()).unwrap();
        check_export(&s.out("gaps"), &m);
        assert_eq!((m.clips.len(), m.gaps.len()), (1, 1));
        assert_eq!(m.gaps[0].segments[0].reason, reason);
        assert_eq!(m.gaps[0].start_hns, Some(8 * HNS_PER_SEC));
        assert_eq!(m.gaps[0].duration_hns, Some(HNS_PER_SEC));
        assert_eq!(m.totals.frames, 240);
    }
}

/// The recipe from the export's README: seeking half a frame before
/// `clip_frame` gives the same picture as counting frames from the start.
#[test]
fn readme_seek_recipe_lands_on_the_event_frame() {
    if !common::have_tool("ffmpeg") {
        eprintln!("note: ffmpeg not on PATH, skipping the seek check");
        return;
    }
    let mut s = Session::new(true);
    s.record(0, 420, nominal);
    s.journal.mark_lost(s.id, 1, "test").unwrap();
    let m = s.export("seek", gaps_allowed()).unwrap();
    let out = s.out("seek");
    let md5 = |clip: &str, before: &[&str], after: &[&str]| {
        let done = std::process::Command::new("ffmpeg")
            .args(["-v", "error"])
            .args(before)
            .arg("-i")
            .arg(out.join(clip))
            .args(after)
            .args(["-an", "-frames:v", "1", "-f", "md5", "-"])
            .output()
            .unwrap();
        assert!(done.status.success() && done.stderr.is_empty(), "{done:?}");
        String::from_utf8(done.stdout).unwrap()
    };
    let events = read_events(&out);
    let clicks: Vec<_> = events
        .iter()
        .filter(|e| e["type"] == "mouse_button")
        .collect();
    assert!(clicks.iter().any(|e| e["clip"] == 1));
    for e in clicks {
        let clip = &m.clips[e["clip"].as_u64().unwrap() as usize];
        let clip_frame = e["clip_frame"].as_u64().unwrap();
        let step = clip.frame_duration_ticks.unwrap() as f64 / 90_000.0;
        let seek = format!("{:.6}", ((clip_frame as f64 - 0.5) * step).max(0.0));
        let by_time = md5(&clip.file, &["-ss", &seek], &[]);
        let select = format!("select=eq(n\\,{clip_frame})");
        let by_index = md5(&clip.file, &[], &["-vf", &select]);
        assert!(by_time.starts_with("MD5=") && by_time == by_index, "{e}");
    }
}

#[test]
fn cli_export() {
    let mut s = Session::new(true);
    s.record(0, 300, nominal);
    let out = s.out("cli");
    let run = |extra: &[&str], out: &Path| {
        std::process::Command::new(env!("CARGO_BIN_EXE_segcap-sim"))
            .args(["export", "--data-dir"])
            .arg(s.tmp.path())
            .args(["--session", &s.id.to_string(), "--out"])
            .arg(out)
            .args(extra)
            .output()
            .unwrap()
    };
    let done = run(&["--no-keys", "--no-titles"], &out);
    assert!(
        done.status.success(),
        "{}",
        String::from_utf8_lossy(&done.stderr)
    );
    let summary: Value = serde_json::from_slice(&done.stdout).unwrap();
    assert_eq!(summary["complete"], true);
    assert_eq!(summary["frames"], 300);
    let m: Manifest =
        serde_json::from_slice(&std::fs::read(out.join(MANIFEST_FILE)).unwrap()).unwrap();
    check_export(&out, &m);
    assert!(m.redaction.keys_removed && m.redaction.titles_removed);

    // Same options through the library give the same bytes.
    let opts = ExportOptions {
        no_keys: true,
        no_titles: true,
        ..Default::default()
    };
    s.export("lib", opts).unwrap();
    assert!(tree(&out) == tree(&s.out("lib")));

    // Failures are loud: non-zero exit, a message naming the segment.
    s.journal.mark_lost(s.id, 1, "test").unwrap();
    let failed = run(&[], &s.out("cli2"));
    assert!(!failed.status.success());
    let stderr = String::from_utf8_lossy(&failed.stderr);
    assert!(
        stderr.contains("segment 1") && stderr.contains("--include-lost-gaps"),
        "{stderr}"
    );
    assert!(!s.out("cli2").exists());
    let ok = run(&["--include-lost-gaps"], &s.out("cli2"));
    assert!(ok.status.success());
    let summary: Value = serde_json::from_slice(&ok.stdout).unwrap();
    assert_eq!(
        (summary["clips"].as_u64(), summary["gaps"].as_u64()),
        (Some(2), Some(1))
    );
}
