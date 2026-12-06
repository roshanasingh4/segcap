//! Dataset export end to end: synthetic sessions recorded through the real
//! segmenter and journal, exported, and checked against the journal, the
//! manifest's own frame mapping and (when available) ffprobe.

mod common;

use segcap_core::export::{
    export_session, export_session_with_stats, ExportError, ExportOptions, GapReason, Manifest,
    ACTIONS_FILE, CARD_FILE, EPISODES_FILE, EVENTS_FILE, FRAMES_INDEX_FILE, MANIFEST_FILE,
    MAX_EVENT_HNS, MAX_TRAILING_EVENT_HNS, MIN_EVENT_HNS, SCHEMA_VERSION, SEGMENTS_FILE,
    STEPS_FILE,
};
use segcap_core::fmp4;
use segcap_core::fsutil::sha256_file;
use segcap_core::journal::{Journal, JOURNAL_FILE_NAME};
use segcap_core::media::TrackKind;
use segcap_core::model::{
    events_file_name, segment_file_name, AudioEndpointState, DisplayGeometry, Hns, InputEvent,
    InputEventKind, Modifiers, MonitorDesc, MouseButton, PixelRect, SegmentInfo, SessionId,
    SessionMeta, VideoCodec, HNS_PER_SEC,
};
use segcap_core::segmenter::{Segmenter, SegmenterConfig};
use segcap_core::sim::SimInput;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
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
                        injected: false,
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
                        injected: false,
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
                        rect: None,
                        monitor_id: None,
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

    /// Replace the event sidecar of segment `index` (the journal does not
    /// checksum sidecars, so this is what a tampered one looks like).
    fn write_sidecar(&self, index: u32, lines: &[String]) {
        let mut text = lines.join("\n");
        text.push('\n');
        std::fs::write(self.cfg.dir.join(events_file_name(index)), text).unwrap();
    }
}

fn move_at(t_hns: Hns) -> String {
    format!("{{\"t_hns\":{t_hns},\"type\":\"mouse_move\",\"x\":1,\"y\":2}}")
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

fn read_jsonl(out: &Path, file: &str) -> Vec<Value> {
    std::fs::read_to_string(out.join(file))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn read_events(out: &Path) -> Vec<Value> {
    read_jsonl(out, EVENTS_FILE)
}

/// The `type` of every line.
fn types(lines: &[Value]) -> Vec<&str> {
    lines.iter().map(|l| l["type"].as_str().unwrap()).collect()
}

/// A scripted input stream: events by time, written into the sidecar of
/// the 4 s segment that covers them.
#[derive(Default)]
struct Script {
    events: Vec<InputEvent>,
    mods: Modifiers,
}

const VK_CTRL: u32 = 0xA2;
const VK_SHIFT: u32 = 0xA0;
const VK_ENTER: u32 = 0x0D;
const MS: Hns = 10_000;

impl Script {
    fn push(&mut self, t_hns: Hns, kind: InputEventKind) -> &mut Self {
        self.events.push(InputEvent { t_hns, kind });
        self
    }

    fn focus(&mut self, t: Hns, app: &str) -> &mut Self {
        self.push(
            t,
            InputEventKind::FocusChange {
                app: app.into(),
                title: TITLE.into(),
                pid: 7,
                rect: None,
                monitor_id: None,
            },
        )
    }

    fn mv(&mut self, t: Hns, x: i32, y: i32) -> &mut Self {
        self.push(t, InputEventKind::MouseMove { x, y })
    }

    fn button(&mut self, t: Hns, button: MouseButton, down: bool, x: i32, y: i32) -> &mut Self {
        self.push(
            t,
            InputEventKind::MouseButton {
                x,
                y,
                button,
                down,
                injected: false,
            },
        )
    }

    fn click(&mut self, t: Hns, x: i32, y: i32) -> &mut Self {
        self.button(t, MouseButton::Left, true, x, y).button(
            t + 80 * MS,
            MouseButton::Left,
            false,
            x,
            y,
        )
    }

    fn wheel(&mut self, t: Hns, delta: i32) -> &mut Self {
        self.push(
            t,
            InputEventKind::MouseWheel {
                x: 640,
                y: 360,
                delta,
                horizontal: false,
                injected: false,
            },
        )
    }

    /// A key transition, with the modifier flags the recorder would
    /// report: the state after the event.
    fn key(&mut self, t: Hns, vk: u32, down: bool) -> &mut Self {
        match vk {
            VK_CTRL => self.mods.ctrl = down,
            VK_SHIFT => self.mods.shift = down,
            _ => {}
        }
        let modifiers = self.mods;
        self.push(
            t,
            InputEventKind::Key {
                vk,
                scan: 30,
                down,
                modifiers,
                injected: false,
            },
        )
    }

    fn tap(&mut self, t: Hns, vk: u32) -> &mut Self {
        self.key(t, vk, true).key(t + 50 * MS, vk, false)
    }

    fn text(&mut self, t: Hns, text: &str) -> &mut Self {
        for (n, c) in text.chars().enumerate() {
            self.tap(t + n as i64 * 100 * MS, c.to_ascii_uppercase() as u32);
        }
        self
    }

    fn logging(&mut self, t: Hns, enabled: bool) -> &mut Self {
        self.push(t, InputEventKind::InputLogging { enabled })
    }

    /// Replace the sidecars of segments `0..segments` with this script.
    fn install(&self, s: &Session, segments: u32) {
        let mut events = self.events.clone();
        events.sort_by_key(|e| e.t_hns);
        for index in 0..segments {
            let lines: Vec<String> = events
                .iter()
                .filter(|e| {
                    let at = (e.t_hns / (4 * HNS_PER_SEC)).clamp(0, i64::from(segments) - 1);
                    at == i64::from(index)
                })
                .map(|e| serde_json::to_string(e).unwrap())
                .collect();
            s.write_sidecar(index, &lines);
        }
    }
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
    assert_eq!(m.schema_version, SCHEMA_VERSION);
    assert_eq!(m.schema_version, 5);

    // `files` lists everything but the manifest and the optional
    // keyframes, with true sizes and hashes.
    let listed: Vec<&str> = m.files.iter().map(|f| f.path.as_str()).collect();
    let present: Vec<&str> = files
        .keys()
        .map(String::as_str)
        .filter(|p| *p != MANIFEST_FILE && !p.starts_with("frames/"))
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
    for (i, e) in events.iter().enumerate() {
        assert_eq!(e["i"], i as u64);
    }
    check_actions(out, m, &events, &frame_tables);
    check_episodes(out, m);
    check_steps(out, m);
    check_provenance(out, m);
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
                let table = frame_tables[c.index as usize].as_ref();
                let clip_frame = match c.frame_duration_ticks {
                    Some(d) => ((tick - c.start_ticks) / d).min(c.frame_count - 1),
                    None => table.unwrap().partition_point(|&p| p <= tick) as u64 - 1,
                };
                assert!(clip_frame < c.frame_count);
                // The documented derivation of the strictly-before frame.
                let pts = match c.frame_duration_ticks {
                    Some(d) => c.start_ticks + clip_frame * d,
                    None => table.unwrap()[clip_frame as usize],
                };
                let before = if pts < tick {
                    Some(clip_frame)
                } else {
                    clip_frame.checked_sub(1)
                };
                (c, clip_frame, before)
            });
        match expected {
            Some((c, clip_frame, before)) => {
                assert_eq!(e["clip"], c.index, "{e}");
                assert_eq!(e["clip_frame"], clip_frame, "{e}");
                assert_eq!(e["frame"], c.first_frame + clip_frame, "{e}");
                match before {
                    Some(k) => assert_eq!(e["frame_before"], c.first_frame + k, "{e}"),
                    None => assert!(e["frame_before"].is_null(), "{e}"),
                }
                assert!(c.first_frame + clip_frame < m.totals.frames);
            }
            None => {
                without_frame += 1;
                for field in ["clip", "clip_frame", "frame", "frame_before"] {
                    assert!(e[field].is_null(), "{e}");
                }
            }
        }
    }
    assert_eq!(m.totals.events_by_type, by_type);
    assert_eq!(m.totals.events_without_frame, without_frame);
    events
}

/// Start time, in ticks, of session frame `frame`.
fn pts_of(m: &Manifest, tables: &[Option<Vec<u64>>], frame: u64) -> (u32, u64) {
    let c = m
        .clips
        .iter()
        .find(|c| c.first_frame <= frame && frame < c.first_frame + c.frame_count)
        .unwrap_or_else(|| panic!("frame {frame} is in no clip"));
    let k = frame - c.first_frame;
    let pts = match c.frame_duration_ticks {
        Some(d) => c.start_ticks + k * d,
        None => tables[c.index as usize].as_ref().unwrap()[k as usize],
    };
    (c.index, pts)
}

/// What holds for the actions of every export.
fn check_actions(out: &Path, m: &Manifest, events: &[Value], tables: &[Option<Vec<u64>>]) {
    let actions = read_jsonl(out, ACTIONS_FILE);
    assert_eq!(m.totals.actions, actions.len() as u64);
    let mut by_type: BTreeMap<String, u64> = BTreeMap::new();
    let mut prev_first = None;
    for (n, a) in actions.iter().enumerate() {
        assert_eq!(a["a"], n as u64);
        *by_type
            .entry(a["type"].as_str().unwrap().to_string())
            .or_insert(0) += 1;
        // The raw events it points at exist, and bound it in time.
        let first = &events[a["events"][0].as_u64().unwrap() as usize];
        let last = &events[a["events"][1].as_u64().unwrap() as usize];
        assert!(first["i"].as_u64() <= last["i"].as_u64(), "{a}");
        assert!(
            prev_first < first["i"].as_u64(),
            "actions out of order at {a}"
        );
        prev_first = first["i"].as_u64();
        assert_eq!(a["t_hns"], first["t_hns"], "{a}");
        assert_eq!(a["t_end_hns"], last["t_hns"], "{a}");
        assert_eq!(a["clip"], first["clip"], "{a}");
        // The pre-action frame is the first event's, and it started
        // strictly before the action did.
        assert_eq!(a["frame_before"], first["frame_before"], "{a}");
        if let Some(before) = a["frame_before"].as_u64() {
            let (clip, pts) = pts_of(m, tables, before);
            assert_eq!(a["clip"], clip, "{a}");
            assert!((pts as i64) < tick_of(a["t_hns"].as_i64().unwrap()), "{a}");
        }
        // The post-action frame starts at least the settle time after
        // the action ended, and is the first that does.
        if let Some(after) = a["frame_after"].as_u64() {
            let settle = m.derivation.action_thresholds.post_action_settle_hns;
            let due = tick_of(a["t_end_hns"].as_i64().unwrap() + settle);
            let (clip, pts) = pts_of(m, tables, after);
            assert_eq!(last["clip"], clip, "{a}");
            assert!(pts as i64 >= due, "{a}");
            if after > m.clips[clip as usize].first_frame {
                assert!((pts_of(m, tables, after - 1).1 as i64) < due, "{a}");
            }
        }
        if m.redaction.keys_removed {
            assert!(a["modifiers"].is_null(), "{a}");
            let kind = a["type"].as_str().unwrap();
            assert!(
                !["hotkey", "key_press", "typing", "type"].contains(&kind),
                "{a}"
            );
        }
        if !m.derivation.reconstruct_text {
            assert!(a.get("text").is_none() && a["type"] != "type", "{a}");
        }
    }
    assert_eq!(m.totals.actions_by_type, by_type);
}

/// What holds for the episodes of every export: they partition the video
/// timeline, clip by clip, and account for every action.
fn check_episodes(out: &Path, m: &Manifest) {
    let episodes = read_jsonl(out, EPISODES_FILE);
    assert_eq!(m.totals.episodes, episodes.len() as u64);
    let mut by_kind: BTreeMap<String, u64> = BTreeMap::new();
    let mut t = m.clips[0].start_hns;
    let mut clip = 0usize;
    for (n, e) in episodes.iter().enumerate() {
        assert_eq!(e["episode"], n as u64);
        let kind = e["kind"].as_str().unwrap();
        *by_kind.entry(kind.to_string()).or_insert(0) += 1;
        let (start, end) = (
            e["t_start_hns"].as_i64().unwrap(),
            e["t_end_hns"].as_i64().unwrap(),
        );
        assert_eq!(start, t, "episodes do not join at {e}");
        assert_eq!(e["duration_hns"], end - start);
        assert!(end >= start);
        t = end;
        if kind == "gap" {
            // Exactly the stretch between two clips.
            let c = &m.clips[clip];
            assert_eq!(start, c.start_hns + c.duration_hns, "{e}");
            assert_eq!(end, m.clips[clip + 1].start_hns, "{e}");
            assert!(e["clip"].is_null() && e["first_frame"].is_null(), "{e}");
            assert_eq!(e["quality"], 0.0);
            clip += 1;
            continue;
        }
        if e["clip"] != clip as u64 {
            // Clips that touch (an init change) have no gap span between.
            clip += 1;
            assert_eq!(start, m.clips[clip].start_hns, "{e}");
        }
        let c = &m.clips[clip];
        assert_eq!(e["clip"], c.index, "{e}");
        assert!(
            start >= c.start_hns && end <= c.start_hns + c.duration_hns,
            "{e}"
        );
        let (first, last) = (
            e["first_frame"].as_u64().unwrap(),
            e["last_frame"].as_u64().unwrap(),
        );
        assert!(c.first_frame <= first && first <= last, "{e}");
        assert!(last < c.first_frame + c.frame_count, "{e}");
        let quality = e["quality"].as_f64().unwrap();
        assert!((0.0..=1.0).contains(&quality), "{e}");
        assert!(quality == 0.0 || kind == "active" || kind == "away", "{e}");
        let by_type = e["actions_by_type"].as_object().unwrap();
        assert_eq!(
            e["actions"].as_u64().unwrap(),
            by_type.values().map(|v| v.as_u64().unwrap()).sum::<u64>()
        );
    }
    assert_eq!(clip, m.clips.len() - 1);
    let last = m.clips.last().unwrap();
    assert_eq!(t, last.start_hns + last.duration_hns);
    assert_eq!(m.totals.episodes_by_kind, by_kind);
    assert_eq!(
        episodes
            .iter()
            .map(|e| e["actions"].as_u64().unwrap())
            .sum::<u64>(),
        m.totals.actions
    );
}

