//! `segcap-bench`: measure what recording costs this machine.
//!
//! Samples the system for `--seconds` without the recorder, then for the
//! same time with it, and prints the comparison. `bench.json` and `bench.md`
//! are written to `--out`. Progress and logs go to stderr.
//!
//! Exit codes: 0 success, 1 the benchmark could not run (bad arguments,
//! output not writable, interrupted, not Windows), 2 the recorder failed,
//! 3 most of the recording was redacted (black frames), so there is
//! nothing to report.

use anyhow::{bail, Context, Result};
use clap::Parser;
use segcap_capture::bench::{self, BenchOptions, Load, Report};
use segcap_capture::EncoderPreference;
use std::io::IsTerminal;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Parser)]
#[command(
    name = "segcap-bench",
    version,
    about = "Overhead benchmark for the segcap recorder: baseline vs recording (Windows)"
)]
struct Cli {
    /// Length of each phase (baseline, then recording) in seconds.
    #[arg(long)]
    seconds: Option<f64>,
    /// Recording frame rate.
    #[arg(long, default_value_t = 60)]
    fps: u32,
    /// auto | hw | sw
    #[arg(long, default_value = "auto")]
    encoder: EncoderPreference,
    /// none: record whatever is on screen. ui: a full-screen animated window
    /// (click it to close it). cpu: that window plus worker threads at a
    /// fixed duty cycle.
    #[arg(long, default_value = "none")]
    load: Load,
    /// Directory for bench.json, bench.md and the temporary recording.
    #[arg(long, default_value = "segcap-bench-out")]
    out: PathBuf,
    /// Print the report as one JSON object instead of the table.
    #[arg(long)]
    json: bool,
    /// Keep the recorded segments (deleted by default). They include the
    /// input event log unless --no-input is given.
    #[arg(long)]
    keep: bool,
    /// Sampling interval in milliseconds.
    #[arg(long, default_value_t = 500)]
    interval_ms: u64,
    /// Do not record system audio (the recorder records it by default).
    #[arg(long)]
    no_audio: bool,
    /// Do not log user input (the recorder logs it by default, which
    /// installs low-level keyboard and mouse hooks). Context events that
    /// carry no user input (display geometry, lock and unlock, audio
    /// endpoint changes, video gaps) are still written.
    #[arg(long)]
    no_input: bool,
    /// Internal: run the synthetic workload (used by --load).
    #[arg(long, hide = true, value_name = "KIND")]
    load_child: Option<Load>,
    #[arg(long, hide = true, default_value_t = 600.0)]
    load_child_max_secs: f64,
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
        tracing::warn!(error = %e, "SetConsoleCtrlHandler failed; Ctrl+C will not clean up");
    }
}

#[cfg(not(windows))]
fn install_ctrl_c() {
    // Nothing to interrupt: the benchmark does not run on this platform.
    let _ = INTERRUPTED.load(Ordering::SeqCst);
}

fn options(cli: &Cli) -> Result<BenchOptions> {
    let seconds = cli
        .seconds
        .context("--seconds is required (for example --seconds 60)")?;
    if !(1.0..=86_400.0).contains(&seconds) {
        bail!("--seconds must be between 1 and 86400, got {seconds}");
    }
    if !(100..=10_000).contains(&cli.interval_ms) {
        bail!(
            "--interval-ms must be between 100 and 10000, got {}",
            cli.interval_ms
        );
    }
    if seconds * 1000.0 < cli.interval_ms as f64 * 4.0 {
        bail!(
            "--seconds {seconds} is too short for a {} ms sampling interval (at least 4 samples per phase are needed)",
            cli.interval_ms
        );
    }
    if !(1..=240).contains(&cli.fps) {
        bail!("--fps must be between 1 and 240, got {}", cli.fps);
    }
    Ok(BenchOptions {
        seconds,
        fps: cli.fps,
        encoder: cli.encoder,
        load: cli.load,
        out: cli.out.clone(),
        keep: cli.keep,
        interval_ms: cli.interval_ms,
        audio: !cli.no_audio,
        input_events: !cli.no_input,
    })
}

fn write_outputs(report: &Report, opts: &BenchOptions) -> Result<()> {
    std::fs::create_dir_all(&opts.out)
        .with_context(|| format!("creating output directory {}", opts.out.display()))?;
    for (name, body) in [
        ("bench.json", report.to_json()? + "\n"),
        ("bench.md", report.render_markdown()),
    ] {
        let path = opts.out.join(name);
        std::fs::write(&path, body).with_context(|| format!("writing {}", path.display()))?;
        eprintln!("segcap-bench: wrote {}", path.display());
    }
    Ok(())
}

fn main() {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        // Colours only on a terminal: a file or a pipe gets plain text.
        .with_ansi(std::io::stderr().is_terminal())
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .init();
    let cli = Cli::parse();

    if let Some(kind) = cli.load_child {
        if let Err(e) = bench::load::child_main(kind, cli.load_child_max_secs) {
            eprintln!("segcap-bench: load: error: {e:#}");
            std::process::exit(1);
        }
        return;
    }

    if !cfg!(windows) {
        eprintln!(
            "segcap-bench: recording is Windows only (Windows 10 version 1903 or later); nothing was measured on this platform"
        );
        std::process::exit(1);
    }

    let opts = match options(&cli) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("segcap-bench: error: {e:#}");
            std::process::exit(1);
        }
    };
    install_ctrl_c();
    let report = match bench::run(&opts, &INTERRUPTED) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("segcap-bench: error: {e:#}");
            let recorder_failed = e.downcast_ref::<bench::RecorderFailure>().is_some();
            std::process::exit(if recorder_failed { 2 } else { 1 });
        }
    };
    if report.recorder.mostly_redacted() {
        // No table, no bench.json, no bench.md: numbers from black frames
        // must not be mistaken for what recording costs.
        eprintln!(
            "segcap-bench: error: {}",
            bench::mostly_redacted_message(&report.recorder)
        );
        std::process::exit(3);
    }
    let printed = if cli.json {
        report.to_json().map(|j| println!("{j}"))
    } else {
        print!("{}", report.render_text());
        Ok(())
    };
    if let Err(e) = printed.and_then(|()| write_outputs(&report, &opts)) {
        eprintln!("segcap-bench: error: {e:#}");
        std::process::exit(1);
    }
}
