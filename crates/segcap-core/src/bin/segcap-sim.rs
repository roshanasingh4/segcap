//! segcap-sim: a recorder without capture hardware.
//!
//! `record` replays an H.264 (and optional AAC) elementary stream through
//! the real journal, segmenter and recovery code, printing one JSON line per
//! sealed segment on stdout. With `--realtime` it paces input like a live
//! encoder, which lets tests kill it mid-segment. `recover` and `probe`
//! expose crash recovery and the fMP4 parser; `export` packages a session
//! as a training dataset (`docs/dataset.md`).

use anyhow::Context;
use clap::{Parser, Subcommand};
use segcap_core::export::{self, ExportOptions};
use segcap_core::fmp4::{self, ProbeReport};
use segcap_core::fsutil;
use segcap_core::instance::InstanceLock;
use segcap_core::journal::{Journal, JOURNAL_FILE_NAME};
use segcap_core::media::TrackKind;
use segcap_core::model::{
    InputEvent, InputEventKind, SessionId, SessionMeta, VideoCodec, HNS_PER_SEC,
};
use segcap_core::recovery::{self, RecoveryReport};
use segcap_core::segmenter::{SealedSegment, Segmenter, SegmenterConfig};
use segcap_core::sim::{rfc3339_now, SimInput};
use serde_json::json;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[derive(Parser)]
#[command(name = "segcap-sim", version, about = "Simulated segcap recorder")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run crash recovery, then record a session from elementary streams.
    Record {
        /// Directory holding the journal and sessions/.
        #[arg(long)]
        data_dir: PathBuf,
        /// Annex B H.264 stream (with AUDs or one slice per picture).
        #[arg(long)]
        h264: PathBuf,
        /// ADTS AAC stream.
        #[arg(long)]
        aac: Option<PathBuf>,
        #[arg(long, default_value_t = 30)]
        fps: u32,
        /// Segment target duration in seconds.
        #[arg(long, default_value_t = 4.0)]
        segment_secs: f64,
        /// Pace input at the stream's own rate, like a live encoder.
        #[arg(long)]
        realtime: bool,
        /// Loop the inputs until this many seconds of video are produced.
        #[arg(long)]
        loop_secs: Option<f64>,
    },
    /// Run crash recovery and print the report.
    Recover {
        #[arg(long)]
        data_dir: PathBuf,
    },
    /// Parse a segment file and print what is complete.
    Probe { file: PathBuf },
    /// Package a recorded session as a training dataset: joined video
    /// clips, one time-ordered event file and a manifest.
    Export {
        /// Directory holding the journal and sessions/.
        #[arg(long)]
        data_dir: PathBuf,
        /// Session id (UUID).
        #[arg(long)]
        session: SessionId,
        /// Destination directory; must not exist or be empty.
        #[arg(long)]
        out: PathBuf,
        /// Export around unusable segments (lost, missing or failing
        /// verification) and record them as gaps, instead of failing.
        #[arg(long)]
        include_lost_gaps: bool,
        /// Leave keyboard events out.
        #[arg(long)]
        no_keys: bool,
        /// Blank window titles (application names are kept).
        #[arg(long)]
        no_titles: bool,
        /// Write typing runs to actions.jsonl as `type` actions with the
        /// text that was typed (read off a US layout). Off by default
        /// because it makes passwords searchable.
        #[arg(long, conflicts_with = "no_keys")]
        reconstruct_text: bool,
        /// Downsample drag paths: drop points within this many pixels of
        /// the line between their neighbours. 0 keeps the full path.
        #[arg(long, value_name = "PX", default_value_t = 0)]
        drag_path_tolerance: u32,
        /// Seconds without input after which a stretch is an `idle`
        /// episode.
        #[arg(long, value_name = "SECONDS", default_value_t = 30, value_parser = clap::value_parser!(u32).range(1..))]
        idle_gap_secs: u32,
        /// Opaque id of the person who recorded the session, for the
        /// manifest and the dataset card. Left null if not given.
        #[arg(long)]
        contributor_id: Option<String>,
        /// Version of the consent terms the recording was made under.
        #[arg(long)]
        consent_version: Option<String>,
        /// Licence the content is offered under.
        #[arg(long)]
        content_license: Option<String>,
        /// Also write the pre-action frame of every click, drag and
        /// hotkey as a PNG into frames/. Needs ffmpeg on PATH.
        #[arg(long)]
        keyframes: bool,
        /// Stop after this many keyframes.
        #[arg(long, value_name = "N", default_value_t = export::DEFAULT_MAX_KEYFRAMES)]
        max_keyframes: u32,
    },
}