/// The segment list matches the clips, and the chain is the documented
/// hash over it. The card is there and names the export.
fn check_provenance(out: &Path, m: &Manifest) {
    let segments = read_jsonl(out, SEGMENTS_FILE);
    assert_eq!(m.provenance.segments as usize, segments.len());
    assert_eq!(m.totals.segments_exported as usize, segments.len());
    let mut chain = [0u8; 32];
    let mut bytes = 0u64;
    for seg in &segments {
        let index = seg["index"].as_u64().unwrap() as u32;
        let clip = &m.clips[seg["clip"].as_u64().unwrap() as usize];
        assert!(
            clip.first_segment <= index && index <= clip.last_segment,
            "{seg}"
        );
        bytes += seg["bytes"].as_u64().unwrap();
        let mut h = Sha256::new();
        h.update(chain);
        h.update(index.to_be_bytes());
        h.update(hex::decode(seg["sha256"].as_str().unwrap()).unwrap());
        chain = h.finalize().into();
    }
    assert_eq!(m.provenance.segment_chain_sha256, hex::encode(chain));
    assert_eq!(m.totals.source_bytes, bytes);
    assert!(segments
        .windows(2)
        .all(|w| w[0]["index"].as_u64() < w[1]["index"].as_u64()));

    let card = std::fs::read_to_string(out.join(CARD_FILE)).unwrap();
    for needle in [
        m.session.session_id.to_string(),
        m.provenance.segment_chain_sha256.clone(),
        format!("schema version {}", m.schema_version),
        format!("clips: {}; frames: {} |", m.totals.clips, m.totals.frames),
        format!("| Steps | {} rows |", m.totals.steps),
        "## Known limitations".to_string(),
    ] {
        assert!(card.contains(&needle), "the card lacks {needle:?}");
    }
    assert!(!card.contains('\u{2014}') && !card.contains('\u{2013}'));
}

#[test]
fn dataset_card_and_provenance() {
    let s = scripted_session();
    let m = s.export("plain", ExportOptions::default()).unwrap();
    let out = s.out("plain");
    check_export(&out, &m);
    // The chain is over the checksums the recorder journaled.
    let journaled = s.journal.segments(s.id).unwrap();
    let listed = read_jsonl(&out, SEGMENTS_FILE);
    assert_eq!(listed.len(), 3);
    for (row, line) in journaled.iter().zip(&listed) {
        let info = row.info.as_ref().unwrap();
        assert_eq!(line["index"], row.index);
        assert_eq!(line["sha256"], info.sha256.as_str());
        assert_eq!(line["bytes"], info.size_bytes);
        assert_eq!(line["start_hns"], info.start_hns);
        assert_eq!(line["duration_hns"], info.duration_hns);
        assert_eq!(line["clip"], 0);
    }
    // Nobody said who recorded this or under which terms: null, not a guess.
    let p = &m.provenance;
    assert_eq!(
        (&p.contributor_id, &p.consent_version, &p.content_license),
        (&None, &None, &None)
    );
    let raw: Value =
        serde_json::from_slice(&std::fs::read(out.join(MANIFEST_FILE)).unwrap()).unwrap();
    assert!(raw["provenance"]["contributor_id"].is_null());
    let card = std::fs::read_to_string(out.join(CARD_FILE)).unwrap();
    assert!(card.contains("| `contributor_id` | null (not supplied) |"));
    assert!(card.contains("| Actions | 9: `click` 2, `double_click` 1, `drag` 1,"));
    assert!(card.contains("| Video | 0.0033 hours (12.0000000 s); clips: 1; frames: 360 |"));
    assert!(card.contains("| Primary application | `editor.exe` |"));
    assert!(card.contains("| Key events removed (`--no-keys`) | no |"));
    for limitation in [
        "One monitor",
        "cursor may or may not be in the pixels",
        "virtual-desktop physical pixels",
        "keyboard layout, which is not recorded",
        "Idle means no input",
    ] {
        assert!(card.contains(limitation), "the card lacks {limitation:?}");
    }
    assert!(!card.contains(TITLE));

    let labelled = ExportOptions {
        no_keys: true,
        contributor_id: Some("c-0042".into()),
        consent_version: Some("2026-11 | v3".into()),
        content_license: Some("CC-BY-4.0".into()),
        ..Default::default()
    };
    let m = s.export("labelled", labelled.clone()).unwrap();
    check_export(&s.out("labelled"), &m);
    assert_eq!(m.provenance.contributor_id.as_deref(), Some("c-0042"));
    assert_eq!(m.provenance.content_license.as_deref(), Some("CC-BY-4.0"));
    let card = std::fs::read_to_string(s.out("labelled").join(CARD_FILE)).unwrap();
    assert!(card.contains("| `contributor_id` | `c-0042` |"));
    // A pipe would break the table; it is replaced in the card only.
    assert!(card.contains("| `consent_version` | `2026-11 / v3` |"));
    assert_eq!(
        m.provenance.consent_version.as_deref(),
        Some("2026-11 | v3")
    );
    assert!(card.contains("| Key events removed (`--no-keys`) | yes |"));
    // Labels change the card and the manifest and nothing else.
    let unlabelled = ExportOptions {
        contributor_id: None,
        consent_version: None,
        content_license: None,
        ..labelled
    };
    let other = s.export("unlabelled", unlabelled).unwrap();
    let differing: Vec<_> = m
        .files
        .iter()
        .zip(&other.files)
        .filter(|(a, b)| a != b)
        .map(|(a, _)| a.path.as_str())
        .collect();
    assert_eq!(differing, [CARD_FILE]);
    for bad in ["two\nlines", "", &"x".repeat(201)] {
        let opts = ExportOptions {
            contributor_id: Some(bad.to_string()),
            ..Default::default()
        };
        assert!(s.export("bad", opts).is_err());
        assert!(!s.out("bad").exists());
    }
}

/// The rows of the steps table, each as column name to value.
fn read_steps(out: &Path) -> Vec<BTreeMap<String, Value>> {
    use parquet::file::reader::{FileReader, SerializedFileReader};
    use parquet::record::Field;
    let file = std::fs::File::open(out.join(STEPS_FILE)).unwrap();
    let reader = SerializedFileReader::new(file).unwrap();
    reader
        .get_row_iter(None)
        .unwrap()
        .map(|row| {
            row.unwrap()
                .get_column_iter()
                .map(|(name, field)| {
                    let value = match field {
                        Field::Null => Value::Null,
                        Field::Int(v) => Value::from(*v),
                        Field::Long(v) => Value::from(*v),
                        Field::Str(v) => Value::from(v.as_str()),
                        other => panic!("unexpected field {other:?} in {name}"),
                    };
                    (name.clone(), value)
                })
                .collect()
        })
        .collect()
}

/// The steps table has one row per action, saying the same as the action
/// and naming the episode the action starts in.
fn check_steps(out: &Path, m: &Manifest) {
    let steps = read_steps(out);
    let actions = read_jsonl(out, ACTIONS_FILE);
    let episodes = read_jsonl(out, EPISODES_FILE);
    assert_eq!(m.totals.steps, steps.len() as u64);
    assert_eq!(steps.len(), actions.len());
    let mut per_episode = vec![0u64; episodes.len()];
    for (step, a) in steps.iter().zip(&actions) {
        assert_eq!(step.len(), 11);
        for (column, field) in [
            ("action", "a"),
            ("type", "type"),
            ("t_hns", "t_hns"),
            ("t_end_hns", "t_end_hns"),
            ("clip", "clip"),
            ("frame_before", "frame_before"),
            ("frame_after", "frame_after"),
            ("app", "app"),
            ("injected", "injected"),
        ] {
            assert_eq!(step[column], a[field], "{column} of {a}");
        }
        // params is the rest of the action, as JSON.
        let params: Value = serde_json::from_str(step["params"].as_str().unwrap()).unwrap();
        let params = params.as_object().unwrap();
        assert!(params.contains_key("modifiers"), "{a}");
        let own: Vec<&String> = a
            .as_object()
            .unwrap()
            .keys()
            .filter(|k| step.get(k.as_str()).is_none() && !["a", "events"].contains(&k.as_str()))
            .collect();
        assert_eq!(params.keys().collect::<Vec<_>>(), own, "{a}");
        for k in own {
            assert_eq!(params[k], a[k], "{a}");
        }
        let e = &episodes[step["episode"].as_u64().unwrap() as usize];
        per_episode[e["episode"].as_u64().unwrap() as usize] += 1;
        if a["clip"].is_u64() {
            assert_eq!(e["clip"], a["clip"], "{a} is not in {e}");
        }
    }
    for (e, n) in episodes.iter().zip(per_episode) {
        assert_eq!(e["actions"], n, "{e}");
    }
}

/// (kind, start, end) of every episode, times in milliseconds.
fn spans(episodes: &[Value]) -> Vec<(&str, i64, i64)> {
    episodes
        .iter()
        .map(|e| {
            (
                e["kind"].as_str().unwrap(),
                e["t_start_hns"].as_i64().unwrap() / MS,
                e["t_end_hns"].as_i64().unwrap() / MS,
            )
        })
        .collect()
}

#[test]
fn episodes_split_at_idle_focus_pauses_and_gaps() {
    let mut s = Session::new(false);
    s.record(0, 480, nominal);
    let sec = HNS_PER_SEC;
    let mut script = Script::default();
    script
        .focus(sec / 5, "editor.exe")
        .click(sec, 10, 10)
        .click(sec + 500 * MS, 300, 10)
        .click(2 * sec, 600, 10)
        // Nothing for four seconds, then more work ...
        .click(6 * sec, 10, 10)
        .click(6 * sec + 500 * MS, 300, 10)
        // ... a detour to the browser ...
        .focus(7 * sec, "browser.exe")
        .key(7 * sec + 500 * MS, VK_CTRL, true)
        .tap(7 * sec + 550 * MS, 0x54)
        .key(7 * sec + 700 * MS, VK_CTRL, false)
        .focus(8 * sec + 500 * MS, "editor.exe")
        .click(9 * sec, 10, 10)
        // ... input logging paused for a second and a half ...
        .logging(10 * sec, false)
        .logging(11 * sec + 500 * MS, true)
        .click(12 * sec, 10, 10);
    script.install(&s, 4);
    let opts = ExportOptions {
        idle_gap_hns: 3 * sec,
        ..Default::default()
    };
    let m = s.export("whole", opts.clone()).unwrap();
    check_export(&s.out("whole"), &m);
    let episodes = read_jsonl(&s.out("whole"), EPISODES_FILE);
    assert_eq!(
        spans(&episodes),
        [
            ("active", 0, 2080),
            ("idle", 2080, 6000),
            ("active", 6000, 7000),
            ("away", 7000, 8500),
            ("active", 8500, 10000),
            ("input_paused", 10000, 11500),
            ("active", 11500, 12080),
            ("idle", 12080, 16000),
        ]
    );
    assert_eq!(m.derivation.primary_app.as_deref(), Some("editor.exe"));
    assert_eq!(m.derivation.episode_thresholds.idle_gap_hns, 3 * sec);
    assert_eq!(m.totals.episodes, 8);
    // The table says which episode each action is in.
    let steps = read_steps(&s.out("whole"));
    let rows: Vec<_> = steps
        .iter()
        .map(|r| (r["episode"].as_u64().unwrap(), r["type"].as_str().unwrap()))
        .collect();
    assert_eq!(
        rows,
        [
            (0, "click"),
            (0, "click"),
            (0, "click"),
            (2, "click"),
            (2, "click"),
            (3, "hotkey"),
            (4, "click"),
            (6, "click"),
        ]
    );
    assert_eq!(steps[5]["app"], "browser.exe");
    assert_eq!(
        steps[5]["params"],
        r#"{"key":"t","keys":["ctrl","t"],"modifiers":["ctrl"],"scan":30,"vk":84}"#
    );
    assert_eq!(steps[0]["frame_before"], 29);
    assert!(m.files.iter().any(|f| f.path == STEPS_FILE));
    assert!(m.derivation.steps_schema.contains("REQUIRED INT64 episode"));
    assert_eq!(m.totals.episodes_by_kind["active"], 4);
    assert!(m.files.iter().any(|f| f.path == EPISODES_FILE));
    let first = &episodes[0];
    assert_eq!(first["actions_by_type"], serde_json::json!({"click": 3}));
    assert_eq!(
        (first["clip"].as_u64(), first["first_frame"].as_u64()),
        (Some(0), Some(0))
    );
    // 2.08 s is in frame 62 (2.0667 s to 2.1 s).
    assert_eq!(first["last_frame"], 62);
    assert_eq!(episodes[1]["first_frame"], 62);
    assert_eq!(episodes[1]["last_frame"], 179);
    // Focus was unknown for the first 0.2 s of 2.08 s.
    assert_eq!(first["app_share"]["editor.exe"], 0.9038);
    assert_eq!(first["app_share"]["(unknown)"], 0.0962);
    assert_eq!(
        episodes[3]["actions_by_type"],
        serde_json::json!({"hotkey": 1})
    );
    assert_eq!(
        episodes[3]["app_share"],
        serde_json::json!({"browser.exe": 1.0})
    );
    let flags = |e: &Value| (e["touches_gap"] == true, e["touches_input_paused"] == true);
    assert_eq!(flags(&episodes[4]), (false, true));
    assert_eq!(flags(&episodes[6]), (false, true));
    assert_eq!(flags(&episodes[0]), (false, false));
    assert_eq!(episodes[5]["actions"], 0);
    // Idle is a label, not a deletion: the stretch is all there.
    assert_eq!(episodes[1]["quality"], 0.0);
    assert!(episodes[0]["quality"].as_f64().unwrap() > 0.0);

    // The default threshold of 30 s sees no idle time in 16 s.
    let m = s.export("default", ExportOptions::default()).unwrap();
    check_export(&s.out("default"), &m);
    assert!(!m.totals.episodes_by_kind.contains_key("idle"));
    assert_eq!(m.derivation.episode_thresholds.idle_gap_hns, 30 * sec);
    let too_short = ExportOptions {
        idle_gap_hns: sec / 2,
        ..Default::default()
    };
    assert!(s.export("short", too_short).is_err());

    // With the third segment (8 s to 12 s) lost, the hole is a span of
    // its own and the episodes on both sides say that they touch it.
    s.journal.mark_lost(s.id, 2, "test").unwrap();
    let m = s
        .export(
            "holed",
            ExportOptions {
                include_lost_gaps: true,
                ..opts.clone()
            },
        )
        .unwrap();
    check_export(&s.out("holed"), &m);
    let episodes = read_jsonl(&s.out("holed"), EPISODES_FILE);
    assert_eq!(
        spans(&episodes),
        [
            ("active", 0, 2080),
            ("idle", 2080, 6000),
            ("active", 6000, 7000),
            ("away", 7000, 8000),
            ("gap", 8000, 12000),
            ("active", 12000, 12080),
            ("idle", 12080, 16000),
        ]
    );
    assert_eq!(episodes[4]["reason"], "gap");
    assert_eq!(flags(&episodes[3]), (true, false));
    assert_eq!(flags(&episodes[5]), (true, false));
    assert_eq!(flags(&episodes[2]), (false, false));
    assert_eq!(
        (
            episodes[5]["clip"].as_u64(),
            episodes[5]["first_frame"].as_u64()
        ),
        (Some(1), Some(240))
    );
    // Same input, same bytes.
    let again = ExportOptions {
        include_lost_gaps: true,
        ..opts
    };
    s.export("again", again).unwrap();
    assert!(tree(&s.out("holed")) == tree(&s.out("again")));
}

