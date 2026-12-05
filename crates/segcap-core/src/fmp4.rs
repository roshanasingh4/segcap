//! Fragmented MP4 (ISO BMFF) writer and parser.
//!
//! Each segment file is self-contained and playable on its own:
//!   ftyp + moov(mvhd, trak video [+ trak audio], mvex) + N x (moof + mdat)
//! One fragment per video GOP. Video timescale 90000, audio timescale =
//! sample rate. Brands: iso6, cmfc, mp41 (CMAF-compatible, so the server
//! can serve segments in HLS with EXT-X-MAP byte ranges).
//!
//! CONTRACT (used by segmenter, recovery and the server's verifier):

use crate::media::{AudioTrackConfig, EncodedSample, VideoTrackConfig};
use std::path::Path;

/// Result of scanning a segment file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeReport {
    /// Byte length of ftyp+moov.
    pub init_len: u64,
    pub fragments: u32,
    pub video_samples: u32,
    pub audio_samples: u32,
    /// Byte offset just past the last complete moof+mdat pair.
    pub complete_len: u64,
    /// Duration covered by complete fragments, HNS (video track).
    pub duration_hns: i64,
    /// Base decode time of the first fragment, HNS (video track).
    pub start_hns: i64,
    pub has_audio: bool,
    pub width: u32,
    pub height: u32,
}

/// Writes one segment file. Not thread-safe; owned by the segmenter.
pub struct Fmp4Writer {
    _private: (),
}

impl Fmp4Writer {
    pub fn create(
        _path: &Path,
        _video: &VideoTrackConfig,
        _audio: Option<&AudioTrackConfig>,
    ) -> anyhow::Result<Self> {
        todo!()
    }
    /// Write one fragment containing these samples (video GOP + overlapping audio).
    /// Flushes to the OS before returning.
    pub fn write_fragment(&mut self, _samples: &[EncodedSample]) -> anyhow::Result<()> {
        todo!()
    }
    /// fsync and close. Returns file size.
    pub fn finish(self) -> anyhow::Result<u64> {
        todo!()
    }
}

/// Parse a segment (possibly truncated by a crash) and describe what is complete.
pub fn probe(_path: &Path) -> anyhow::Result<ProbeReport> {
    todo!()
}

/// Truncate a crashed segment to its last complete fragment. Returns the
/// report for the salvaged file, or `None` if not even one fragment survived.
pub fn salvage(_path: &Path) -> anyhow::Result<Option<ProbeReport>> {
    todo!()
}
