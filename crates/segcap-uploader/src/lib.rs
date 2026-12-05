//! Resumable uploader for segcap.
//!
//! Drives every sealed segment in the local [`Journal`](segcap_core::journal::Journal)
//! to `verified` on the server: registers sessions, forwards session state
//! and client events, uploads segments through presigned multipart URLs
//! (resuming from the last journaled part after a crash), and polls the
//! server's verification. See `docs/api.md` for the protocol.
//!
//! ```no_run
//! # async fn demo(journal: segcap_core::journal::Journal) -> anyhow::Result<()> {
//! use segcap_uploader::{Uploader, UploaderConfig};
//! use tokio_util::sync::CancellationToken;
//!
//! let uploader = Uploader::new(UploaderConfig::new("https://segcap.example.com", "sct_...", journal))?;
//! let handle = uploader.handle(); // notify() on segment seal, stats() for the UI
//! let shutdown = CancellationToken::new();
//! let task = tokio::spawn(uploader.run(shutdown.clone()));
//! handle.notify();
//! shutdown.cancel();
//! task.await??;
//! # Ok(()) }
//! ```

pub mod client;
pub mod throttle;
mod uploader;

pub use client::{enroll, ApiClient, ApiError, Enrollment};
pub use tokio_util::sync::CancellationToken;
pub use uploader::{
    completed_parts, HostMetrics, Uploader, UploaderConfig, UploaderHandle, UploaderStats,
    DEFAULT_PART_SIZE, MIN_PART_SIZE,
};