/// Three segments of video (12 s) with one of every kind of action.
fn scripted_session() -> Session {
    let mut s = Session::new(false);
    s.record(0, 360, nominal);
    let sec = HNS_PER_SEC;
    let mut script = Script::default();
    script
        .focus(sec / 2, "editor.exe")
        .click(sec, 100, 100)
        // Two clicks 200 ms apart on the same spot.
        .click(sec + 500 * MS, 200, 200)
        .click(sec + 700 * MS, 201, 200)
        .key(2 * sec, VK_CTRL, true)
        .tap(2 * sec + 50 * MS, 0x53)
        .key(2 * sec + 150 * MS, VK_CTRL, false)
        .text(2 * sec + 500 * MS, "hello")
        // A drag that starts in segment 0 and ends in segment 1.
        .button(3 * sec + 800 * MS, MouseButton::Left, true, 300, 300)
        .mv(3 * sec + 900 * MS, 350, 300)
        .mv(4 * sec + 100 * MS, 420, 310)
        .mv(4 * sec + 200 * MS, 480, 300)
        .button(4 * sec + 300 * MS, MouseButton::Left, false, 500, 300)
        .wheel(5 * sec, -120)
        .wheel(5 * sec + 100 * MS, -120)
        .tap(6 * sec, VK_ENTER)
        .button(7 * sec, MouseButton::Right, true, 50, 60)
        .button(7 * sec + 60 * MS, MouseButton::Right, false, 50, 60)
        .click(9 * sec, 640, 360);
    script.install(&s, 3);
    s
}

#[test]
fn actions_are_reduced_from_the_events() {
    let s = scripted_session();
    let m = s.export("plain", ExportOptions::default()).unwrap();
    let out = s.out("plain");
    let events = check_export(&out, &m);
    let actions = read_jsonl(&out, ACTIONS_FILE);
    assert_eq!(
        types(&actions),
        [
            "click",
            "double_click",
            "hotkey",
            "typing",
            "drag",
            "scroll",
            "key_press",
            "right_click",
            "click"
        ]
    );
    assert!(m.files.iter().any(|f| f.path == ACTIONS_FILE));
    assert_eq!(m.totals.actions, 9);
    assert_eq!(m.totals.actions_by_type["click"], 2);
    assert!(!m.derivation.reconstruct_text);
    assert_eq!(
        m.derivation.action_thresholds.double_click_interval_hns,
        500 * MS
    );
    assert_eq!(m.derivation.action_thresholds.drag_path_tolerance_px, 0);
    assert!(actions.iter().all(|a| a["app"] == "editor.exe"));
    assert!(actions.iter().all(|a| a.get("interrupted").is_none()));

    // The click at exactly 1 s falls on frame 30's own tick: the frame
    // to look at before it is 29, the one after it has settled is frame
    // 48 (the first at or after 1.08 s + 0.5 s).
    let click = &actions[0];
    assert_eq!(
        (click["x"].as_i64(), click["y"].as_i64()),
        (Some(100), Some(100))
    );
    assert_eq!(click["frame_before"], 29);
    assert_eq!(click["frame_after"], 48);
    assert_eq!(click["modifiers"], serde_json::json!([]));
    assert_eq!(actions[2]["keys"], serde_json::json!(["ctrl", "s"]));
    assert_eq!(actions[2]["modifiers"], serde_json::json!(["ctrl"]));
    assert_eq!(actions[3]["count"], 5);
    assert_eq!(actions[5]["delta"], -240);
    assert_eq!(actions[6]["key"], "enter");

    // The drag crossed from one segment's event file into the next and is
    // still one action, with its whole path.
    let drag = &actions[4];
    assert_eq!(
        drag["path"],
        serde_json::json!([
            [38_000_000, 300, 300],
            [39_000_000, 350, 300],
            [41_000_000, 420, 310],
            [42_000_000, 480, 300],
            [43_000_000, 500, 300]
        ])
    );
    let (first, last) = (
        drag["events"][0].as_u64().unwrap(),
        drag["events"][1].as_u64().unwrap(),
    );
    assert_eq!(last - first, 4);
    assert_eq!(events[first as usize]["down"], true);
    assert_eq!(events[last as usize]["down"], false);

    // Typed characters are nowhere in the actions unless asked for.
    let text = std::fs::read_to_string(out.join(ACTIONS_FILE)).unwrap();
    assert!(!text.contains("hello") && !text.contains("\"text\""));
    assert!(!text.contains(TITLE));
    let m = s
        .export(
            "text",
            ExportOptions {
                reconstruct_text: true,
                ..Default::default()
            },
        )
        .unwrap();
    check_export(&s.out("text"), &m);
    assert!(m.derivation.reconstruct_text);
    let typed = read_jsonl(&s.out("text"), ACTIONS_FILE);
    assert_eq!(typed[3]["type"], "type");
    assert_eq!(typed[3]["text"], "hello");
    assert_eq!(m.totals.actions_by_type["type"], 1);
    assert!(!m.totals.actions_by_type.contains_key("typing"));

    // Without key events there are no key-derived actions, and the
    // modifiers of the others are unknown.
    let no_keys = ExportOptions {
        no_keys: true,
        ..Default::default()
    };
    let m = s.export("nokeys", no_keys).unwrap();
    check_export(&s.out("nokeys"), &m);
    let reduced = read_jsonl(&s.out("nokeys"), ACTIONS_FILE);
    assert_eq!(
        types(&reduced),
        [
            "click",
            "double_click",
            "drag",
            "scroll",
            "right_click",
            "click"
        ]
    );
    assert!(reduced.iter().all(|a| a["modifiers"].is_null()));
    let text = std::fs::read_to_string(s.out("nokeys").join(ACTIONS_FILE)).unwrap();
    assert!(!text.contains("\"vk\"") && !text.contains("\"keys\""));
    // Text cannot be reconstructed from keys that are not there.
    let both = ExportOptions {
        no_keys: true,
        reconstruct_text: true,
        ..Default::default()
    };
    let err = s.export("both", both).unwrap_err();
    assert!(err.to_string().contains("--reconstruct-text"), "{err}");
    assert!(!s.out("both").exists());

    // A path tolerance thins the drag and is recorded.
    let m = s
        .export(
            "thin",
            ExportOptions {
                drag_path_tolerance_px: 20,
                ..Default::default()
            },
        )
        .unwrap();
    check_export(&s.out("thin"), &m);
    assert_eq!(m.derivation.action_thresholds.drag_path_tolerance_px, 20);
    let thin = &read_jsonl(&s.out("thin"), ACTIONS_FILE)[4];
    assert_eq!(thin["path"].as_array().unwrap().len(), 2);
    assert_eq!(thin["path_points_recorded"], 5);

    // Same input, same bytes.
    s.export("again", ExportOptions::default()).unwrap();
    assert!(tree(&out) == tree(&s.out("again")));
}

#[test]
fn a_gap_or_a_pause_interrupts_actions() {
    // The middle segment is lost while a drag is under way.
    let s = scripted_session();
    s.journal.mark_lost(s.id, 1, "test").unwrap();
    let m = s.export("gap", gaps_allowed()).unwrap();
    check_export(&s.out("gap"), &m);
    let actions = read_jsonl(&s.out("gap"), ACTIONS_FILE);
    assert_eq!(
        types(&actions),
        ["click", "double_click", "hotkey", "typing", "drag", "click"]
    );
    let drag = &actions[4];
    assert_eq!(drag["interrupted"], "gap");
    // It ends with the last sample before the hole ...
    assert_eq!(drag["t_end_hns"], 39_000_000);
    assert_eq!(drag["path"].as_array().unwrap().len(), 2);
    // ... and the first clip is over before anything could settle.
    assert!(drag["frame_after"].is_null());
    assert_eq!(drag["frame_before"], 113);
    // After the hole the focused application is not known.
    assert_eq!(actions[5]["clip"], 1);
    assert!(actions[5]["app"].is_null());
    assert!(actions[5].get("interrupted").is_none());

    // Input logging is paused with a button down.
    let mut s = Session::new(false);
    s.record(0, 240, nominal);
    let sec = HNS_PER_SEC;
    let mut script = Script::default();
    script
        .button(sec, MouseButton::Left, true, 10, 10)
        .logging(2 * sec, false)
        .logging(5 * sec, true)
        .button(5 * sec + 100 * MS, MouseButton::Left, false, 10, 10)
        .click(6 * sec, 20, 20);
    script.install(&s, 2);
    let m = s.export("paused", ExportOptions::default()).unwrap();
    check_export(&s.out("paused"), &m);
    let actions = read_jsonl(&s.out("paused"), ACTIONS_FILE);
    assert_eq!(types(&actions), ["click", "click"]);
    assert_eq!(actions[0]["interrupted"], "input_paused");
    assert_eq!(actions[0]["t_end_hns"], sec);
    assert!(actions[1].get("interrupted").is_none());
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

    // By default a hole is an error, and nothing is left behind: not the
    // output, not the temporary directory, and not the parent directory
    // that was created for them.
    assert_eq!(
        segment_error(s.export("strict", ExportOptions::default())),
        (1, GapReason::Lost)
    );
    assert!(!s.tmp.path().join("exports").join("strict").exists());
    assert!(!s.tmp.path().join("exports").exists());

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
    // Everything else is untouched, titles included (only the running
    // index closes up).
    let without_index = |e: &Value| {
        let mut e = e.clone();
        e.as_object_mut().unwrap().remove("i");
        e
    };
    let kept: Vec<_> = plain_events
        .iter()
        .filter(|e| e["type"] != "key")
        .map(without_index)
        .collect();
    assert_eq!(kept, events.iter().map(without_index).collect::<Vec<_>>());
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
    // placed in order. Its segment is refused before any of it is written.
    let mut text = std::fs::read_to_string(&sidecar).unwrap();
    text.push_str("{\"t_hns\":10,\"type\":\"input_logging\",\"enabled\":true}\n");
    std::fs::write(&sidecar, text).unwrap();
    assert_eq!(
        segment_error(s.export("unsorted", ExportOptions::default())),
        (2, GapReason::MalformedEvents)
    );
    assert!(!s.out("unsorted").exists());
}

/// (t_hns, frame, frame_before, clip) of an event.
type Placement = (i64, Option<u64>, Option<u64>, Option<u64>);

fn placements(events: &[Value]) -> Vec<Placement> {
    events
        .iter()
        .map(|e| {
            (
                e["t_hns"].as_i64().unwrap(),
                e["frame"].as_u64(),
                e["frame_before"].as_u64(),
                e["clip"].as_u64(),
            )
        })
        .collect()
}

#[test]
fn frame_before_is_strictly_before_and_stays_in_its_clip() {
    let mut s = Session::new(false);
    // Segments 0..=2, then a stop and a resume two seconds later.
    s.record(0, 360, nominal);
    let resumed = |n: u64| nominal(n) + 2 * HNS_PER_SEC;
    s.record(360, 120, resumed);
    s.journal.mark_lost(s.id, 1, "test").unwrap();
    // One video tick is 1000/9 HNS.
    const TICK: Hns = 112;
    s.write_sidecar(
        0,
        &[
            move_at(0),                 // on the very first frame
            move_at(nominal(5)),        // exactly on frame 5
            move_at(nominal(5) + TICK), // one tick into frame 5
            move_at(nominal(6) - TICK), // the last tick of frame 5
            move_at(5 * HNS_PER_SEC),   // inside the lost segment
        ],
    );
    s.write_sidecar(
        2,
        &[
            move_at(nominal(240)),        // first frame after the gap
            move_at(nominal(240) + TICK), // one tick later
            move_at(nominal(241)),
            move_at(nominal(360)), // where the stopped recording ended
        ],
    );
    s.write_sidecar(
        3,
        &[
            move_at(resumed(360)), // first frame of the resumed clip
            move_at(resumed(360) + TICK),
            move_at(resumed(479) + TICK), // the last frame of the session
        ],
    );
    let m = s.export("before", gaps_allowed()).unwrap();
    let events = check_export(&s.out("before"), &m);
    let starts: Vec<_> = m.clips.iter().map(|c| c.starts_after.as_str()).collect();
    assert_eq!(starts, ["session_start", "gap", "time_discontinuity"]);
    let first: Vec<_> = m.clips.iter().map(|c| c.first_frame).collect();
    assert_eq!(first, [0, 120, 240]);
    assert_eq!(
        placements(&events),
        [
            // (t_hns, frame, frame_before, clip)
            (0, Some(0), None, Some(0)),
            (nominal(5), Some(5), Some(4), Some(0)),
            (nominal(5) + TICK, Some(5), Some(5), Some(0)),
            (nominal(6) - TICK, Some(5), Some(5), Some(0)),
            // In the gap there is no frame, and the last frame before the
            // gap is not offered: it is not what the action was done on.
            (5 * HNS_PER_SEC, None, None, None),
            // The first frame of a clip has nothing before it in the clip,
            // whether the clip follows a gap ...
            (nominal(240), Some(120), None, Some(1)),
            (nominal(240) + TICK, Some(120), Some(120), Some(1)),
            (nominal(241), Some(121), Some(120), Some(1)),
            (nominal(360), None, None, None),
            // ... or a stop and resume.
            (resumed(360), Some(240), None, Some(2)),
            (resumed(360) + TICK, Some(240), Some(240), Some(2)),
            (resumed(479) + TICK, Some(359), Some(359), Some(2)),
        ]
    );
    // Where there is one, the frame before is the frame itself or the one
    // preceding it, and it started strictly before the event.
    for (e, c) in events
        .iter()
        .filter_map(|e| Some((e, &m.clips[e["clip"].as_u64()? as usize])))
    {
        let Some(before) = e["frame_before"].as_u64() else {
            continue;
        };
        let frame = e["frame"].as_u64().unwrap();
        assert!(before == frame || before + 1 == frame);
        assert!(before >= c.first_frame);
        let pts = c.start_ticks + (before - c.first_frame) * c.frame_duration_ticks.unwrap();
        assert!((pts as i64) < tick_of(e["t_hns"].as_i64().unwrap()));
    }
}

