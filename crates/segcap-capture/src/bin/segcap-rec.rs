//! `segcap-rec`: command-line front end for the capture pipeline.
//!
//! stdout carries machine-readable JSON lines (one per sealed segment, then a
//! summary); human-readable logs go to stderr (`RUST_LOG` controls them).

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use segcap_capture::instance::InstanceGuard;
use segcap_capture::{CaptureMethod, EncoderPreference, MonitorSelector, Recorder, RecorderConfig};
use segcap_core::journal::Journal;
use segcap_core::model::HNS_PER_SEC;
use serde_json::json;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// File name of the journal inside the data directory. Must stay identical
/// to the name the other segcap tools use for the same data directory; it is
/// meant to be replaced by the shared constant from `segcap_core::journal`
/// once that exists.
const JOURNAL_FILE: &str = "journal.sqlite3";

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
    /// Video bitrate in bits per second (default: derived from size and fps).
    #[arg(long)]
    bitrate: Option<u32>,
    /// Target segment length in seconds.
    #[arg(long, default_value_t = 10)]
    segment_secs: u32,
    #[arg(long)]
    no_audio: bool,
    #[arg(long)]
    no_input: bool,
    /// Record focus changes without window titles.
    #[arg(long)]
    no_titles: bool,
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
    let journal_path = args.data_dir.join(JOURNAL_FILE);
    let journal = Journal::open(&journal_path)
        .with_context(|| format!("opening journal {}", journal_path.display()))?;

    let report = segcap_core::recovery::recover(&journal).context("crash recovery")?;
    emit(json!({
        "event": "recovery",
        "sessions_interrupted": report.sessions_interrupted.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
        "segments_salvaged": report.segments_salvaged.iter().map(|(s, i, dropped)| json!({"session": s.to_string(), "index": i, "bytes_dropped": dropped})).collect::<Vec<_>>(),
        "segments_lost": report.segments_lost.iter().map(|(s, i)| json!({"session": s.to_string(), "index": i})).collect::<Vec<_>>(),
        "orphan_files_removed": report.orphan_files_removed,
    }));

    let mut cfg = RecorderConfig::new(&args.data_dir, journal);
    cfg.fps = args.fps;
    cfg.encoder_pref = args.encoder;
    cfg.capture_method = args.capture;
    cfg.monitor = args.monitor.map(MonitorSelector::Index).unwrap_or_default();
    cfg.bitrate = args.bitrate;
    cfg.segment_target = args.segment_secs as i64 * HNS_PER_SEC;
    cfg.audio = !args.no_audio;
    cfg.input_events = !args.no_input;
    cfg.capture_window_titles = !args.no_titles;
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
    let ok = summary.error.is_none() && !summary.segments.is_empty();
    emit(json!({ "event": "summary", "ok": ok, "summary": summary }));
    Ok(ok)
}

fn main() {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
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