fn main() {
    if let Err(e) = run(Cli::parse()) {
        eprintln!("segcap-sim: {e:#}");
        std::process::exit(1);
    }
}

fn run(cli: Cli) -> anyhow::Result<()> {
    match cli.cmd {
        Cmd::Record {
            data_dir,
            h264,
            aac,
            fps,
            segment_secs,
            realtime,
            loop_secs,
        } => record(RecordArgs {
            data_dir,
            h264,
            aac,
            fps,
            segment_secs,
            realtime,
            loop_secs,
        }),
        Cmd::Recover { data_dir } => {
            let _lock = InstanceLock::acquire(&data_dir)?;
            let journal = open_journal(&data_dir)?;
            let report = recovery::recover(&journal)?;
            print_line(&report_json(&report))
        }
        Cmd::Probe { file } => print_line(&probe_json(&fmp4::probe(&file)?)),
        Cmd::Export {
            data_dir,
            session,
            out,
            include_lost_gaps,
            no_keys,
            no_titles,
            reconstruct_text,
            drag_path_tolerance,
            idle_gap_secs,
            contributor_id,
            consent_version,
            content_license,
            keyframes,
            max_keyframes,
        } => {
            let journal_path = data_dir.join(JOURNAL_FILE_NAME);
            // Opening would create an empty journal in a mistyped directory.
            anyhow::ensure!(
                journal_path.is_file(),
                "no journal at {}",
                journal_path.display()
            );
            // No instance lock: the export only reads sealed segments, so
            // it may run next to a recorder.
            let journal = Journal::open(&journal_path)?;
            let opts = ExportOptions {
                include_lost_gaps,
                no_keys,
                no_titles,
                reconstruct_text,
                drag_path_tolerance_px: drag_path_tolerance,
                idle_gap_hns: i64::from(idle_gap_secs) * HNS_PER_SEC,
                contributor_id,
                consent_version,
                content_license,
                keyframes,
                max_keyframes,
            };
            let m = export::export_session(&journal, session, &out, &opts)?;
            print_line(&json!({
                "out": out,
                "session_id": m.session.session_id,
                "complete": m.complete,
                "clips": m.totals.clips,
                "gaps": m.totals.gaps,
                "frames": m.totals.frames,
                "duration_hns": m.totals.duration_hns,
                "events": m.totals.events,
                "actions": m.totals.actions,
                "episodes": m.totals.episodes,
                "bytes": m.totals.bytes,
            }))
        }
    }
}

struct RecordArgs {
    data_dir: PathBuf,
    h264: PathBuf,
    aac: Option<PathBuf>,
    fps: u32,
    segment_secs: f64,
    realtime: bool,
    loop_secs: Option<f64>,
}

