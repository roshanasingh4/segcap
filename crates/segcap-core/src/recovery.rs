//! Crash recovery, run once at startup before recording or uploading.
//!
//! CONTRACT:
//! For every session still in `Recording` (the process died mid-session):
//! - each segment in `Recording` is salvaged with `fmp4::salvage`: the file
//!   is truncated to its last complete fragment and sealed with
//!   `recovered = true`; if nothing playable remains it is marked `Lost`
//!   and the file deleted.
//! - the session becomes `Interrupted` and a `crash_recovered` event is logged
//!   (forwarded to the server by the uploader).
//! Files in a session dir that the journal does not know are deleted.
//! Segments already sealed/uploading are left for the uploader to resume.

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
