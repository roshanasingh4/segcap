//! Crash recovery, run once at startup before recording or uploading.
//!
//! CONTRACT:
//! For every session still in `Recording` (the process died mid-session):
//! - each segment in `Recording` is salvaged with `fmp4::salvage`: the file
//!   is truncated to its last complete fragment and sealed with
//!   `recovered = true`; if nothing playable remains it is marked `Lost`
//!   and the file deleted. Its events sidecar is truncated to the last
//!   complete line.
//! - the session becomes `Interrupted` and a `crash_recovered` event is
//!   logged, plus one `segment_lost` event per lost segment with detail
//!   `{"index": n, "reason": "..."}` (forwarded to the server by the uploader).
//!
//! Sealed segments whose file is missing are marked `Lost` the same way.
//! Files in a session dir that match the segcap naming pattern but are
//! unknown to the journal are deleted; any other file is left alone.
//! Segments already sealed or uploading are left for the uploader to resume.
//! The caller must hold the single-instance lock: recovery truncates files
//! and must never run against a live recorder.

use crate::journal::Journal;
use crate::model::{SegmentIndex, SessionId};

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RecoveryReport {
    pub sessions_interrupted: Vec<SessionId>,
    pub segments_salvaged: Vec<(SessionId, SegmentIndex, u64 /* bytes dropped */)>,
    pub segments_lost: Vec<(SessionId, SegmentIndex)>,
    pub orphan_files_removed: usize,
}

pub fn recover(_journal: &Journal) -> anyhow::Result<RecoveryReport> {
    todo!("implemented by core agent")
}
