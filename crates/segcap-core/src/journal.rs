//! Durable local record of every session and segment, in SQLite (WAL mode).
//! The journal is the single source of truth for crash recovery and for the
//! uploader. File operations always happen in this order:
//!   1. journal row inserted (`recording`)  2. file written
//!   3. file fsynced + hashed               4. journal updated (`sealed`)
//!
//! The connection runs with `synchronous=FULL`, so after any crash the journal never points at a segment it thinks is
//! sealed but whose bytes are not on disk, and never loses a `begin_segment`
//! row for a file that exists.
//!
//! CONTRACT (used by segmenter, recovery, uploader, app; keep stable):

use crate::model::{SegmentIndex, SegmentInfo, SegmentState, SessionId, SessionMeta, SessionState};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentRow {
    pub session_id: SessionId,
    pub index: SegmentIndex,
    pub state: SegmentState,
    pub path: PathBuf,
    pub events_path: PathBuf,
    /// Present once sealed.
    pub info: Option<SegmentInfo>,
    /// Multipart upload id assigned by the server, once uploading.
    pub upload_id: Option<String>,
    pub attempts: u32,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartRow {
    pub part_number: u32,
    pub etag: String,
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SessionRow {
    pub meta: SessionMeta,
    pub state: SessionState,
    pub dir: PathBuf,
    /// Set when the server has acknowledged the session.
    pub registered: bool,
}

/// Cheaply cloneable handle; internally an `Arc<Mutex<rusqlite::Connection>>`
/// so the segmenter thread and the uploader task can share one journal.
#[derive(Clone)]
pub struct Journal {
    _private: (),
}

impl Journal {
    pub fn open(_path: &Path) -> anyhow::Result<Self> {
        todo!()
    }
    pub fn create_session(&self, _meta: &SessionMeta, _dir: &Path) -> anyhow::Result<()> {
        todo!()
    }
    pub fn set_session_state(&self, _id: SessionId, _state: SessionState) -> anyhow::Result<()> {
        todo!()
    }
    pub fn mark_session_registered(&self, _id: SessionId) -> anyhow::Result<()> {
        todo!()
    }
    pub fn session(&self, _id: SessionId) -> anyhow::Result<Option<SessionRow>> {
        todo!()
    }
    pub fn sessions(&self) -> anyhow::Result<Vec<SessionRow>> {
        todo!()
    }
    pub fn begin_segment(
        &self,
        _id: SessionId,
        _index: SegmentIndex,
        _path: &Path,
        _events_path: &Path,
    ) -> anyhow::Result<()> {
        todo!()
    }
    pub fn seal_segment(&self, _info: &SegmentInfo) -> anyhow::Result<()> {
        todo!()
    }
    pub fn mark_lost(
        &self,
        _id: SessionId,
        _index: SegmentIndex,
        _reason: &str,
    ) -> anyhow::Result<()> {
        todo!()
    }
    pub fn start_upload(
        &self,
        _id: SessionId,
        _index: SegmentIndex,
        _upload_id: &str,
    ) -> anyhow::Result<()> {
        todo!()
    }
    pub fn record_part(
        &self,
        _id: SessionId,
        _index: SegmentIndex,
        _part: &PartRow,
    ) -> anyhow::Result<()> {
        todo!()
    }
    pub fn parts(&self, _id: SessionId, _index: SegmentIndex) -> anyhow::Result<Vec<PartRow>> {
        todo!()
    }
    pub fn mark_uploaded(&self, _id: SessionId, _index: SegmentIndex) -> anyhow::Result<()> {
        todo!()
    }
    pub fn mark_verified(&self, _id: SessionId, _index: SegmentIndex) -> anyhow::Result<()> {
        todo!()
    }
    /// Upload failed hard (e.g. upload id expired): back to `sealed`, parts cleared.
    pub fn reset_upload(
        &self,
        _id: SessionId,
        _index: SegmentIndex,
        _error: &str,
    ) -> anyhow::Result<()> {
        todo!()
    }
    pub fn record_attempt_error(
        &self,
        _id: SessionId,
        _index: SegmentIndex,
        _error: &str,
    ) -> anyhow::Result<()> {
        todo!()
    }
    pub fn segment(
        &self,
        _id: SessionId,
        _index: SegmentIndex,
    ) -> anyhow::Result<Option<SegmentRow>> {
        todo!()
    }
    pub fn segments(&self, _id: SessionId) -> anyhow::Result<Vec<SegmentRow>> {
        todo!()
    }
    /// Segments in `sealed`, `uploading` or `uploaded`, oldest first, across all sessions.
    pub fn pending_uploads(&self) -> anyhow::Result<Vec<SegmentRow>> {
        todo!()
    }
    /// Append a client-side event (crash recovered, encoder fallback, ...) to
    /// forward to the server. Returns its id.
    pub fn log_event(
        &self,
        _id: SessionId,
        _kind: &str,
        _detail: &serde_json::Value,
    ) -> anyhow::Result<i64> {
        todo!()
    }
    pub fn unsent_events(
        &self,
    ) -> anyhow::Result<Vec<(i64, SessionId, String, serde_json::Value)>> {
        todo!()
    }
    pub fn mark_event_sent(&self, _event_id: i64) -> anyhow::Result<()> {
        todo!()
    }
}
