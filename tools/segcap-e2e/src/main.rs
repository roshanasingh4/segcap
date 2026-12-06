//! `segcap-e2e`: the pieces the end-to-end, chaos and load jobs need next
//! to the real binaries (`segcap-server`, `segcap-rec`, `segcap-sim`).
//!
//! - `store`: an S3-compatible object store over a local directory (the
//!   one the server's integration tests use, as a process of its own), with
//!   an access log on stdout and faults that a test can arm through files.
//! - `upload`: the real uploader (`segcap-uploader`) over a recorder's data
//!   directory, as a process that can be killed and started again. The
//!   tray app runs the same uploader in its own process.
//! - `load`: simulated devices that each enrol and upload small sessions
//!   through the real API client, with every request timed.
//!
//! Nothing here is part of the product. `scripts/e2e/segcap_e2e.py` drives
//! it; `docs/testing.md` says what each scenario proves.

mod load;
mod store;
mod upload;

use clap::{Parser, Subcommand};
use std::io::IsTerminal;

#[derive(Parser)]
#[command(name = "segcap-e2e", version, about = "End-to-end test helpers")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Serve an S3-compatible store from a local directory.
    Store(store::Args),
    /// Run the uploader over a data directory until told to stop.
    Upload(upload::Args),
    /// Simulated devices uploading small sessions at once.
    Load(load::Args),
}

/// One JSON line on stdout, flushed: the driver reads them as they come.
pub fn emit(v: serde_json::Value) {
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{v}");
    let _ = out.flush();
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
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let result = runtime.block_on(async {
        match Cli::parse().cmd {
            Cmd::Store(a) => store::run(a).await,
            Cmd::Upload(a) => upload::run(a).await,
            Cmd::Load(a) => load::run(a).await,
        }
    });
    match result {
        Ok(true) => {}
        Ok(false) => std::process::exit(1),
        Err(e) => {
            eprintln!("segcap-e2e: error: {e:#}");
            std::process::exit(2);
        }
    }
}
