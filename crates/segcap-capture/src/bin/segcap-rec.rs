//! `segcap-rec`: command-line front end for the capture pipeline.
//!
//! stdout carries machine-readable JSON lines (one per sealed segment, then a
//! summary); human-readable logs go to stderr (`RUST_LOG` controls them).

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use segcap_capture::instance::InstanceGuard;
use segcap_capture::{CaptureMethod, EncoderPreference, MonitorSelector, Recorder, RecorderConfig};
use segcap_core::instance::InstanceLock;
use segcap_core::journal::{Journal, JOURNAL_FILE_NAME};
use segcap_core::model::HNS_PER_SEC;
use segcap_core::redaction::AppRule;
use serde_json::json;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[derive(Parser)]
#[command(
    name = "segcap-rec",
    version,
    about = "Crash-resilient segmented screen recorder (Windows)"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Record the screen (plus system audio and input events) into segments.
    ///
    /// Privacy: by default the recording includes an input event log with
    /// key codes (every key pressed, so typed text can be reconstructed),
    /// mouse activity, and the title of the focused window. Pass --no-input
    /// to log no user input at all (see that flag for what the event file
    /// still holds), or --no-titles to keep the log but leave window
    /// titles out.
    Record(RecordArgs),
    /// Print a JSON description of capture and encoding capabilities.
    Probe,
}

#[derive(clap::Args)]
struct RecordArgs {
    /// Data directory (journal + sessions/). Created if missing.
    #[arg(long)]
    data_dir: PathBuf,
    /// Stop after this many seconds (Ctrl+C also stops cleanly).
    #[arg(long)]
    seconds: f64,
    #[arg(long, default_value_t = 60)]
    fps: u32,
    /// auto | hw | sw
    #[arg(long, default_value = "auto")]
    encoder: EncoderPreference,
    /// auto | wgc | dxgi
    #[arg(long, default_value = "auto")]
    capture: CaptureMethod,
    /// Monitor index as listed by `probe` (default: primary monitor).
    #[arg(long)]
    monitor: Option<usize>,
    /// Record the monitor with this stable id (`stable_id` in the `probe`
    /// output) or GDI device name. Wins over --monitor; fails when no
    /// attached monitor matches.
    #[arg(long)]
    monitor_id: Option<String>,
    /// Keep the requested size and frame rate when only a software encoder
    /// is available (by default it is limited to 1920x1080 at 30 fps).
    #[arg(long)]
    allow_heavy_software: bool,
    /// Video bitrate in bits per second (default: derived from size and fps).
    #[arg(long)]
    bitrate: Option<u32>,
    /// Target segment length in seconds.
    #[arg(long, default_value_t = 4)]
    segment_secs: u32,
    /// Do not record system audio (on by default).
    #[arg(long)]
    no_audio: bool,
    /// Do not log user input. Key code logging (keyboard and mouse) is ON
    /// by default; this turns it off, along with focus tracking and window
    /// titles, and the session is marked `input_events: false`. The event
    /// file next to each segment is still written and still holds context
    /// events that carry no user input: display geometry, workstation lock
    /// and unlock, audio endpoint changes and video gaps.
    #[arg(long)]
    no_input: bool,
    /// Do not capture window titles. Title capture is ON by default; with
    /// this flag focus changes are still recorded, without the titles.
    #[arg(long)]
    no_titles: bool,
    /// Never record this program while it is in front: its window is
    /// black in the video, audio is silent and input is only counted.
    /// `program.exe`, or `program.exe:text` for windows whose title
    /// contains the text. Repeatable; adds to the built-in list (see
    /// docs/privacy.md).
    #[arg(long, value_name = "RULE")]
    block: Vec<String>,
    /// Record only these programs; everything else is treated like a
    /// blocked program. Same form as --block. Repeatable.
    #[arg(long, value_name = "RULE")]
    allow: Vec<String>,
}

fn emit(v: serde_json::Value) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{v}");
    let _ = out.flush();
}

static INTERRUPTED: AtomicBool = AtomicBool::new(false);

#[cfg(windows)]
fn install_ctrl_c() {
    use windows::core::BOOL;
    use windows::Win32::System::Console::SetConsoleCtrlHandler;
    unsafe extern "system" fn handler(_ctrl: u32) -> BOOL {
        INTERRUPTED.store(true, Ordering::SeqCst);
        true.into()
    }
    // SAFETY: registers a static handler that only touches an atomic.
    if let Err(e) = unsafe { SetConsoleCtrlHandler(Some(handler), true) } {
        tracing::warn!(error = %e, "SetConsoleCtrlHandler failed; Ctrl+C will not stop cleanly");
    }
}

#[cfg(not(windows))]
fn install_ctrl_c() {}

fn file_len(p: &Path) -> Option<u64> {
    std::fs::metadata(p).ok().map(|m| m.len())
}