fn record(a: RecordArgs) -> anyhow::Result<()> {
    anyhow::ensure!(
        a.segment_secs.is_finite() && a.segment_secs > 0.0,
        "--segment-secs must be positive"
    );
    // One process per data directory, held until the recording ends.
    let _lock = InstanceLock::acquire(&a.data_dir)?;
    let journal = open_journal(&a.data_dir)?;
    // A real recorder always repairs the previous run before starting, but
    // a recovery failure must never stop it from recording.
    match recovery::recover(&journal) {
        Ok(report) if !report.is_empty() => {
            eprintln!("recovered: {}", report_json(&report));
        }
        Ok(_) => {}
        Err(e) => eprintln!("segcap-sim: crash recovery failed, recording anyway: {e:#}"),
    }

    let input = SimInput::load(&a.h264, a.aac.as_deref(), a.fps)?;
    let frames = match a.loop_secs {
        Some(s) => {
            anyhow::ensure!(s.is_finite() && s > 0.0, "--loop-secs must be positive");
            (s * f64::from(a.fps)).round() as u64
        }
        None => input.video_frames() as u64,
    };

    let session_id = SessionId::new();
    let dir = a.data_dir.join("sessions").join(session_id.to_string());
    let segment_target = (a.segment_secs * HNS_PER_SEC as f64).round() as i64;
    let meta = SessionMeta {
        session_id,
        started_at: rfc3339_now(),
        device_name: std::env::var("COMPUTERNAME")
            .or_else(|_| std::env::var("HOSTNAME"))
            .unwrap_or_else(|_| "segcap-sim".into()),
        os_version: std::env::consts::OS.into(),
        width: input.video.width,
        height: input.video.height,
        fps: a.fps,
        video_codec: VideoCodec::H264,
        encoder_name: "segcap-sim (file replay)".into(),
        hardware_encoder: false,
        audio: input.audio.is_some(),
        input_events: true,
        segment_target_hns: segment_target,
    };
    fsutil::create_dir_all_durable(&dir)?;
    journal.create_session(&meta, &dir)?;
    eprintln!("session {session_id} in {}", dir.display());

    let mut seg = Segmenter::new(
        SegmenterConfig {
            session_id,
            dir,
            segment_target,
            video: input.video.clone(),
            audio: input.audio.clone(),
        },
        journal.clone(),
    )?;

    let start = Instant::now();
    let mut frame = 0u64;
    let mut next_event_frame = 0u64;
    for sample in input.samples(frames) {
        if a.realtime {
            let due = Duration::from_nanos(sample.dts as u64 * 100);
            if let Some(wait) = due.checked_sub(start.elapsed()) {
                std::thread::sleep(wait);
            }
        }
        let video_dts = (sample.track == TrackKind::Video).then_some(sample.dts);
        if let Some(sealed) = seg.push(sample)? {
            print_sealed(&journal, session_id, &sealed)?;
        }
        if let Some(t_hns) = video_dts {
            // A synthetic mouse path, one event every third frame, so the
            // sidecar files carry realistic traffic.
            if frame == next_event_frame {
                next_event_frame += 3;
                let x = (frame * 7 % 1920) as i32;
                seg.push_event(InputEvent {
                    t_hns,
                    kind: InputEventKind::MouseMove { x, y: 540 },
                })?;
            }
            frame += 1;
        }
    }
    if let Some(sealed) = seg.finish()? {
        print_sealed(&journal, session_id, &sealed)?;
    }
    Ok(())
}

fn open_journal(data_dir: &Path) -> anyhow::Result<Journal> {
    Journal::open(&data_dir.join(JOURNAL_FILE_NAME))
}

fn print_sealed(journal: &Journal, id: SessionId, s: &SealedSegment) -> anyhow::Result<()> {
    let row = journal
        .segment(id, s.index)?
        .context("sealed segment missing from journal")?;
    print_line(&json!({
        "session_id": id,
        "index": s.index,
        "path": s.path,
        "events_path": s.events_path,
        "info": row.info,
    }))
}

/// One line, flushed, so a parent process sees it even if we are killed next.
fn print_line(v: &serde_json::Value) -> anyhow::Result<()> {
    let mut out = std::io::stdout().lock();
    writeln!(out, "{v}")?;
    out.flush()?;
    Ok(())
}

fn report_json(r: &RecoveryReport) -> serde_json::Value {
    json!({
        "sessions_interrupted": r.sessions_interrupted,
        "segments_salvaged": r.segments_salvaged.iter()
            .map(|(s, i, b)| json!({"session_id": s, "index": i, "bytes_dropped": b}))
            .collect::<Vec<_>>(),
        "segments_lost": r.segments_lost.iter()
            .map(|(s, i)| json!({"session_id": s, "index": i}))
            .collect::<Vec<_>>(),
        "orphan_files_removed": r.orphan_files_removed,
        "sessions_skipped": r.sessions_skipped.iter()
            .map(|(s, why)| json!({"session_id": s, "reason": why}))
            .collect::<Vec<_>>(),
        "errors": r.errors,
    })
}

fn probe_json(r: &ProbeReport) -> serde_json::Value {
    json!({
        "init_len": r.init_len,
        "fragments": r.fragments,
        "fragment_ranges": r.fragment_ranges,
        "video_samples": r.video_samples,
        "audio_samples": r.audio_samples,
        "complete_len": r.complete_len,
        "duration_hns": r.duration_hns,
        "start_hns": r.start_hns,
        "has_audio": r.has_audio,
        "width": r.width,
        "height": r.height,
    })
}