#[test]
fn events_stamped_far_ahead_cannot_pile_up_in_memory() {
    const PER_SEGMENT: usize = 2000;
    let mut s = Session::new(false);
    s.record(0, 960, nominal);
    let segments = s.journal.segments(s.id).unwrap();
    assert_eq!(segments.len(), 8);
    let end_of = |index: u32| {
        let info = segments[index as usize].info.as_ref().unwrap();
        info.start_hns + info.duration_hns
    };

    // Allowed lateness: every event is stamped just under one segment
    // after its own segment ends. All are exported, in order, and at no
    // point do more than two segments' events wait.
    for index in 0..8 {
        let t = end_of(index) + 39 * HNS_PER_SEC / 10;
        s.write_sidecar(index, &vec![move_at(t); PER_SEGMENT]);
    }
    let (m, stats) =
        export_session_with_stats(&s.journal, s.id, &s.out("late"), &ExportOptions::default())
            .unwrap();
    check_export(&s.out("late"), &m);
    assert!(m.complete);
    assert_eq!(m.totals.events, 8 * PER_SEGMENT as u64);
    assert!(
        stats.peak_held_events <= 2 * PER_SEGMENT,
        "{} events were held at once",
        stats.peak_held_events
    );

    // Beyond that: every sidecar stamps its events an hour ahead, which
    // used to keep all of them in memory until the end. Now each such
    // segment is refused when it is read; only the last one may carry
    // events past its end.
    for index in 0..8 {
        s.write_sidecar(index, &vec![move_at(3600 * HNS_PER_SEC); PER_SEGMENT]);
    }
    assert_eq!(
        segment_error(s.export("strict", ExportOptions::default())),
        (0, GapReason::MalformedEvents)
    );
    let (m, stats) =
        export_session_with_stats(&s.journal, s.id, &s.out("ahead"), &gaps_allowed()).unwrap();
    check_export(&s.out("ahead"), &m);
    assert_eq!((m.clips.len(), m.gaps.len()), (1, 1));
    assert_eq!(m.clips[0].first_segment, 7);
    assert_eq!(m.gaps[0].segments.len(), 7);
    assert!(m.gaps[0]
        .segments
        .iter()
        .all(|g| g.reason == GapReason::MalformedEvents));
    assert_eq!(m.totals.events, PER_SEGMENT as u64);
    assert!(
        stats.peak_held_events <= PER_SEGMENT,
        "{} events were held at once",
        stats.peak_held_events
    );
}

#[test]
fn a_crafted_sidecar_costs_only_its_own_segment() {
    // Too many event types in one sidecar.
    let mut s = Session::new(false);
    s.record(0, 360, nominal);
    let good = read_events(&{
        s.export("good", ExportOptions::default()).unwrap();
        s.out("good")
    })
    .len() as u64;
    let many: Vec<String> = (0..300)
        .map(|k| {
            format!(
                "{{\"t_hns\":{},\"type\":\"t{k}\",\"text\":\"smuggled\"}}",
                4 * HNS_PER_SEC + k
            )
        })
        .collect();
    s.write_sidecar(1, &many);
    assert_eq!(
        segment_error(s.export("strict", ExportOptions::default())),
        (1, GapReason::MalformedEvents)
    );
    assert!(!s.out("strict").exists());
    let m = s.export("types", gaps_allowed()).unwrap();
    check_export(&s.out("types"), &m);
    assert_eq!((m.clips.len(), m.gaps.len()), (2, 1));
    assert_eq!(m.gaps[0].segments[0].reason, GapReason::MalformedEvents);
    assert!(m.totals.events > 0 && m.totals.events < good);
    assert!(m.totals.events_by_type.len() < 10);
    // Up to the limit, unknown types pass through when nothing is redacted ...
    s.write_sidecar(1, &many[..200]);
    let m = s.export("passed", ExportOptions::default()).unwrap();
    check_export(&s.out("passed"), &m);
    assert!(m.complete);
    assert_eq!(m.totals.events_by_type["t7"], 1);
    assert!(!m.redaction.allowlist);
    // ... and are dropped and counted when anything is.
    for (name, no_keys, no_titles) in [("k", true, false), ("t", false, true)] {
        let opts = ExportOptions {
            no_keys,
            no_titles,
            ..Default::default()
        };
        let m = s.export(name, opts).unwrap();
        check_export(&s.out(name), &m);
        assert!(m.complete && m.redaction.allowlist);
        assert_eq!(m.redaction.events_dropped_unknown, 200);
        assert_eq!(m.redaction.fields_dropped_unknown, 0);
        assert!(!m.totals.events_by_type.contains_key("t7"));
        for (path, bytes) in tree(&s.out(name)) {
            assert!(
                !String::from_utf8_lossy(&bytes).contains("smuggled"),
                "{path} still holds text from an unknown event type"
            );
        }
    }

    // An event older than what is already merged.
    let mut s = Session::new(false);
    s.record(0, 360, nominal);
    s.write_sidecar(2, &[move_at(10), move_at(9 * HNS_PER_SEC)]);
    assert_eq!(
        segment_error(s.export("strict", ExportOptions::default())),
        (2, GapReason::MalformedEvents)
    );
    let m = s.export("late", gaps_allowed()).unwrap();
    let events = check_export(&s.out("late"), &m);
    assert_eq!((m.clips.len(), m.gaps.len()), (1, 1));
    assert_eq!(m.clips[0].last_segment, 1);
    assert_eq!(m.gaps[0].segments[0].reason, GapReason::MalformedEvents);
    // Nothing of the refused segment was written, video or events.
    assert_eq!(m.totals.frames, 240);
    assert!(events
        .iter()
        .all(|e| e["t_hns"].as_i64().unwrap() < 8 * HNS_PER_SEC));
}

