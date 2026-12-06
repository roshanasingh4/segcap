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

pub mod auth;
pub mod client;
pub mod proxy;
pub mod throttle;
mod uploader;

pub use client::{
    enroll, ApiClient, ApiError, Enrollment, EventsLostSegment, KeptLostFile, ParkedSession,
    RefusedSegment,
};
pub use tokio_util::sync::CancellationToken;
pub use uploader::{
    completed_parts, set_bulk_read_hook, set_bulk_work_hook, BulkReadHook, BulkWorkHook,
    HostMetrics, UploadLimits, Uploader, UploaderConfig, UploaderHandle, UploaderStats,
    DEFAULT_ABSENCE_GRACE, DEFAULT_ABSENCE_RELOOK, DEFAULT_LOCAL_RETENTION, DEFAULT_PARK_RETRY,
    DEFAULT_PART_SIZE, DEFAULT_PRUNE_INTERVAL, MIN_PART_SIZE,
};