fn record(args: RecordArgs) -> Result<bool> {
    std::fs::create_dir_all(&args.data_dir)
        .with_context(|| format!("creating data directory {}", args.data_dir.display()))?;
    // Exclusive before recovery: two recorders must never repair or write
    // the same journal concurrently.
    let _guard = InstanceGuard::acquire(&args.data_dir)?;
    // The lock file is what the other segcap tools honour (`segcap-sim
    // recover` takes it too), so hold it for the life of the process as
    // well: recovery must never run against a live recorder.
    let _lock = InstanceLock::acquire(&args.data_dir)
        .with_context(|| format!("locking data directory {}", args.data_dir.display()))?;
    let journal_path = args.data_dir.join(JOURNAL_FILE_NAME);
    let journal = Journal::open(&journal_path)
        .with_context(|| format!("opening journal {}", journal_path.display()))?;

    let report = segcap_core::recovery::recover(&journal).context("crash recovery")?;
    emit(json!({
        "event": "recovery",
        "sessions_interrupted": report.sessions_interrupted.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
        "segments_salvaged": report.segments_salvaged.iter().map(|(s, i, dropped)| json!({"session": s.to_string(), "index": i, "bytes_dropped": dropped})).collect::<Vec<_>>(),
        "segments_lost": report.segments_lost.iter().map(|(s, i)| json!({"session": s.to_string(), "index": i})).collect::<Vec<_>>(),
        "orphan_files_removed": report.orphan_files_removed,
        "sessions_skipped": report.sessions_skipped.iter().map(|(s, why)| json!({"session": s.to_string(), "reason": why})).collect::<Vec<_>>(),
        "errors": report.errors,
    }));

    let mut cfg = RecorderConfig::new(&args.data_dir, journal);
    cfg.fps = args.fps;
    cfg.encoder_pref = args.encoder;
    cfg.capture_method = args.capture;
    cfg.monitor = args.monitor.map(MonitorSelector::Index).unwrap_or_default();
    cfg.monitor_id = args.monitor_id;
    cfg.allow_heavy_software_encode = args.allow_heavy_software;
    cfg.bitrate = args.bitrate;
    cfg.segment_target = args.segment_secs as i64 * HNS_PER_SEC;
    cfg.audio = !args.no_audio;
    cfg.input_events = !args.no_input;
    cfg.capture_window_titles = !args.no_titles;
    cfg.redaction
        .blocklist
        .extend(args.block.iter().map(|r| AppRule::parse(r)));
    cfg.redaction.allow_only = !args.allow.is_empty();
    cfg.redaction.allowlist = args.allow.iter().map(|r| AppRule::parse(r)).collect();
    cfg.on_sealed = Some(Box::new(|s| {
        emit(json!({
            "event": "segment_sealed",
            "index": s.index,
            "path": s.path,
            "events_path": s.events_path,
            "size_bytes": file_len(&s.path),
            "events_bytes": file_len(&s.events_path),
        }));
    }));

    install_ctrl_c();
    let handle = Recorder::start(cfg)?;
    emit(json!({
        "event": "started",
        "session_id": handle.session_id().to_string(),
        "session_dir": handle.session_dir(),
        "geometry": handle.geometry(),
        "stats": handle.stats(),
    }));
    let deadline = Instant::now() + Duration::from_secs_f64(args.seconds.max(0.0));
    let mut next_log = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !INTERRUPTED.load(Ordering::SeqCst) && !handle.is_failed() {
        std::thread::sleep(Duration::from_millis(100));
        if Instant::now() >= next_log {
            next_log += Duration::from_secs(5);
            let s = handle.stats();
            tracing::info!(
                captured = s.frames_captured,
                encoded = s.frames_encoded,
                dropped = s.frames_dropped,
                duplicated = s.frames_duplicated,
                skipped = s.slots_skipped,
                segments = s.segments_sealed,
                cpu = ?s.process_cpu_percent.map(|c| (c * 10.0).round() / 10.0),
                "progress"
            );
        }
    }
    if INTERRUPTED.load(Ordering::SeqCst) {
        tracing::info!("interrupted; stopping cleanly");
    }
    let summary = handle.stop()?;
    // A session that ended on its own (even for a restartable reason such
    // as a suspend) did not do what was asked: record for the whole time.
    let ok = summary.stop_reason == segcap_capture::StopReason::Requested
        && summary.error.is_none()
        && !summary.segments.is_empty();
    emit(json!({
        "event": "summary",
        "ok": ok,
        "stop_reason": summary.stop_reason,
        "restartable": summary.restartable,
        "geometry": summary.geometry,
        "summary": summary,
    }));
    Ok(ok)
}

fn main() {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        // Colours only on a terminal: a file or a pipe gets plain text.
        .with_ansi(std::io::stderr().is_terminal())
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    let cli = Cli::parse();
    let result = match cli.cmd {
        Cmd::Probe => segcap_capture::probe::probe().map(|v| {
            println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
            true
        }),
        Cmd::Record(args) => record(args),
    };
    match result {
        Ok(true) => {}
        Ok(false) => std::process::exit(1),
        Err(e) => {
            eprintln!("segcap-rec: error: {e:#}");
            emit(json!({ "event": "error", "error": format!("{e:#}") }));
            std::process::exit(2);
        }
    }
}
