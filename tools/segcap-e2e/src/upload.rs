//! The uploader as a process: `segcap-uploader` over the journal of a
//! recorder's data directory, exactly as the tray app runs it, until a
//! stop file appears (a clean shutdown) or the process is killed (what the
//! chaos scenarios do).
//!
//! The recorder is another process here, so nothing tells this one when a
//! segment is sealed: it wakes the uploader twice a second instead, which
//! makes it look at the journal again.

use crate::emit;
use anyhow::Context;
use segcap_core::journal::{Journal, JOURNAL_FILE_NAME};
use segcap_uploader::{CancellationToken, Uploader, UploaderConfig};
use serde_json::json;
use std::path::PathBuf;
use std::time::Duration;

#[derive(clap::Args)]
pub struct Args {
    /// The recorder's data directory (journal and sessions/).
    #[arg(long)]
    data_dir: PathBuf,
    /// Base URL of the server.
    #[arg(long)]
    server: String,
    /// Device token from enrolment. Without it the token is read from
    /// the environment variable SEGCAP_E2E_DEVICE_TOKEN, where it does
    /// not show in a process list.
    #[arg(long)]
    token: Option<String>,
    /// The device's id on the server, if known.
    #[arg(long)]
    device_id: Option<String>,
    /// Upload bandwidth limit in bytes per second (0: none).
    #[arg(long, default_value_t = 0)]
    bandwidth: u64,
    /// Segments uploaded at once.
    #[arg(long, default_value_t = 2)]
    max_concurrent: usize,
    /// Stop cleanly once this file exists.
    #[arg(long)]
    stop_file: Option<PathBuf>,
}

pub async fn run(a: Args) -> anyhow::Result<bool> {
    let journal_path = a.data_dir.join(JOURNAL_FILE_NAME);
    std::fs::create_dir_all(&a.data_dir)
        .with_context(|| format!("create {}", a.data_dir.display()))?;
    let journal = Journal::open(&journal_path)
        .with_context(|| format!("open journal {}", journal_path.display()))?;
    let token = match a.token.clone() {
        Some(t) => t,
        None => std::env::var("SEGCAP_E2E_DEVICE_TOKEN")
            .context("no --token and no SEGCAP_E2E_DEVICE_TOKEN")?,
    };
    let mut cfg = UploaderConfig::new(a.server.clone(), token, journal);
    cfg.device_id = a.device_id.clone();
    cfg.max_concurrent_segments = a.max_concurrent.max(1);
    cfg.bandwidth_limit_bytes_per_sec = (a.bandwidth > 0).then_some(a.bandwidth);
    // The driver compares local files with what the server holds, and the
    // dataset export reads them: nothing is pruned.
    cfg.local_retention = None;
    let uploader = Uploader::new(cfg)?;
    let handle = uploader.handle();
    let stats = handle.stats();
    let shutdown = CancellationToken::new();
    let mut task = tokio::spawn(uploader.run(shutdown.clone()));
    emit(json!({"event": "started", "pid": std::process::id()}));

    let mut tick = tokio::time::interval(Duration::from_millis(500));
    let mut last = None;
    let result = loop {
        tokio::select! {
            r = &mut task => break r,
            _ = tokio::signal::ctrl_c() => {
                shutdown.cancel();
                break (&mut task).await;
            }
            _ = tick.tick() => {
                if a.stop_file.as_ref().is_some_and(|f| f.exists()) {
                    shutdown.cancel();
                    break (&mut task).await;
                }
                handle.notify();
                let s = stats.borrow().clone();
                let line = json!({
                    "event": "stats",
                    "backlog_segments": s.backlog_segments,
                    "backlog_bytes": s.backlog_bytes,
                    "bytes_uploaded": s.bytes_uploaded,
                    "in_flight_segments": s.in_flight_segments,
                    "verified_segments": s.verified_segments,
                    "last_error": s.last_error,
                    "parked_sessions": s.parked_sessions.len(),
                    "refused_segments": s.refused_segments.len(),
                });
                // Only changes: the log of a long run stays readable.
                if last.as_ref() != Some(&line) {
                    emit(line.clone());
                    last = Some(line);
                }
            }
        }
    };
    let s = stats.borrow().clone();
    emit(
        json!({"event": "stopped", "verified_segments": s.verified_segments,
                "bytes_uploaded": s.bytes_uploaded, "backlog_segments": s.backlog_segments}),
    );
    result.context("uploader task")??;
    Ok(true)
}
