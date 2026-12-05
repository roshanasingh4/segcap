//! Encoded media handed from the capture pipeline to the segmenter.
//! Platform-neutral: the Windows pipeline produces these, tests and the
//! simulator produce them from files.

use crate::model::Hns;

/// Static description of the H.264 video track.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoTrackConfig {
    pub width: u32,
    pub height: u32,
    /// Nominal frame rate, used for the timescale and default durations.
    pub fps: u32,
    /// Raw SPS NAL unit, without start code or length prefix.
    pub sps: Vec<u8>,
    /// Raw PPS NAL unit, without start code or length prefix.
    pub pps: Vec<u8>,
}

/// Static description of the AAC-LC audio track.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioTrackConfig {
    pub sample_rate: u32,
    pub channels: u16,
    /// MPEG-4 AudioSpecificConfig (usually 2 bytes for AAC-LC).
    pub audio_specific_config: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackKind {
    Video,
    Audio,
}

/// One encoded access unit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedSample {
    pub track: TrackKind,
    /// Presentation timestamp on the session clock (HNS since session start).
    pub pts: Hns,
    /// Decode timestamp. Equal to `pts` when the encoder emits no B-frames,
    /// which is how segcap configures encoders (low latency, no reordering).
    pub dts: Hns,
    /// Duration in HNS. May be 0 if unknown; the muxer then derives it from
    /// the next sample's dts.
    pub duration: Hns,
    /// True for IDR frames. Audio samples are always sync samples.
    pub keyframe: bool,
    /// Video: AVCC format (4-byte big-endian length prefix per NAL), with
    /// SPS/PPS/AUD NALs stripped. Audio: one raw AAC frame (no ADTS header).
    pub data: Vec<u8>,
}

/// Convert Annex B (start-code delimited) H.264 into AVCC length-prefixed
/// NAL units, dropping parameter sets (7, 8) and access unit delimiters (9).
/// Returns the AVCC payload plus any SPS/PPS found, so the encoder side can
/// learn its parameter sets from the first keyframe.
pub fn annexb_to_avcc(input: &[u8]) -> (Vec<u8>, Option<Vec<u8>>, Option<Vec<u8>>) {
    let mut out = Vec::with_capacity(input.len() + 16);
    let mut sps = None;
    let mut pps = None;
    for nal in split_annexb(input) {
        if nal.is_empty() {
            continue;
        }
        match nal[0] & 0x1f {
            7 => sps = Some(nal.to_vec()),
            8 => pps = Some(nal.to_vec()),
            9 => {}
            _ => {
                out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
                out.extend_from_slice(nal);
            }
        }
    }
    (out, sps, pps)
}

/// Iterate NAL units in an Annex B byte stream (3- or 4-byte start codes).
pub fn split_annexb(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut nals = Vec::with_capacity(starts.len());
    for (k, &s) in starts.iter().enumerate() {
        let mut end = if k + 1 < starts.len() {
            starts[k + 1] - 3
        } else {
            data.len()
        };
        // Trailing zero belongs to a 4-byte start code of the next NAL.
        while end > s && data[end - 1] == 0 && k + 1 < starts.len() {
            end -= 1;
        }
        nals.push(&data[s..end]);
    }
    nals
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn annexb_roundtrip() {
        let stream = [
            0, 0, 0, 1, 0x67, 1, 2, 3, // SPS
            0, 0, 1, 0x68, 4, 5, // PPS
            0, 0, 0, 1, 0x65, 9, 9, 9, 9, // IDR slice
        ];
        let (avcc, sps, pps) = annexb_to_avcc(&stream);
        assert_eq!(sps.unwrap(), vec![0x67, 1, 2, 3]);
        assert_eq!(pps.unwrap(), vec![0x68, 4, 5]);
        assert_eq!(avcc, vec![0, 0, 0, 5, 0x65, 9, 9, 9, 9]);
    }
}
