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
/// NAL units. Parameter sets (7, 8) are returned separately; access unit
/// delimiters (9), end of sequence/stream (10, 11) and filler (12) are
/// dropped. If several SPS or PPS appear, the last of each wins: segcap
/// encoders are configured to emit a single parameter set pair.
///
/// Errors if the buffer does not begin with a start code. This is a sanity
/// check only: it does not reliably detect AVCC input (an AVCC length prefix
/// such as `00 00 01 xx` looks like a start code), so callers must know the
/// encoder's output format instead of relying on this function to sniff it.
pub fn annexb_to_avcc(input: &[u8]) -> Result<AvccAccessUnit, AnnexBError> {
    let mut out = AvccAccessUnit {
        data: Vec::with_capacity(input.len() + 16),
        sps: None,
        pps: None,
    };
    for nal in split_annexb(input)? {
        match nal[0] & 0x1f {
            7 => out.sps = Some(nal.to_vec()),
            8 => out.pps = Some(nal.to_vec()),
            9..=12 => {}
            _ => {
                out.data
                    .extend_from_slice(&(nal.len() as u32).to_be_bytes());
                out.data.extend_from_slice(nal);
            }
        }
    }
    Ok(out)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AvccAccessUnit {
    /// Length-prefixed slice NALs (and SEI), ready for `EncodedSample::data`.
    pub data: Vec<u8>,
    pub sps: Option<Vec<u8>>,
    pub pps: Option<Vec<u8>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum AnnexBError {
    #[error("buffer does not start with an Annex B start code")]
    MissingStartCode,
}

/// Split an Annex B byte stream (3- or 4-byte start codes) into NAL units.
/// Leading zero bytes before the first start code are allowed. Trailing
/// zero bytes are stripped from every NAL: a NAL never ends in 0x00
/// (H.264 7.4.1), so they are start-code prefix or stream padding.
/// Empty NALs are skipped. Empty input yields no NALs.
pub fn split_annexb(data: &[u8]) -> Result<Vec<&[u8]>, AnnexBError> {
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
    match starts.first() {
        None if data.iter().all(|&b| b == 0) => return Ok(Vec::new()),
        None => return Err(AnnexBError::MissingStartCode),
        Some(&first) if data[..first - 3].iter().any(|&b| b != 0) => {
            return Err(AnnexBError::MissingStartCode)
        }
        Some(_) => {}
    }
    let mut nals = Vec::with_capacity(starts.len());
    for (k, &s) in starts.iter().enumerate() {
        let mut end = match starts.get(k + 1) {
            Some(&next) => next - 3,
            None => data.len(),
        };
        while end > s && data[end - 1] == 0 {
            end -= 1;
        }
        if end > s {
            nals.push(&data[s..end]);
        }
    }
    Ok(nals)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn annexb_roundtrip() {
        let stream = [
            0, 0, 0, 1, 0x67, 1, 2, 3, // SPS
            0, 0, 1, 0x68, 4, 5, // PPS
            0, 0, 0, 1, 0x09, 0xf0, // AUD, dropped
            0, 0, 0, 1, 0x65, 9, 9, 9, 9, // IDR slice
        ];
        let au = annexb_to_avcc(&stream).unwrap();
        assert_eq!(au.sps.unwrap(), vec![0x67, 1, 2, 3]);
        assert_eq!(au.pps.unwrap(), vec![0x68, 4, 5]);
        assert_eq!(au.data, vec![0, 0, 0, 5, 0x65, 9, 9, 9, 9]);
    }

    #[test]
    fn rejects_data_before_first_start_code() {
        assert_eq!(
            split_annexb(&[0x65, 1, 2, 0, 0, 1, 0x41, 7]),
            Err(AnnexBError::MissingStartCode)
        );
        assert_eq!(split_annexb(&[1, 2, 3]), Err(AnnexBError::MissingStartCode));
    }

    #[test]
    fn strips_trailing_zeros_and_handles_empties() {
        assert_eq!(
            split_annexb(&[0, 0, 0, 1, 0x65, 9, 9, 0, 0]).unwrap(),
            vec![&[0x65u8, 9, 9][..]]
        );
        assert!(split_annexb(&[]).unwrap().is_empty());
        assert!(split_annexb(&[0, 0, 0]).unwrap().is_empty());
        assert!(split_annexb(&[0, 0, 1]).unwrap().is_empty());
        // Leading zero padding is legal.
        assert_eq!(
            split_annexb(&[0, 0, 0, 0, 0, 1, 0x41, 7]).unwrap(),
            vec![&[0x41u8, 7][..]]
        );
    }

    #[test]
    fn keeps_emulation_prevention_bytes() {
        let nal = [0x65u8, 0, 0, 3, 1, 0xff];
        let mut s = vec![0, 0, 1];
        s.extend_from_slice(&nal);
        assert_eq!(split_annexb(&s).unwrap(), vec![&nal[..]]);
    }
}
