//! Turns a stream of encoded samples into crash-safe segment files.
//!
//! CONTRACT (used by segcap-capture and the simulator; keep signatures stable):
//! - `Segmenter::new` takes the session dir, an open `Journal`, track configs.
//! - `push` accepts samples in roughly increasing dts order per track
//!   (video and audio may interleave arbitrarily; the segmenter buffers audio
//!   so each fragment carries the audio that overlaps its video span).
//! - A new segment starts at the first video keyframe at or after
//!   `segment_target` since the current segment began. A new fragment
//!   (moof+mdat) starts at every video keyframe, so a crash loses at most one
//!   GOP. Encoders are configured with GOP = 1 second.
//! - Every completed fragment is written and flushed before `push` returns,
//!   so a killed process leaves a file truncatable to its last full fragment.
//! - `push_event` appends an input event to the current segment's sidecar.
//! - `finish` seals the last segment and marks the session `Stopped`.

use crate::journal::Journal;
use crate::media::{AudioTrackConfig, EncodedSample, VideoTrackConfig};
use crate::model::{Hns, InputEvent, SegmentIndex, SessionId};
use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct SegmenterConfig {
    pub session_id: SessionId,
    pub dir: PathBuf,
    pub segment_target: Hns,
    pub video: VideoTrackConfig,
    pub audio: Option<AudioTrackConfig>,
}

/// Emitted whenever a segment is sealed, so the uploader can start at once.
#[derive(Debug, Clone)]
pub struct SealedSegment {
    pub index: SegmentIndex,
    pub path: PathBuf,
    pub events_path: PathBuf,
}

pub struct Segmenter {
    _private: (),
}

impl Segmenter {
    pub fn new(_cfg: SegmenterConfig, _journal: Journal) -> anyhow::Result<Self> {
        todo!("implemented by core agent")
    }

    /// Returns `Some` when this push sealed a segment.
    pub fn push(&mut self, _sample: EncodedSample) -> anyhow::Result<Option<SealedSegment>> {
        todo!()
    }

    pub fn push_event(&mut self, _event: InputEvent) -> anyhow::Result<()> {
        todo!()
    }

    /// Seal the open segment and mark the session stopped.
    pub fn finish(self) -> anyhow::Result<Option<SealedSegment>> {
        todo!()
    }
}