#[test]
fn redaction_survives_a_crafted_sidecar() {
    let mut s = Session::new(false);
    s.record(0, 240, nominal);
    let t = 4 * HNS_PER_SEC + 1000;
    s.write_sidecar(
        1,
        &[
            format!(
                "{{\"t_hns\":{t},\"type\":\"focus_change\",\"app\":\"Resolve.exe\",\"pid\":4,\
                 \"title\":\"{TITLE}\",\"Title\":\"{TITLE}\",\"window_title\":\"{TITLE}\",\
                 \"extra\":{{\"title\":\"{TITLE}\",\"deep\":[{{\"TITLE\":\"{TITLE}\"}}]}}}}"
            ),
            format!("{{\"t_hns\":{t},\"type\":\"window\",\"caption\":\"{TITLE}\"}}"),
            format!(
                "{{\"t_hns\":{t},\"type\":\"mouse_move\",\"x\":\"{TITLE}\",\"y\":3,\
                 \"vk\":65,\"scan\":30}}"
            ),
        ],
    );
    let m = s
        .export(
            "crafted",
            ExportOptions {
                no_keys: true,
                no_titles: true,
                ..Default::default()
            },
        )
        .unwrap();
    let events = check_export(&s.out("crafted"), &m);
    assert!(m.redaction.keys_removed && m.redaction.titles_removed && m.redaction.allowlist);
    assert_eq!(m.redaction.events_dropped_unknown, 1);
    // Title, window_title and extra; then x, vk and scan.
    assert_eq!(m.redaction.fields_dropped_unknown, 6);
    for (path, bytes) in tree(&s.out("crafted")) {
        let text = String::from_utf8_lossy(&bytes);
        assert!(!text.contains(TITLE), "{path} still holds a window title");
        if path == EVENTS_FILE {
            assert!(!text.contains("\"vk\"") && !text.contains("\"scan\""));
        }
    }
    let crafted: Vec<_> = events.iter().filter(|e| e["t_hns"] == t).collect();
    assert_eq!(crafted.len(), 2);
    assert_eq!(crafted[0]["title"], "");
    assert_eq!(crafted[0]["app"], "Resolve.exe");
    assert_eq!(crafted[1].as_object().unwrap().len(), 9);
    assert_eq!(crafted[1]["y"], 3);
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

/// MD5 of every frame of the video stream of `file`, decoded front to
/// back and converted to RGB: entry `k` is frame `k`, with no seeking and
/// no timestamps involved.
fn frame_md5s(file: &Path) -> Vec<String> {
    let done = std::process::Command::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(file)
        .args(["-map", "0:v:0", "-pix_fmt", "rgb24", "-f", "framemd5", "-"])
        .output()
        .unwrap();
    assert!(done.status.success() && done.stderr.is_empty(), "{done:?}");
    String::from_utf8(done.stdout)
        .unwrap()
        .lines()
        .filter(|line| !line.starts_with('#'))
        .map(|line| line.rsplit(',').next().unwrap().trim().to_string())
        .collect()
}

/// The clicks used by the keyframe tests: some in every 4 s segment of
/// 16 s of video, on and off frame boundaries.
fn clicks_in_every_segment(video_offset: Hns) -> Script {
    let sec = HNS_PER_SEC;
    let mut script = Script::default();
    for t in [
        sec / 2,
        sec + video_offset,
        2 * sec + 300 * MS,
        3 * sec + 900 * MS,
        5 * sec,
        6 * sec + 510 * MS,
        8 * sec + 500 * MS,
        9 * sec + video_offset,
        12 * sec + 700 * MS,
        13 * sec + 900 * MS,
    ] {
        script.button(t, MouseButton::Right, true, 5, 5).button(
            t + 20 * MS,
            MouseButton::Right,
            false,
            5,
            5,
        );
    }
    script
}

/// Audio that starts well before the first video frame of a clip must not
/// move the keyframes: both `--keyframes` and the recipe printed in the
/// export's README give exactly the frame with the index they name.
///
/// A clip only starts with audio when it starts after a hole: the
/// segmenter drops audio from before a recording's first keyframe, so a
/// recording itself starts with video. The cases that are about the lead
/// therefore lose a segment. Losing the first one gives an export whose
/// only clip has the lead; losing the second gives one clip without it
/// and one with it. The cases that lose nothing are the control: the same
/// recording with no lead anywhere.
#[test]
fn keyframes_and_the_readme_recipe_are_exact_when_audio_leads_video() {
    if !common::have_tool("ffmpeg") || !common::have_tool("ffprobe") {
        eprintln!("note: ffmpeg or ffprobe not on PATH, skipping the keyframe check");
        return;
    }
    for (lead_ms, lost) in [
        (70, Some(0u32)),
        (70, Some(1)),
        (70, None),
        (100, Some(0)),
        (100, Some(1)),
        (100, None),
    ] {
        let lead = lead_ms * MS;
        let mut s = Session::new(true);
        // The audio keeps its own times; every video frame is `lead` later.
        s.record(0, 480, |n| nominal(n) + lead);
        clicks_in_every_segment(lead).install(&s, 4);
        let opts = ExportOptions {
            keyframes: true,
            include_lost_gaps: lost.is_some(),
            ..Default::default()
        };
        if let Some(index) = lost {
            s.journal.mark_lost(s.id, index, "test").unwrap();
        }
        let m = s.export("lead", opts).unwrap();
        let out = s.out("lead");
        check_export(&out, &m);
        // The clip that begins the recording, if its segment is there,
        // and the clip after the hole, if there is one.
        let begins_recording = lost != Some(0);
        assert_eq!(m.clips.len(), if lost == Some(1) { 2 } else { 1 });

        // The premise: a clip's file starts with audio, more than half a
        // frame before its first video frame. A clip after a hole starts
        // in the middle of the audio and has that lead; the clip that
        // begins the recording starts with video. Every export that lost
        // a segment has one clip with the lead, and its keyframes are
        // checked below.
        let mut with_lead = 0;
        for c in &m.clips {
            assert!(c.has_audio);
            let probe = std::process::Command::new("ffprobe")
                .args(["-v", "error", "-show_entries", "format=start_time"])
                .args(["-of", "default=nokey=1:noprint_wrappers=1"])
                .arg(out.join(&c.file))
                .output()
                .unwrap();
            let file_start: f64 = String::from_utf8(probe.stdout)
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            let video_start = c.start_ticks as f64 / 90_000.0;
            let leads = video_start - file_start > 0.5 / f64::from(FPS);
            let after_hole = !(begins_recording && c.index == 0);
            assert_eq!(
                leads, after_hole,
                "clip {}: video starts at {video_start}, the file at {file_start}",
                c.index
            );
            with_lead += usize::from(leads);
        }
        assert_eq!(with_lead, usize::from(lost.is_some()));

        let reference: Vec<Vec<String>> = m
            .clips
            .iter()
            .map(|c| frame_md5s(&out.join(&c.file)))
            .collect();
        for (c, frames) in m.clips.iter().zip(&reference) {
            assert_eq!(frames.len() as u64, c.frame_count);
        }
        let readme = std::fs::read_to_string(out.join("README.md")).unwrap();
        let recipe: Vec<&str> = readme
            .lines()
            .filter(|line| line.starts_with("    ffmpeg "))
            .collect();
        assert_eq!(recipe.len(), 1, "{recipe:?}");
        let index = read_jsonl(&out, FRAMES_INDEX_FILE);
        // Ten clicks: four in the first segment, two in each of the others.
        let wanted = match lost {
            Some(0) => 6,
            Some(_) => 8,
            None => 10,
        };
        assert_eq!(index.len(), wanted);
        // The clip whose audio leads is the last one, and it has
        // keyframes to check.
        assert!(index.iter().any(|line| line["clip"] == m.clips.len() - 1));
        for line in &index {
            let clip = line["clip"].as_u64().unwrap() as usize;
            let k = line["clip_frame"].as_u64().unwrap() as usize;
            let frames = &reference[clip];
            // Neighbouring frames differ, so matching frame k is matching
            // no other.
            assert!(k > 0 && frames[k] != frames[k - 1] && frames[k] != frames[k + 1]);
            let png = out.join(line["file"].as_str().unwrap());
            assert_eq!(
                frame_md5s(&png),
                [frames[k].clone()],
                "{line} (audio {lead_ms} ms early, lost segment: {lost:?})"
            );

            // The README's command, as printed, with its three blanks
            // filled in: the clip file, K and the name of the picture.
            let by_recipe = s.tmp.path().join("recipe.png");
            let args: Vec<String> = recipe[0]
                .split_whitespace()
                .skip(1)
                .map(|arg| {
                    arg.trim_matches('"')
                        .replace("video/clip_0000.mp4", &m.clips[clip].file)
                        .replace("K)", &format!("{k})"))
                        .replace("frame.png", by_recipe.to_str().unwrap())
                })
                .collect();
            assert!(args.iter().any(|arg| arg.contains(&format!("{k})"))));
            let done = std::process::Command::new("ffmpeg")
                .args(["-v", "error", "-y"])
                .args(&args)
                .current_dir(&out)
                .output()
                .unwrap();
            assert!(done.status.success(), "{args:?}: {done:?}");
            assert_eq!(frame_md5s(&by_recipe), [frames[k].clone()], "{args:?}");
        }
    }
}

/// A destination whose name looks like an image sequence pattern, and more
/// keyframes than one ffmpeg run decodes.
#[test]
fn keyframes_do_not_depend_on_the_output_path_or_their_number() {
    if !common::have_tool("ffmpeg") {
        eprintln!("note: ffmpeg not on PATH, skipping the keyframe check");
        return;
    }
    let mut s = Session::new(false);
    s.record(0, 360, nominal);
    // A right click on almost every frame for nine seconds.
    let mut script = Script::default();
    for n in 0..250i64 {
        let t = HNS_PER_SEC + n * 350 * MS / 10;
        script.button(t, MouseButton::Right, true, 5, 5).button(
            t + 10 * MS,
            MouseButton::Right,
            false,
            5,
            5,
        );
    }
    script.install(&s, 3);
    let opts = ExportOptions {
        keyframes: true,
        ..Default::default()
    };
    let name = "100%d of %03d%, 5%s";
    let m = s.export(name, opts).unwrap();
    let out = s.out(name);
    check_export(&out, &m);
    let frames = frame_md5s(&out.join(&m.clips[0].file));
    let index = read_jsonl(&out, FRAMES_INDEX_FILE);
    assert_eq!(index.len(), 250);
    let distinct: std::collections::BTreeSet<u64> = index
        .iter()
        .map(|line| line["clip_frame"].as_u64().unwrap())
        .collect();
    assert!(distinct.len() > 200, "{}", distinct.len());
    let actions = read_jsonl(&out, ACTIONS_FILE);
    for (line, a) in index.iter().zip(&actions) {
        assert_eq!(line["action"], a["a"]);
        assert_eq!(line["frame"], a["frame_before"]);
        let k = line["clip_frame"].as_u64().unwrap() as usize;
        let png = out.join(line["file"].as_str().unwrap());
        assert_eq!(frame_md5s(&png), [frames[k].clone()], "{line}");
    }
    // Nothing but the pictures and their index is left in frames/.
    let left: Vec<String> = tree(&out)
        .into_keys()
        .filter(|path| path.starts_with("frames/") && !path.starts_with("frames/action_"))
        .collect();
    assert_eq!(left, ["frames/index.jsonl"]);
    // And nothing was written beside the export.
    let beside: Vec<_> = std::fs::read_dir(out.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(beside, [std::ffi::OsString::from(name)]);
}

/// `keyframes` adds `frames/` and changes nothing else; each PNG is the
/// pre-action frame of its action.
#[test]
fn keyframes_add_a_directory_and_change_nothing_else() {
    if !common::have_tool("ffmpeg") {
        eprintln!("note: ffmpeg not on PATH, skipping the keyframe check");
        return;
    }
    let s = scripted_session();
    s.export("plain", ExportOptions::default()).unwrap();
    let with = ExportOptions {
        keyframes: true,
        ..Default::default()
    };
    let m = s.export("frames", with.clone()).unwrap();
    let out = s.out("frames");
    check_export(&out, &m);

    let mut full = tree(&out);
    let frames: BTreeMap<String, Vec<u8>> = full
        .iter()
        .filter(|(path, _)| path.starts_with("frames/"))
        .map(|(path, bytes)| (path.clone(), bytes.clone()))
        .collect();
    full.retain(|path, _| !path.starts_with("frames/"));
    assert!(full == tree(&s.out("plain")));
    assert!(m.files.iter().all(|f| !f.path.starts_with("frames/")));

    // One PNG per click, drag and hotkey, named by action index.
    let actions = read_jsonl(&out, ACTIONS_FILE);
    let wanted: Vec<&Value> = actions
        .iter()
        .filter(|a| {
            let t = a["type"].as_str().unwrap();
            (t.ends_with("click") || t == "drag" || t == "hotkey") && !a["frame_before"].is_null()
        })
        .collect();
    assert_eq!(wanted.len(), 6);
    let index = read_jsonl(&out, FRAMES_INDEX_FILE);
    assert_eq!(index.len(), wanted.len());
    assert_eq!(frames.len(), wanted.len() + 1);
    let md5 = |input: &Path, filter: &[&str]| {
        let done = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(input)
            .args(filter)
            .args([
                "-an",
                "-frames:v",
                "1",
                "-pix_fmt",
                "rgb24",
                "-f",
                "md5",
                "-",
            ])
            .output()
            .unwrap();
        assert!(done.status.success() && done.stderr.is_empty(), "{done:?}");
        String::from_utf8(done.stdout).unwrap()
    };
    for (a, line) in wanted.iter().zip(&index) {
        let n = a["a"].as_u64().unwrap();
        let file = format!("frames/action_{n:08}.png");
        assert_eq!(line["action"], a["a"]);
        assert_eq!(line["file"], file.as_str());
        assert_eq!(line["frame"], a["frame_before"]);
        assert_eq!(line["clip"], a["clip"]);
        let png = &frames[&file];
        assert!(png.starts_with(b"\x89PNG"));
        assert_eq!(line["bytes"], png.len());
        let digest: String = Sha256::digest(png)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(line["sha256"], digest.as_str());
        let clip = &m.clips[a["clip"].as_u64().unwrap() as usize];
        let k = a["frame_before"].as_u64().unwrap() - clip.first_frame;
        assert_eq!(line["clip_frame"], k);
        let select = format!("select=eq(n\\,{k})");
        assert_eq!(
            md5(&out.join(&file), &[]),
            md5(&out.join(&clip.file), &["-vf", &select]),
            "{a}"
        );
    }

    // Deterministic, and bounded by max_keyframes (the first ones).
    s.export("frames2", with.clone()).unwrap();
    assert!(tree(&out) == tree(&s.out("frames2")));
    let few = ExportOptions {
        max_keyframes: 2,
        ..with
    };
    s.export("few", few).unwrap();
    let few = tree(&s.out("few"));
    let names: Vec<&str> = few
        .keys()
        .filter(|path| path.starts_with("frames/"))
        .map(String::as_str)
        .collect();
    assert_eq!(
        names,
        [
            "frames/action_00000000.png",
            "frames/action_00000001.png",
            "frames/index.jsonl"
        ]
    );
}

/// The Python example in the export's README runs as printed and names
/// the pre-action frame of the first click.
#[test]
fn readme_python_example_runs() {
    let s = scripted_session();
    s.export("py", ExportOptions::default()).unwrap();
    let out = s.out("py");
    let readme = std::fs::read_to_string(out.join("README.md")).unwrap();
    let code = readme.split("```python\n").nth(1).unwrap();
    let code = code.split("```").next().unwrap();
    assert_eq!(code.lines().count(), 15);
    // Windows can have a `python3` that is only the app installer's
    // placeholder: it starts, prints nothing useful and exits 9009. Only a
    // `python3` that answers `--version` counts as Python here.
    let usable = std::process::Command::new("python3")
        .arg("--version")
        .output()
        .is_ok_and(|v| v.status.success());
    if !usable {
        eprintln!("note: no usable python3 on PATH, skipping the README example");
        ci_note("skipped: no usable python3 on PATH");
        return;
    }
    let done = std::process::Command::new("python3")
        .args(["-I", "-c", code])
        .current_dir(&out)
        .output()
        .unwrap();
    assert!(done.status.success(), "{done:?}");
    // The click at 1 s: frame 30 starts on that tick, so 29 is before it.
    // Python's print ends lines with CRLF on Windows.
    assert_eq!(
        String::from_utf8(done.stdout)
            .unwrap()
            .replace("\r\n", "\n"),
        "click at (100, 100) at 1.0000 s in editor.exe\n\
         frame before it: frame 29 of video/clip_0000.mp4, on screen from 0.9667 s\n\
         that is 0.9667 s into the clip file\n"
    );
    ci_note("ran with python3 and printed the expected lines");
}

/// Says in the CI run's summary whether the README's Python example ran
/// on Windows: the test passes either way, and its own output is only
/// shown when it fails.
fn ci_note(what: &str) {
    if !cfg!(windows) || std::env::var_os("CI").is_none() {
        return;
    }
    let Some(summary) = std::env::var_os("GITHUB_STEP_SUMMARY") else {
        return;
    };
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new().append(true).open(summary) {
        let _ = writeln!(f, "- export README Python example (Windows): {what}");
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

    // Keyframes without ffmpeg: refused up front, with the way out.
    let empty = s.tmp.path().join("no-tools");
    std::fs::create_dir(&empty).unwrap();
    let refused = std::process::Command::new(env!("CARGO_BIN_EXE_segcap-sim"))
        .env("PATH", &empty)
        .args(["export", "--include-lost-gaps", "--keyframes", "--data-dir"])
        .arg(s.tmp.path())
        .args(["--session", &s.id.to_string(), "--out"])
        .arg(s.out("cli3"))
        .output()
        .unwrap();
    assert!(!refused.status.success());
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        stderr.contains("ffmpeg") && stderr.contains("--keyframes"),
        "{stderr}"
    );
    assert!(!s.out("cli3").exists());

    let ok = run(&["--include-lost-gaps"], &s.out("cli2"));
    assert!(ok.status.success());
    let summary: Value = serde_json::from_slice(&ok.stdout).unwrap();
    assert_eq!(
        (summary["clips"].as_u64(), summary["gaps"].as_u64()),
        (Some(2), Some(1))
    );
}

/// Lines that used to crash the exporter: event times at the
/// ends of the 64-bit range.
#[test]
fn event_times_out_of_range_are_refused_without_a_panic() {
    let click = |t: i64, down: bool| {
        format!(
            "{{\"t_hns\":{t},\"type\":\"mouse_button\",\"x\":1,\"y\":1,\
             \"button\":\"left\",\"down\":{down}}}"
        )
    };
    let wheel = |t: i64| {
        format!(
            "{{\"t_hns\":{t},\"type\":\"mouse_wheel\",\"x\":1,\"y\":1,\
             \"delta\":120,\"horizontal\":false}}"
        )
    };
    let key = |t: i64| {
        format!(
            "{{\"t_hns\":{t},\"type\":\"key\",\"vk\":46,\"scan\":83,\"down\":true,\
             \"modifiers\":{{\"ctrl\":false,\"shift\":false,\"alt\":false,\"win\":false}}}}"
        )
    };
    let (lo, hi) = (i64::MIN, i64::MAX);
    let crafted: Vec<Vec<String>> = vec![
        vec![click(lo, true), move_at(hi)],
        vec![wheel(lo), wheel(hi)],
        vec![key(lo), key(hi)],
        vec![click(lo, true), click(lo, false), click(hi, true)],
        vec![click(lo, true)],
        vec![move_at(hi)],
        vec![move_at(MIN_EVENT_HNS - 1)],
        vec![move_at(MAX_EVENT_HNS + 1)],
    ];
    let mut s = Session::new(false);
    s.record(0, 240, nominal);
    let exports = s.tmp.path().join("exports");
    for (n, lines) in crafted.iter().enumerate() {
        // In the first segment, where nothing older bounds an event from
        // below, and in the last, where nothing later bounds it from above.
        for index in [0, 1] {
            let original = std::fs::read(s.cfg.dir.join(events_file_name(index))).unwrap();
            s.write_sidecar(index, lines);
            assert_eq!(
                segment_error(s.export("strict", ExportOptions::default())),
                (index, GapReason::MalformedEvents),
                "case {n} in segment {index}"
            );
            // A failed export leaves nothing: no output, no temporary
            // directory, no parent directory made for them.
            assert!(!exports.exists());
            let name = format!("gaps-{n}-{index}");
            let m = s.export(&name, gaps_allowed()).unwrap();
            check_export(&s.out(&name), &m);
            assert_eq!((m.clips.len(), m.gaps.len()), (1, 1));
            assert_eq!(m.gaps[0].segments[0].index, index);
            assert_eq!(m.gaps[0].segments[0].reason, GapReason::MalformedEvents);
            std::fs::remove_dir_all(&exports).unwrap();
            std::fs::write(s.cfg.dir.join(events_file_name(index)), original).unwrap();
        }
    }

    // The ends of the range itself are fine where the other rules allow
    // them: long before the first frame ...
    s.write_sidecar(0, &[click(MIN_EVENT_HNS, true), move_at(0)]);
    // ... and, in the last segment only, up to an hour after the video.
    let end = 8 * HNS_PER_SEC;
    s.write_sidecar(1, &[move_at(end + MAX_TRAILING_EVENT_HNS)]);
    let m = s.export("edges", ExportOptions::default()).unwrap();
    assert!(m.complete);
    // (`check_export` rebuilds the tick rule for times from zero up only.)
    let events = read_events(&s.out("edges"));
    assert_eq!(events.len(), 3);
    assert_eq!(m.totals.events_without_frame, 2);
    assert_eq!(events[0]["t_hns"], MIN_EVENT_HNS);
    assert_eq!(events[0]["t_s"].to_string(), "-900719925.4740992");
    assert!(events[0]["frame"].is_null());
    assert!(events[2]["frame"].is_null());
    let actions = read_jsonl(&s.out("edges"), ACTIONS_FILE);
    assert_eq!(types(&actions), ["click"]);
    assert_eq!(actions[0]["interrupted"], "timeout");
    s.write_sidecar(1, &[move_at(end + MAX_TRAILING_EVENT_HNS + MS)]);
    assert_eq!(
        segment_error(s.export("late", ExportOptions::default())),
        (1, GapReason::MalformedEvents)
    );
    // In any other segment the limit stays one segment length.
    s.write_sidecar(0, &[move_at(8 * HNS_PER_SEC + MS)]);
    assert_eq!(
        segment_error(s.export("late", ExportOptions::default())),
        (0, GapReason::MalformedEvents)
    );
}

/// A journal row with an absurd start time for a segment that is lost
/// anyway: the gap is recorded without a length, and nothing overflows.
#[test]
fn absurd_journal_times_do_not_overflow_the_gap() {
    for (start_hns, duration_hns) in [
        (i64::MIN, HNS_PER_SEC),
        (i64::MAX, i64::MAX),
        (i64::MIN, i64::MIN),
    ] {
        let mut s = Session::new(false);
        let (path, sidecar) = (s.segment_path(0), s.cfg.dir.join(events_file_name(0)));
        s.journal.begin_segment(s.id, 0, &path, &sidecar).unwrap();
        std::fs::write(&path, b"not a segment").unwrap();
        std::fs::write(&sidecar, b"").unwrap();
        s.journal
            .seal_segment(&SegmentInfo {
                session_id: s.id,
                index: 0,
                start_hns,
                duration_hns,
                size_bytes: 13,
                sha256: sha256_file(&path).unwrap(),
                recovered: false,
            })
            .unwrap();
        s.record(0, 120, nominal);
        assert_eq!(
            segment_error(s.export("strict", ExportOptions::default())),
            (0, GapReason::MalformedVideo)
        );
        assert!(!s.tmp.path().join("exports").exists());
        let m = s.export("gaps", gaps_allowed()).unwrap();
        check_export(&s.out("gaps"), &m);
        assert_eq!((m.clips.len(), m.gaps.len()), (1, 1));
        assert_eq!(m.gaps[0].start_hns, Some(start_hns));
        assert_eq!(m.gaps[0].duration_hns, None);
        assert_eq!(m.totals.frames, 120);
    }
}

/// The same press and release in the sidecars of two neighbouring
/// segments is one click, not two.
#[test]
fn an_event_in_two_sidecars_is_exported_once() {
    let mut s = Session::new(false);
    s.record(0, 360, nominal);
    let sec = HNS_PER_SEC;
    let line = |t: i64, down: bool| {
        format!(
            "{{\"t_hns\":{t},\"type\":\"mouse_button\",\"x\":7,\"y\":9,\
             \"button\":\"left\",\"down\":{down}}}"
        )
    };
    let (down, up) = (
        line(3 * sec + 900 * MS, true),
        line(3 * sec + 980 * MS, false),
    );
    s.write_sidecar(0, &[move_at(sec), down.clone(), up.clone()]);
    s.write_sidecar(1, &[down.clone(), up.clone(), move_at(5 * sec)]);
    // Twice in one sidecar is what the recorder wrote, and is kept.
    s.write_sidecar(2, &[move_at(9 * sec), move_at(9 * sec)]);
    let m = s.export("twice", ExportOptions::default()).unwrap();
    let events = check_export(&s.out("twice"), &m);
    assert_eq!(m.totals.duplicate_events_dropped, 2);
    assert_eq!(events.len(), 6);
    assert_eq!(
        types(&events)
            .iter()
            .filter(|t| **t == "mouse_button")
            .count(),
        2
    );
    let actions = read_jsonl(&s.out("twice"), ACTIONS_FILE);
    assert_eq!(types(&actions), ["click"]);
    assert!(actions[0].get("interrupted").is_none());
    assert_eq!(actions[0]["t_end_hns"], 3 * sec + 980 * MS);

    // An event that differs in anything is not a duplicate.
    let other = line(3 * sec + 980 * MS, false).replace("\"y\":9", "\"y\":10");
    s.write_sidecar(1, &[down, other, move_at(5 * sec)]);
    let m = s.export("once", ExportOptions::default()).unwrap();
    check_export(&s.out("once"), &m);
    assert_eq!(m.totals.duplicate_events_dropped, 1);
    assert_eq!(m.totals.events, 7);
}

fn px(left: i32, top: i32, width: u32, height: u32) -> PixelRect {
    PixelRect {
        left,
        top,
        width,
        height,
    }
}

/// The recorded monitor of the context tests: 1920 x 1080 at the origin,
/// scaled down to the fixture's 160 x 90 video, with a second monitor to
/// its right.
fn test_geometry(content: PixelRect) -> InputEventKind {
    InputEventKind::DisplayGeometry(Box::new(DisplayGeometry {
        monitor_id: "MON-A".into(),
        monitor_rect: px(0, 0, 1920, 1080),
        output_width: 160,
        output_height: 90,
        content_rect: content,
        native_width: 1920,
        native_height: 1080,
        monitor_name: r"\\.\DISPLAY1".into(),
        dpi_scale: Some(1.5),
        rotation_degrees: 0,
        refresh_hz: Some(60.0),
        hdr_active: Some(false),
        capture_method: "wgc".into(),
        cursor_in_video: true,
        keyboard_layout: Some("04070407".into()),
        utc_offset_minutes: Some(60),
        topology: vec![
            MonitorDesc {
                id: "MON-A".into(),
                name: r"\\.\DISPLAY1".into(),
                rect: px(0, 0, 1920, 1080),
                primary: true,
            },
            MonitorDesc {
                id: "MON-B".into(),
                name: r"\\.\DISPLAY2".into(),
                rect: px(1920, 0, 1280, 1024),
                primary: false,
            },
        ],
    }))
}

const GAZE: &str =
    r#""type":"gaze_point","nested":{"b":[1,{"z":null}],"a":"smuggled text"},"x":0.5"#;

/// A session that uses everything the recorder can say beyond input:
/// geometry (which changes once), the pointer leaving the monitor,
/// injected input, blind hooks, a locked workstation, an audio device, an
/// event kind from the future, and three seconds of dropped video between
/// two sealed segments (8 s to 11 s), declared with a `video_gap` event.
fn context_session() -> Session {
    let mut s = Session::new(false);
    s.record(0, 240, nominal);
    s.record(330, 120, nominal);
    let sec = HNS_PER_SEC;
    let mut script = Script::default();
    script
        .push(0, test_geometry(px(0, 0, 160, 90)))
        .push(
            0,
            InputEventKind::PointerMonitor {
                on_captured: true,
                x: 10,
                y: 10,
            },
        )
        .push(
            sec / 2,
            InputEventKind::FocusChange {
                app: "editor.exe".into(),
                title: TITLE.into(),
                pid: 7,
                rect: Some(px(-8, -8, 1936, 1056)),
                monitor_id: Some("MON-A".into()),
            },
        )
        .click(sec, 960, 540)
        // Software clicks on the other monitor.
        .push(
            2 * sec - MS,
            InputEventKind::PointerMonitor {
                on_captured: false,
                x: 2500,
                y: 100,
            },
        )
        .push(
            2 * sec,
            InputEventKind::MouseButton {
                x: 2500,
                y: 100,
                button: MouseButton::Left,
                down: true,
                injected: true,
            },
        )
        .push(
            2 * sec + 50 * MS,
            InputEventKind::MouseButton {
                x: 2500,
                y: 100,
                button: MouseButton::Left,
                down: false,
                injected: true,
            },
        )
        // A press that an elevated window swallows the end of.
        .button(3 * sec - 100 * MS, MouseButton::Right, true, 10, 10)
        .push(
            3 * sec,
            InputEventKind::InputBlind {
                foreground_elevated: Some(true),
            },
        )
        .push(3 * sec + 500 * MS, InputEventKind::InputRestored)
        .click(4 * sec + 500 * MS, 1919, 1079)
        .push(5 * sec, InputEventKind::SessionLocked)
        .push(6 * sec, InputEventKind::SessionUnlocked)
        .push(
            6 * sec + 600 * MS,
            InputEventKind::AudioEndpoint {
                state: AudioEndpointState::Restored,
                device: Some("ep-0a1b2c3d".into()),
                format: Some("48000 Hz 2 ch F32".into()),
            },
        )
        // A drag that is still going when the video stops.
        .button(7 * sec + 800 * MS, MouseButton::Left, true, 100, 100)
        .mv(7 * sec + 900 * MS, 300, 100)
        // Input goes on while no frame is captured.
        .click(9 * sec, 960, 540)
        .push(
            11 * sec,
            InputEventKind::VideoGap {
                start_hns: 8 * sec,
                duration_hns: 3 * sec,
                dropped_frames: 90,
            },
        )
        // On the first tick after the hole, and well after it.
        .click(11 * sec, 960, 540)
        .click(12 * sec, 960, 540)
        // The picture is letterboxed from here on.
        .push(13 * sec, test_geometry(px(40, 0, 80, 45)))
        .click(14 * sec, 960, 540);
    script.install(&s, 3);
    // A kind this build has never heard of, as a newer recorder writes it.
    let sidecar = s.cfg.dir.join(events_file_name(1));
    let mut text = std::fs::read_to_string(&sidecar).unwrap();
    text.push_str(&format!("{{\"t_hns\":{},{GAZE}}}\n", 6 * sec + 500 * MS));
    std::fs::write(&sidecar, text).unwrap();
    s
}

#[test]
fn a_hole_between_sealed_segments_is_a_clip_boundary() {
    let s = context_session();
    let sec = HNS_PER_SEC;
    let m = s.export("hole", ExportOptions::default()).unwrap();
    let out = s.out("hole");
    // Among much else this checks every event's frame against the
    // manifest's own rule, clip by clip, and every action's frames.
    let events = check_export(&out, &m);
    // Nothing is lost, so nothing is a gap; but the video has a hole, and
    // a clip never runs across one.
    assert!(m.complete && m.gaps.is_empty());
    assert_eq!(m.clips.len(), 2);
    let (a, b) = (&m.clips[0], &m.clips[1]);
    assert_eq!((a.first_segment, a.last_segment), (0, 1));
    assert_eq!((b.first_segment, b.last_segment), (2, 2));
    assert_eq!(b.starts_after, "video_gap");
    assert_eq!((a.start_hns, a.duration_hns), (0, 8 * sec));
    assert_eq!((b.start_hns, b.duration_hns), (11 * sec, 4 * sec));
    // Frame indices skip nothing: the clip after the hole continues the
    // count, and its own frames are counted from its own start.
    assert_eq!((a.first_frame, a.frame_count), (0, 240));
    assert_eq!((b.first_frame, b.frame_count), (240, 120));
    assert_eq!(b.start_ticks, 11 * 90_000);
    assert!(a.cfr && b.cfr);
    assert_eq!(m.totals.frames, 360);
    assert_eq!(m.totals.duration_hns, 12 * sec);

    // Events inside the hole have no frame; the first tick after it has
    // a frame but none before it; later ones count from the new clip.
    let at = |t: i64, kind: &str| {
        let hits: Vec<_> = events
            .iter()
            .filter(|e| e["t_hns"] == t && e["type"] == kind)
            .collect();
        assert_eq!(hits.len(), 1, "{kind} at {t}");
        hits[0]
    };
    let inside = at(9 * sec, "mouse_button");
    assert!(inside["frame"].is_null() && inside["clip"].is_null());
    let first = at(11 * sec, "mouse_button");
    assert_eq!(first["frame"], 240);
    assert_eq!(first["clip_frame"], 0);
    assert!(first["frame_before"].is_null());
    assert_eq!(first["clip"], 1);
    let later = at(12 * sec, "mouse_button");
    assert_eq!(
        (&later["frame"], &later["frame_before"]),
        (&json!(270), &json!(269))
    );
    assert_eq!(later["clip_frame"], 30);
    let before = at(7 * sec + 900 * MS, "mouse_move");
    assert_eq!(
        (&before["frame"], &before["clip"]),
        (&json!(237), &json!(0))
    );

    let actions = read_jsonl(&out, ACTIONS_FILE);
    let action = |t: i64| actions.iter().find(|a| a["t_hns"] == t).unwrap();
    // The drag is cut where the video stops, and its post-action frame
    // does not reach across the hole.
    let drag = action(7 * sec + 800 * MS);
    assert_eq!(drag["type"], "drag");
    assert_eq!(drag["interrupted"], "gap");
    assert_eq!(
        (&drag["clip"], &drag["frame_after"]),
        (&json!(0), &Value::Null)
    );
    // The click in the hole has no frames at all.
    let lost = action(9 * sec);
    assert!(lost["clip"].is_null() && lost["frame_before"].is_null());
    assert!(lost["frame_after"].is_null());
    // The click on the first tick of the new clip has no frame before it
    // (that would be frame 239, three seconds stale), and its frame
    // after is the first one 500 ms after its release at 11.08 s.
    let first = action(11 * sec);
    assert_eq!(first["clip"], 1);
    assert!(first["frame_before"].is_null());
    assert_eq!(first["frame_after"], 240 + 18);
    let later = action(12 * sec);
    assert_eq!(
        (&later["frame_before"], &later["frame_after"]),
        (&json!(269), &json!(288))
    );
    // The hole is input the recorder saw: focus and geometry carry over.
    assert_eq!(later["app"], "editor.exe");
    assert_eq!(
        (&later["x_video"], &later["y_video"]),
        (&json!(80), &json!(45))
    );

    let episodes = read_jsonl(&out, EPISODES_FILE);
    let gap: Vec<_> = episodes.iter().filter(|e| e["kind"] == "gap").collect();
    assert_eq!(gap.len(), 1);
    assert_eq!(gap[0]["reason"], "video_gap");
    assert_eq!(
        (&gap[0]["t_start_hns"], &gap[0]["t_end_hns"]),
        (&json!(8 * sec), &json!(11 * sec))
    );
    assert_eq!(gap[0]["actions"], 1);

    // Without the recorder's statement the same hole is a discontinuity,
    // and everything else is as before.
    let sidecar = s.cfg.dir.join(events_file_name(2));
    let text = std::fs::read_to_string(&sidecar).unwrap();
    let kept: Vec<&str> = text.lines().filter(|l| !l.contains("video_gap")).collect();
    assert_eq!(kept.len() + 1, text.lines().count());
    std::fs::write(&sidecar, kept.join("\n") + "\n").unwrap();
    let plain = s.export("undeclared", ExportOptions::default()).unwrap();
    check_export(&s.out("undeclared"), &plain);
    assert_eq!(plain.clips[1].starts_after, "time_discontinuity");
    assert_eq!(plain.clips[1].first_frame, 240);
    // What was known before a hole nobody vouches for is not carried
    // over it: focus and geometry are unknown until reported again.
    let other = read_jsonl(&s.out("undeclared"), ACTIONS_FILE);
    assert_eq!(other.len(), actions.len());
    for (a, b) in other.iter().zip(&actions) {
        let after = a["t_hns"].as_i64().unwrap() >= 8 * sec;
        for (field, value) in b.as_object().unwrap() {
            let unknown = after
                && (field == "app" || field == "on_screen" || field.ends_with("_video"))
                && a["t_hns"].as_i64().unwrap() < 13 * sec;
            if unknown {
                assert!(a[field].is_null(), "{field} of {a}");
            } else if field != "events" && field != "app" {
                assert_eq!(&a[field], value, "{field} of {a}");
            }
        }
    }
}

/// Every string in a JSON value, with the path to it.
fn collect_strings(v: &Value, path: &str, out: &mut Vec<(String, String)>) {
    match v {
        Value::String(s) => out.push((path.to_string(), s.clone())),
        Value::Array(items) => {
            for (i, item) in items.iter().enumerate() {
                collect_strings(item, &format!("{path}[{i}]"), out);
            }
        }
        Value::Object(fields) => {
            for (key, item) in fields {
                collect_strings(item, &format!("{path}.{key}"), out);
            }
        }
        _ => {}
    }
}

#[test]
fn context_events_reach_the_manifest_the_actions_and_the_episodes() {
    let s = context_session();
    let m = s.export("context", ExportOptions::default()).unwrap();
    let out = s.out("context");
    let events = check_export(&out, &m);

    // The manifest describes the display from the first geometry event.
    let d = m
        .display
        .as_ref()
        .expect("the session has a display_geometry");
    assert_eq!((d.source_event, d.geometry_events), (0, 2));
    assert_eq!(d.monitor_id, "MON-A");
    assert_eq!(d.monitor_rect, px(0, 0, 1920, 1080));
    assert_eq!((d.output_width, d.output_height), (160, 90));
    assert_eq!(d.content_rect, Some(px(0, 0, 160, 90)));
    assert_eq!((d.native_width, d.native_height), (Some(1920), Some(1080)));
    assert_eq!(d.dpi_scale, Some(1.5));
    assert_eq!(d.capture_method.as_deref(), Some("wgc"));
    assert!(d.cursor_in_video);
    assert_eq!(d.keyboard_layout.as_deref(), Some("04070407"));
    assert_eq!(d.utc_offset_minutes, Some(60));
    // The mapping rule and every other text in the manifest is plain
    // single-spaced prose: no source indentation leaks into it.
    assert!(d.mapping.starts_with("a point (x, y) outside monitor_rect"));
    let manifest: Value =
        serde_json::from_slice(&std::fs::read(out.join(MANIFEST_FILE)).unwrap()).unwrap();
    assert_eq!(manifest["display"]["mapping"], d.mapping.as_str());
    let mut strings = Vec::new();
    collect_strings(&manifest, "manifest", &mut strings);
    assert!(strings.len() > 20, "{}", strings.len());
    for (path, text) in &strings {
        // The one string that is not prose: a Parquet schema, laid out
        // on lines as the Parquet tools print it.
        if path == "manifest.derivation.steps_schema" {
            continue;
        }
        assert!(
            !text.contains("  ") && !text.contains(['\n', '\t']),
            "{path} is not single-spaced: {text:?}"
        );
    }
    let card = std::fs::read_to_string(out.join(CARD_FILE)).unwrap();
    for needle in [
        "| Recorded monitor | 1920 x 1080 at (0, 0)",
        "| Video frame | 160 x 90 |",
        "| Cursor drawn into the frames | yes |",
        "| Keyboard layout at the start | `04070407` |",
        "| `display_geometry` events | 2 |",
        "The geometry changed during the session.",
        "Injected input is flagged, not removed",
    ] {
        assert!(card.contains(needle), "the card lacks {needle:?}");
    }
    // What the geometry settles is no longer listed as unknown.
    for gone in [
        "cursor may or may not be in the pixels",
        "which is not recorded",
        "were not recorded for this session",
    ] {
        assert!(!card.contains(gone), "the card still says {gone:?}");
    }

    // Events: every kind is there, and what the exporter does not know
    // comes through exactly as it was written.
    for kind in [
        "display_geometry",
        "pointer_monitor",
        "session_locked",
        "session_unlocked",
        "input_blind",
        "input_restored",
        "audio_endpoint",
        "video_gap",
        "gaze_point",
    ] {
        assert!(m.totals.events_by_type.contains_key(kind), "{kind}");
    }
    let text = std::fs::read_to_string(out.join(EVENTS_FILE)).unwrap();
    // Canonical key order, values untouched.
    assert!(text.contains(
        r#""type":"gaze_point","nested":{"a":"smuggled text","b":[1,{"z":null}]},"x":0.5}"#
    ));
    assert_eq!(
        (
            m.redaction.events_dropped_unknown,
            m.redaction.fields_dropped_unknown
        ),
        (0, 0)
    );
    let injected: Vec<_> = events.iter().filter(|e| e["injected"] == true).collect();
    assert_eq!(injected.len(), 2);
    assert!(events
        .iter()
        .all(|e| e.get("injected").is_none() || e["injected"] == true));
    let focus = events.iter().find(|e| e["type"] == "focus_change").unwrap();
    assert_eq!(
        focus["rect"],
        json!({"left": -8, "top": -8, "width": 1936, "height": 1056})
    );
    assert_eq!(focus["monitor_id"], "MON-A");

    // Actions.
    let actions = read_jsonl(&out, ACTIONS_FILE);
    let brief: Vec<_> = actions
        .iter()
        .map(|a| {
            (
                a["t_hns"].as_i64().unwrap() / MS,
                a["type"].as_str().unwrap(),
                a["injected"].as_str().unwrap(),
                a["on_screen"].as_bool(),
                a["x_video"].as_u64().zip(a["y_video"].as_u64()),
                a["interrupted"].as_str(),
            )
        })
        .collect();
    assert_eq!(
        brief,
        [
            (1000, "click", "none", Some(true), Some((80, 45)), None),
            (2000, "click", "all", Some(false), None, None),
            (
                2900,
                "right_click",
                "none",
                Some(true),
                Some((0, 0)),
                Some("input_blind")
            ),
            (4500, "click", "none", Some(true), Some((159, 89)), None),
            (7800, "drag", "none", Some(true), Some((8, 8)), Some("gap")),
            (9000, "click", "none", Some(true), Some((80, 45)), None),
            (11000, "click", "none", Some(true), Some((80, 45)), None),
            (12000, "click", "none", Some(true), Some((80, 45)), None),
            // Under the second geometry the same point is elsewhere.
            (14000, "click", "none", Some(true), Some((80, 22)), None),
        ]
    );
    // Raw coordinates stay beside the mapped ones.
    assert_eq!(
        (&actions[0]["x"], &actions[0]["y"]),
        (&json!(960), &json!(540))
    );
    assert_eq!(
        (&actions[4]["x_end_video"], &actions[4]["y_end_video"]),
        (&json!(25), &json!(8))
    );

    // Steps: the same, with `injected` as a column of its own and the
    // position in `params`.
    let steps = read_steps(&out);
    let column: Vec<_> = steps
        .iter()
        .map(|r| r["injected"].as_str().unwrap())
        .collect();
    assert_eq!(column, brief.iter().map(|b| b.2).collect::<Vec<_>>());
    let params: Value = serde_json::from_str(steps[1]["params"].as_str().unwrap()).unwrap();
    assert_eq!(params["on_screen"], false);
    assert!(params.get("injected").is_none());
    assert!(m
        .derivation
        .steps_schema
        .contains("REQUIRED BYTE_ARRAY injected (UTF8);"));

    // Episodes: blind hooks and the lock are spans of their own, the
    // dropped video is a gap that says why, and the counts add up.
    let episodes = read_jsonl(&out, EPISODES_FILE);
    assert_eq!(
        spans(&episodes),
        [
            ("active", 0, 3000),
            ("input_blind", 3000, 3500),
            ("active", 3500, 5000),
            ("locked", 5000, 6000),
            ("active", 6000, 8000),
            ("gap", 8000, 11000),
            ("active", 11000, 15000),
        ]
    );
    let sum = |field: &str| {
        episodes
            .iter()
            .map(|e| e[field].as_u64().unwrap())
            .sum::<u64>()
    };
    assert_eq!((sum("injected_actions"), sum("off_screen_actions")), (1, 1));
    assert_eq!(episodes[0]["injected_actions"], 1);
    assert_eq!(episodes[0]["touches_input_blind"], true);
    assert_eq!(episodes[1]["touches_input_blind"], false);
    assert_eq!(episodes[2]["touches_input_blind"], true);
    assert_eq!(episodes[5]["reason"], "video_gap");
    assert_eq!(m.totals.episodes_by_kind["locked"], 1);
    assert_eq!(m.totals.episodes_by_kind["input_blind"], 1);
    // The score is what it was before these fields existed: the first
    // span is 3 s of the 10 s that count as full length, all of it in
    // the primary application or before focus was known, with three
    // actions (60 a minute), cut off by nothing the score looks at.
    let focus_share = 2.5 / 3.0 + 0.5 * (0.5 / 3.0);
    let expected = 0.3 * (0.4 * focus_share + 0.3 + 0.3);
    assert!((episodes[0]["quality"].as_f64().unwrap() - expected).abs() < 1e-4);

    // The same input twice gives the same bytes.
    let again = s.export("again", ExportOptions::default()).unwrap();
    assert_eq!(again, m);
    assert_eq!(tree(&out), tree(&s.out("again")));
}

#[test]
fn redaction_keeps_the_context_events_and_drops_unknown_kinds() {
    let s = context_session();
    let plain = s.export("plain", ExportOptions::default()).unwrap();
    let plain_events = check_export(&s.out("plain"), &plain);
    for (name, no_keys, no_titles) in [("k", true, false), ("t", false, true), ("kt", true, true)] {
        let opts = ExportOptions {
            no_keys,
            no_titles,
            ..Default::default()
        };
        let m = s.export(name, opts).unwrap();
        let out = s.out(name);
        let events = check_export(&out, &m);
        assert!(m.redaction.allowlist);
        // The one event of an unknown kind is gone and counted; of the
        // recorder's own events not a field is.
        assert_eq!(m.redaction.events_dropped_unknown, 1);
        assert_eq!(m.redaction.fields_dropped_unknown, 0);
        assert!(!m.totals.events_by_type.contains_key("gaze_point"));
        for (path, bytes) in tree(&out) {
            let text = String::from_utf8_lossy(&bytes);
            assert!(
                !text.contains("smuggled"),
                "{path} holds an unknown event's text"
            );
            assert!(!no_titles || !text.contains(TITLE), "{path} holds a title");
        }
        // Everything else is the plain export's, event for event (the
        // session has no key events), but for the title and the index.
        let strip = |e: &Value| {
            let mut e = e.clone();
            let map = e.as_object_mut().unwrap();
            map.remove("i");
            if no_titles && map.contains_key("title") {
                map.insert("title".into(), json!(""));
            }
            e
        };
        let kept: Vec<_> = plain_events
            .iter()
            .filter(|e| e["type"] != "gaze_point")
            .map(strip)
            .collect();
        assert_eq!(kept, events.iter().map(strip).collect::<Vec<_>>());
        assert_eq!(events.iter().filter(|e| e["injected"] == true).count(), 2);
        // So the derived files say the same, apart from event indices and
        // the modifiers that --no-keys declares unknown.
        assert_eq!(m.display, plain.display);
        assert_eq!(m.clips[1].starts_after, "video_gap");
        assert_eq!(m.totals.actions_by_type, plain.totals.actions_by_type);
        assert_eq!(m.totals.episodes_by_kind, plain.totals.episodes_by_kind);
        let facts = |dir: &Path| -> Vec<Value> {
            read_jsonl(dir, ACTIONS_FILE)
                .iter()
                .map(|a| {
                    json!([
                        a["t_hns"],
                        a["type"],
                        a["injected"],
                        a["on_screen"],
                        a["x_video"],
                        a["y_video"],
                        a["frame_before"],
                        a["frame_after"],
                        a["interrupted"]
                    ])
                })
                .collect()
        };
        assert_eq!(facts(&out), facts(&s.out("plain")));
    }
}

/// Context events with values no recorder writes: wrong types, absurd
/// numbers, enormous lists. With and without redaction the export goes
/// through, and nothing panics.
#[test]
fn crafted_context_events_never_panic() {
    let big = i64::MAX;
    let small = i64::MIN;
    let t = 4 * HNS_PER_SEC + 1000;
    let topology: Vec<String> = (0..5000)
        .map(|n| format!("{{\"id\":\"m{n}\",\"name\":\"n\",\"rect\":{{\"left\":{n},\"top\":0,\"width\":4294967295,\"height\":0}},\"primary\":false}}"))
        .collect();
    let click = |x: i64, y: i64| {
        [true, false].map(|down| {
            format!(
                "{{\"t_hns\":{t},\"type\":\"mouse_button\",\"x\":{x},\"y\":{y},\
                 \"button\":\"left\",\"down\":{down},\"injected\":true}}"
            )
        })
    };
    let mut lines: Vec<String> = vec![
        // Geometry with nothing in it, with everything at the limits,
        // with the wrong kinds of value, and with a very long list.
        format!("{{\"t_hns\":{t},\"type\":\"display_geometry\"}}"),
        format!("{{\"t_hns\":{t},\"type\":\"display_geometry\",\"monitor_id\":\"\",\"monitor_rect\":{{\"left\":0,\"top\":0,\"width\":0,\"height\":0}},\"output_width\":0,\"output_height\":0}}"),
        format!("{{\"t_hns\":{t},\"type\":\"display_geometry\",\"monitor_id\":\"m\",\"monitor_rect\":{{\"left\":-2147483648,\"top\":-2147483648,\"width\":4294967295,\"height\":4294967295}},\"output_width\":4294967295,\"output_height\":4294967295,\"content_rect\":{{\"left\":2147483647,\"top\":-2147483648,\"width\":4294967295,\"height\":4294967295}},\"dpi_scale\":1e38,\"refresh_hz\":-1e38,\"rotation_degrees\":4294967295,\"utc_offset_minutes\":-2147483648,\"keyboard_layout\":\"zz\",\"capture_method\":\"{}\"}}", "x".repeat(5000)),
        format!("{{\"t_hns\":{t},\"type\":\"display_geometry\",\"monitor_id\":7,\"monitor_rect\":[1,2],\"output_width\":-1,\"output_height\":1e300}}"),
        format!("{{\"t_hns\":{t},\"type\":\"display_geometry\",\"monitor_id\":\"{}\",\"monitor_rect\":{{\"left\":0,\"top\":0,\"width\":1920,\"height\":1080}},\"output_width\":160,\"output_height\":90,\"content_rect\":{{\"left\":-500,\"top\":-500,\"width\":160,\"height\":90}},\"topology\":[{}]}}", "i".repeat(3000), topology.join(",")),
        format!("{{\"t_hns\":{t},\"type\":\"video_gap\",\"start_hns\":{small},\"duration_hns\":{big},\"dropped_frames\":4294967295}}"),
        format!("{{\"t_hns\":{t},\"type\":\"video_gap\",\"start_hns\":{big},\"duration_hns\":{big},\"dropped_frames\":0}}"),
        format!("{{\"t_hns\":{t},\"type\":\"video_gap\",\"start_hns\":0,\"duration_hns\":{small},\"dropped_frames\":-1}}"),
        format!("{{\"t_hns\":{t},\"type\":\"video_gap\"}}"),
        format!("{{\"t_hns\":{t},\"type\":\"pointer_monitor\",\"on_captured\":\"yes\",\"x\":{big},\"y\":{small}}}"),
        format!("{{\"t_hns\":{t},\"type\":\"pointer_monitor\",\"on_captured\":false,\"x\":-2147483648,\"y\":2147483647}}"),
        format!("{{\"t_hns\":{t},\"type\":\"focus_change\",\"app\":\"a.exe\",\"title\":\"\",\"pid\":1,\"rect\":{{\"left\":{big},\"top\":0,\"width\":-5,\"height\":1.5}},\"monitor_id\":{{\"deep\":[[[[1]]]]}}}}"),
        format!("{{\"t_hns\":{t},\"type\":\"audio_endpoint\",\"state\":\"exploded\",\"device\":[],\"format\":{{}}}}"),
        format!("{{\"t_hns\":{t},\"type\":\"input_blind\",\"foreground_elevated\":\"maybe\"}}"),
        format!("{{\"t_hns\":{t},\"type\":\"input_restored\",\"x\":{big}}}"),
        format!("{{\"t_hns\":{t},\"type\":\"session_locked\",\"t_s\":\"never\",\"frame\":-1}}"),
        format!("{{\"t_hns\":{t},\"type\":\"session_unlocked\"}}"),
        format!("{{\"t_hns\":{t},\"type\":\"unknown\",\"x\":1}}"),
        format!("{{\"t_hns\":{t},\"type\":\"mouse_button\",\"x\":1,\"y\":1,\"button\":\"left\",\"down\":true,\"injected\":\"yes\"}}"),
        format!("{{\"t_hns\":{t},\"type\":\"key\",\"vk\":65,\"scan\":30,\"down\":true,\"injected\":1,\"modifiers\":{{\"ctrl\":false,\"shift\":false,\"alt\":false,\"win\":false}}}}"),
    ];
    // Clicks at the corners of the coordinate space, after each geometry.
    for (x, y) in [
        (-2147483648, -2147483648),
        (2147483647, 2147483647),
        (0, 0),
        (-1, 2147483647),
    ] {
        lines.extend(click(x, y));
    }
    let mut s = Session::new(false);
    s.record(0, 360, nominal);
    // Once in order of appearance and once with the geometry events
    // spread between the clicks.
    for (round, rotate) in [0usize, 7].into_iter().enumerate() {
        let mut crafted = lines.clone();
        crafted.rotate_left(rotate);
        s.write_sidecar(1, &crafted);
        for (name, no_keys, no_titles) in
            [("p", false, false), ("k", true, false), ("t", false, true)]
        {
            let name = format!("{name}{round}");
            let opts = ExportOptions {
                no_keys,
                no_titles,
                ..Default::default()
            };
            let (m, stats) =
                export_session_with_stats(&s.journal, s.id, &s.out(&name), &opts).unwrap();
            check_export(&s.out(&name), &m);
            assert!(m.complete);
            assert!(stats.peak_held_events < 2000);
            // The first geometry that reads as one is the absurd one; the
            // manifest copies numbers and caps the strings.
            let d = m.display.as_ref().unwrap();
            assert!(d.monitor_id.len() <= 260);
            assert!(d.capture_method.as_ref().is_none_or(|c| c.len() <= 32));
            assert_eq!(d.keyboard_layout, None);
            let manifest = std::fs::read(s.out(&name).join(MANIFEST_FILE)).unwrap();
            assert!(manifest.len() < 64 * 1024);
            if no_keys || no_titles {
                assert_eq!(m.redaction.events_dropped_unknown, 1);
                assert!(
                    m.redaction.fields_dropped_unknown >= 15,
                    "{:?}",
                    m.redaction
                );
                let text = std::fs::read_to_string(s.out(&name).join(EVENTS_FILE)).unwrap();
                for smuggled in ["exploded", "maybe", "xxxxxxxx", "iiiiiiii", "\"deep\""] {
                    assert!(!text.contains(smuggled), "{smuggled} survived redaction");
                }
            }
            let actions = read_jsonl(&s.out(&name), ACTIONS_FILE);
            assert!(actions.iter().any(|a| a["injected"] == "all"));
        }
    }
}

/// A session in which the recorder redacted: a password typed between
/// two clicks (scope `keys`), then a blocked application in front for two
/// seconds (scope `all`), with a press that was open when it began.
fn redacted_session() -> Session {
    use segcap_core::redaction::{RedactionReason, RedactionScope};
    let mut s = Session::new(false);
    s.record(0, 360, nominal);
    let sec = HNS_PER_SEC;
    let started = |reason, scope| InputEventKind::RedactionStarted {
        reason,
        scope,
        continued: false,
    };
    let ended = |reason, scope| InputEventKind::RedactionEnded { reason, scope };
    let mut script = Script::default();
    script
        .focus(0, "editor.exe")
        .click(sec, 100, 100)
        // The password field: a held key loses its release.
        .key(2 * sec - 50 * MS, 0x74, true)
        .push(
            2 * sec,
            started(RedactionReason::PasswordField, RedactionScope::Keys),
        )
        .click(2 * sec + 200 * MS, 300, 300)
        .push(
            3 * sec,
            InputEventKind::InputRedacted {
                start_hns: 2 * sec + 300 * MS,
                duration_hns: 600 * MS,
                keys: 9,
                pointer: 0,
            },
        )
        .push(
            3 * sec + 100 * MS,
            ended(RedactionReason::PasswordField, RedactionScope::Keys),
        )
        .key(4 * sec, 0x43, true)
        .key(4 * sec + 80 * MS, 0x43, false)
        // A drag that is open when the blocked application comes up.
        .button(5 * sec - 100 * MS, MouseButton::Left, true, 10, 10)
        .mv(5 * sec - 50 * MS, 200, 10)
        .push(
            5 * sec,
            started(RedactionReason::BlockedApp, RedactionScope::All),
        )
        .push(
            5 * sec,
            InputEventKind::FocusChange {
                app: "[redacted]".into(),
                title: "[redacted]".into(),
                pid: 0,
                rect: None,
                monitor_id: None,
            },
        )
        .push(
            6 * sec,
            InputEventKind::InputRedacted {
                start_hns: 5 * sec + 100 * MS,
                duration_hns: 800 * MS,
                keys: 4,
                pointer: 3,
            },
        )
        .push(
            7 * sec,
            ended(RedactionReason::BlockedApp, RedactionScope::All),
        )
        .focus(7 * sec, "editor.exe")
        .click(8 * sec, 100, 100)
        // Open when the session ends.
        .push(
            11 * sec,
            started(RedactionReason::SecureDesktop, RedactionScope::All),
        );
    script.install(&s, 3);
    s
}

/// A redaction that lasts over several segments, one of which is lost.
/// The recorder says at the start of every segment that the redaction
/// goes on, so what follows the hole is still known to be redacted, and
/// the repeats are not counted as redactions of their own.
#[test]
fn a_redaction_across_a_lost_segment_is_one_span_and_labels_what_follows() {
    use segcap_core::redaction::{RedactionReason, RedactionScope};
    let mut s = Session::new(false);
    s.record(0, 420, nominal);
    let sec = HNS_PER_SEC;
    let started = |continued| InputEventKind::RedactionStarted {
        reason: RedactionReason::BlockedApp,
        scope: RedactionScope::All,
        continued,
    };
    let mut script = Script::default();
    script
        .focus(0, "editor.exe")
        .click(500 * MS, 100, 100)
        .push(sec, started(false))
        // Segments are 4 s long: 1, 2 and 3 begin inside the redaction.
        .push(4 * sec, started(true))
        .push(8 * sec, started(true))
        .push(12 * sec, started(true))
        .push(
            13 * sec,
            InputEventKind::RedactionEnded {
                reason: RedactionReason::BlockedApp,
                scope: RedactionScope::All,
            },
        )
        .focus(13 * sec, "editor.exe")
        .click(13 * sec + 500 * MS, 100, 100);
    script.install(&s, 4);

    let redacted_episodes = |out: &Path| -> Vec<(i64, i64)> {
        read_jsonl(out, EPISODES_FILE)
            .iter()
            .filter(|e| e["kind"] == "redacted")
            .map(|e| {
                assert_eq!(e["reason"], "blocked_app");
                (
                    e["t_start_hns"].as_i64().unwrap(),
                    e["t_end_hns"].as_i64().unwrap(),
                )
            })
            .collect()
    };

    // Whole: one span, one episode, whatever the repeats say.
    let m = s.export("whole", ExportOptions::default()).unwrap();
    check_export(&s.out("whole"), &m);
    let r = &m.capture_redaction;
    assert_eq!(r.spans, 1);
    assert_eq!(r.spans_by_reason["blocked_app"], 1);
    assert_eq!(r.all_hns, 12 * sec);
    assert_eq!(r.listed.len(), 1);
    assert_eq!(
        (r.listed[0].t_start_hns, r.listed[0].t_end_hns),
        (sec, Some(13 * sec))
    );
    assert_eq!(redacted_episodes(&s.out("whole")), vec![(sec, 13 * sec)]);

    // Segment 1 is lost. The clip after the hole starts with the
    // recorder's own word that it is inside the redaction.
    s.journal.mark_lost(s.id, 1, "test").unwrap();
    let m = s.export("holed", gaps_allowed()).unwrap();
    let events = check_export(&s.out("holed"), &m);
    assert_eq!(m.clips.len(), 2);
    let first = events.iter().find(|e| e["clip"] == 1).unwrap();
    assert_eq!(first["type"], "redaction_started");
    assert_eq!(first["continued"], true);
    assert_eq!(first["t_hns"], 8 * sec);
    assert_eq!(
        redacted_episodes(&s.out("holed")),
        vec![(sec, 4 * sec), (8 * sec, 13 * sec)]
    );
    // Nothing between the hole and the end of the redaction is taken
    // for ordinary work.
    for e in read_jsonl(&s.out("holed"), EPISODES_FILE) {
        let (a, b) = (
            e["t_start_hns"].as_i64().unwrap(),
            e["t_end_hns"].as_i64().unwrap(),
        );
        if e["kind"] != "redacted" && e["kind"] != "gap" {
            assert!(b <= sec || a >= 13 * sec, "{e}");
        }
    }
    // Still one span from start to end; the hole is the manifest's to
    // report, not the redaction's.
    let r = &m.capture_redaction;
    assert_eq!(r.spans, 1);
    assert_eq!(
        (r.listed[0].t_start_hns, r.listed[0].t_end_hns),
        (sec, Some(13 * sec))
    );

    // The first segment is lost as well: the start itself is gone, and
    // the repeat stands in for it.
    s.journal.mark_lost(s.id, 0, "test").unwrap();
    let m = s.export("headless", gaps_allowed()).unwrap();
    check_export(&s.out("headless"), &m);
    let r = &m.capture_redaction;
    assert_eq!(r.spans, 1);
    assert_eq!(
        (r.listed[0].t_start_hns, r.listed[0].t_end_hns),
        (8 * sec, Some(13 * sec))
    );
    assert_eq!(
        redacted_episodes(&s.out("headless")),
        vec![(8 * sec, 13 * sec)]
    );
}

#[test]
fn spans_the_recorder_redacted_reach_the_manifest_the_episodes_and_no_action() {
    let s = redacted_session();
    let sec = HNS_PER_SEC;
    let m = s.export("redacted", ExportOptions::default()).unwrap();
    let out = s.out("redacted");
    let events = check_export(&out, &m);
    assert!(m.complete);

    // The manifest lists the three spans and adds up what was left out.
    let r = &m.capture_redaction;
    assert_eq!(r.spans, 3);
    assert_eq!(
        r.spans_by_reason,
        BTreeMap::from([
            ("blocked_app".to_string(), 1),
            ("password_field".to_string(), 1),
            ("secure_desktop".to_string(), 1),
        ])
    );
    assert_eq!((r.keys_hns, r.all_hns), (sec + 100 * MS, 2 * sec));
    assert_eq!((r.keys_redacted, r.pointer_redacted), (13, 3));
    assert!(!r.truncated);
    let listed: Vec<_> = r
        .listed
        .iter()
        .map(|x| {
            (
                x.reason.as_str(),
                x.scope.as_str(),
                x.t_start_hns,
                x.t_end_hns,
            )
        })
        .collect();
    assert_eq!(
        listed,
        vec![
            ("password_field", "keys", 2 * sec, Some(3 * sec + 100 * MS)),
            ("blocked_app", "all", 5 * sec, Some(7 * sec)),
            ("secure_desktop", "all", 11 * sec, None),
        ]
    );
    for span in &r.listed {
        let start = &events[span.start_event as usize];
        assert_eq!(start["type"], "redaction_started");
        assert_eq!(start["t_hns"], span.t_start_hns);
        assert_eq!(start["reason"], span.reason.as_str());
        match span.end_event {
            Some(i) => {
                assert_eq!(events[i as usize]["type"], "redaction_ended");
                assert_eq!(events[i as usize]["t_hns"], span.t_end_hns.unwrap());
            }
            None => assert_eq!(span.t_end_hns, None),
        }
    }
    assert_eq!(m.totals.events_by_type["redaction_started"], 3);
    assert_eq!(m.totals.events_by_type["redaction_ended"], 2);
    assert_eq!(m.totals.events_by_type["input_redacted"], 2);

    // Episodes: each span is a `redacted` episode with its reason, and
    // the work around them is not merged across it.
    let episodes = read_jsonl(&out, EPISODES_FILE);
    let redacted: Vec<_> = episodes
        .iter()
        .filter(|e| e["kind"] == "redacted")
        .map(|e| {
            (
                e["reason"].as_str().unwrap().to_string(),
                e["t_start_hns"].as_i64().unwrap(),
                e["t_end_hns"].as_i64().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        redacted,
        vec![
            ("password_field".to_string(), 2 * sec, 3 * sec + 100 * MS),
            ("blocked_app".to_string(), 5 * sec, 7 * sec),
            ("secure_desktop".to_string(), 11 * sec, 12 * sec),
        ]
    );
    assert_eq!(m.totals.episodes_by_kind["redacted"], 3);
    for e in episodes.iter().filter(|e| e["kind"] == "redacted") {
        assert_eq!(e["quality"], 0.0);
    }
    // No other kind of episode overlaps a redacted span, and none of
    // them carries a reason.
    for e in episodes.iter().filter(|e| e["kind"] != "redacted") {
        assert!(e.get("reason").is_none(), "{e}");
        let (a, b) = (
            e["t_start_hns"].as_i64().unwrap(),
            e["t_end_hns"].as_i64().unwrap(),
        );
        for (_, start, end) in &redacted {
            assert!(b <= *start || a >= *end, "{e}");
        }
    }
    // While the blocked application is in front its name is not known.
    let blocked = episodes
        .iter()
        .find(|e| e["reason"] == "blocked_app")
        .unwrap();
    assert_eq!(blocked["app_share"], json!({"[redacted]": 1.0}));
    assert_eq!(blocked["actions"], 0);

    // Actions: what was open when a redaction began ends there, marked;
    // the counts of redacted input are no actions; nothing starts inside
    // the span in which everything was redacted.
    let actions = read_jsonl(&out, ACTIONS_FILE);
    let at = |t: i64| actions.iter().find(|a| a["t_hns"] == t).unwrap();
    let held = at(2 * sec - 50 * MS);
    assert_eq!(held["type"], "key_press");
    assert_eq!(held["interrupted"], "redacted");
    let drag = at(5 * sec - 100 * MS);
    assert_eq!(drag["type"], "drag");
    assert_eq!(drag["interrupted"], "redacted");
    assert_eq!(drag["t_end_hns"], 5 * sec - 50 * MS);
    for a in &actions {
        let t = a["t_hns"].as_i64().unwrap();
        assert!(!(5 * sec..7 * sec).contains(&t), "{a}");
        assert!(t < 11 * sec, "{a}");
    }
    // The mouse is still recorded while only keys are redacted.
    let click = at(2 * sec + 200 * MS);
    assert_eq!(click["type"], "click");
    assert!(click.get("interrupted").is_none());
    // After a redaction the modifiers are unknown until a key says so.
    assert!(at(8 * sec)["modifiers"].is_null());
    assert_eq!(at(4 * sec)["type"], "key_press");

    // The card says it, and the event allowlist keeps the three types.
    let card = std::fs::read_to_string(out.join(CARD_FILE)).unwrap();
    assert!(card.contains("### Redacted while recording"));
    assert!(card.contains(
        "| Redacted spans | 3 (`blocked_app` 1, `password_field` 1, `secure_desktop` 1) |"
    ));
    let strict = s
        .export(
            "redacted-strict",
            ExportOptions {
                no_titles: true,
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(strict.capture_redaction, m.capture_redaction);
    assert_eq!(strict.redaction.events_dropped_unknown, 0);
    assert_eq!(strict.redaction.fields_dropped_unknown, 0);
    assert_eq!(strict.totals.events_by_type, m.totals.events_by_type);
}

#[test]
fn a_session_without_redaction_says_so() {
    let s = context_session();
    let m = s.export("clear", ExportOptions::default()).unwrap();
    assert_eq!(m.capture_redaction, Default::default());
    assert!(!m.totals.episodes_by_kind.contains_key("redacted"));
    let card = std::fs::read_to_string(s.out("clear").join(CARD_FILE)).unwrap();
    assert!(card.contains("| Redacted spans | 0 |"));
}
