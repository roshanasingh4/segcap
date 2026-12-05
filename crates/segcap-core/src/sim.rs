//! Turns elementary stream files into the sample stream a live encoder
//! would produce, so the segmenter can be exercised without capture
//! hardware. Used by `segcap-sim` and the integration tests.
//!
//! Video comes from an Annex B H.264 stream (access units split by
//! [`crate::codec::h264::split_access_units`]), audio from an ADTS AAC
//! stream. Timestamps are synthesized from the frame rate and the AAC
//! frame size, starting at 0 on the session clock, exactly as a capture
//! pipeline with a perfect clock would stamp them. Inputs loop to produce
//! recordings longer than the files.

use crate::codec::{adts, h264};
use crate::media::{AudioTrackConfig, EncodedSample, TrackKind, VideoTrackConfig};
use crate::model::{Hns, HNS_PER_SEC};
use anyhow::{bail, ensure, Context};
use std::path::Path;

/// Decoded-from-file media ready to be replayed.
#[derive(Debug, Clone)]
pub struct SimInput {
    pub video: VideoTrackConfig,
    pub audio: Option<AudioTrackConfig>,
    units: Vec<h264::AccessUnit>,
    audio_frames: Vec<Vec<u8>>,
}

impl SimInput {
    pub fn load(h264_path: &Path, aac_path: Option<&Path>, fps: u32) -> anyhow::Result<Self> {
        let h264 =
            std::fs::read(h264_path).with_context(|| format!("read {}", h264_path.display()))?;
        let aac = aac_path
            .map(|p| std::fs::read(p).with_context(|| format!("read {}", p.display())))
            .transpose()?;
        Self::from_bytes(&h264, aac.as_deref(), fps)
    }

    pub fn from_bytes(h264: &[u8], aac: Option<&[u8]>, fps: u32) -> anyhow::Result<Self> {
        ensure!(fps > 0, "fps must be positive");
        let units = h264::split_access_units(h264)?;
        ensure!(!units.is_empty(), "no access units in the H.264 stream");
        let Some(sps) = units.iter().find_map(|u| u.sps.clone()) else {
            bail!("H.264 stream has no SPS");
        };
        let Some(pps) = units.iter().find_map(|u| u.pps.clone()) else {
            bail!("H.264 stream has no PPS");
        };
        let info = h264::parse_sps(&sps)?;
        // Timestamps are synthesized with pts == dts, and the segmenter
        // assumes no reordering: B-frames would play out of order.
        if let Some(n) = units.iter().position(|u| h264::has_b_slice(&u.avcc)) {
            bail!(
                "access unit {n} contains B slices: B-frames (pts != dts) are not \
                 supported; re-encode without them (for x264: -bf 0)"
            );
        }
        let (audio, audio_frames) = match aac {
            Some(bytes) => {
                let s = adts::parse(bytes)?;
                (Some(s.config), s.frames)
            }
            None => (None, Vec::new()),
        };
        Ok(Self {
            video: VideoTrackConfig {
                width: info.width,
                height: info.height,
                fps,
                sps,
                pps,
            },
            audio,
            units,
            audio_frames,
        })
    }

    /// Number of video frames in the file (one loop).
    pub fn video_frames(&self) -> usize {
        self.units.len()
    }

    /// dts of video frame `n`.
    pub fn video_dts(&self, n: u64) -> Hns {
        (i128::from(n) * i128::from(HNS_PER_SEC) / i128::from(self.video.fps)) as Hns
    }

    /// All samples for `total_video_frames` frames (looping the inputs as
    /// needed) plus the audio covering the same time span, interleaved in
    /// dts order as a capture pipeline would deliver them.
    pub fn samples(&self, total_video_frames: u64) -> Samples<'_> {
        Samples {
            input: self,
            total: total_video_frames,
            video_end: self.video_dts(total_video_frames),
            n: 0,
            k: 0,
        }
    }
}

/// Iterator returned by [`SimInput::samples`].
pub struct Samples<'a> {
    input: &'a SimInput,
    total: u64,
    video_end: Hns,
    n: u64,
    k: u64,
}

impl Samples<'_> {
    fn audio_dts(&self, k: u64) -> Option<Hns> {
        let a = self.input.audio.as_ref()?;
        if self.input.audio_frames.is_empty() {
            return None;
        }
        let dts = i128::from(k) * 1024 * i128::from(HNS_PER_SEC) / i128::from(a.sample_rate);
        let dts = dts as Hns;
        (dts < self.video_end).then_some(dts)
    }
}

impl Iterator for Samples<'_> {
    type Item = EncodedSample;

    fn next(&mut self) -> Option<EncodedSample> {
        let v = (self.n < self.total).then(|| self.input.video_dts(self.n));
        let a = self.audio_dts(self.k);
        let take_audio = match (v, a) {
            (Some(v), Some(a)) => a <= v,
            (None, Some(_)) => true,
            (_, None) => false,
        };
        if take_audio {
            let dts = a?;
            let frames = &self.input.audio_frames;
            let data = frames[(self.k % frames.len() as u64) as usize].clone();
            self.k += 1;
            return Some(EncodedSample {
                track: TrackKind::Audio,
                pts: dts,
                dts,
                duration: 0,
                keyframe: true,
                data,
            });
        }
        let dts = v?;
        let units = &self.input.units;
        let unit = &units[(self.n % units.len() as u64) as usize];
        self.n += 1;
        Some(EncodedSample {
            track: TrackKind::Video,
            pts: dts,
            dts,
            // Left at 0 on purpose: the segmenter must derive durations.
            duration: 0,
            keyframe: unit.keyframe,
            data: unit.avcc.clone(),
        })
    }
}

/// RFC 3339 UTC timestamp (second precision) for the current time, without
/// pulling in a date library. Uses the days-to-civil algorithm from
/// Howard Hinnant's `chrono`-compatible date algorithms.
pub fn rfc3339_now() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    rfc3339_from_unix(secs)
}

pub fn rfc3339_from_unix(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let tod = secs.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        tod / 3600,
        (tod / 60) % 60,
        tod % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc3339() {
        assert_eq!(rfc3339_from_unix(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339_from_unix(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(rfc3339_from_unix(1_798_761_599), "2026-12-31T23:59:59Z");
        assert_eq!(rfc3339_from_unix(-1), "1969-12-31T23:59:59Z");
    }

    #[test]
    fn interleaves_and_loops() {
        let mut h264 = Vec::new();
        let sps = [
            0x67, 0x64, 0x00, 0x1e, 0xac, 0xb2, 0x01, 0x40, 0x5f, 0xf2, 0xe0, 0x22, 0x00, 0x00,
            0x03, 0x00, 0x02, 0x00, 0x00, 0x03, 0x00, 0x78, 0x1e, 0x2c, 0x5c, 0x90,
        ];
        for i in 0..3u8 {
            h264.extend_from_slice(&[0, 0, 0, 1, 0x09, 0xf0]);
            if i == 0 {
                h264.extend_from_slice(&[0, 0, 0, 1]);
                h264.extend_from_slice(&sps);
                h264.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xeb]);
            }
            h264.extend_from_slice(&[0, 0, 0, 1, if i == 0 { 0x65 } else { 0x41 }, 0x88, i]);
        }
        let adts_frame = [0xff, 0xf1, 0x4c, 0x80, 0x01, 0x3f, 0xfc, 0xaa, 0xbb];
        let input = SimInput::from_bytes(&h264, Some(&adts_frame), 30).unwrap();
        assert_eq!((input.video.width, input.video.height), (640, 360));
        assert_eq!(input.video_frames(), 3);
        let all: Vec<_> = input.samples(7).collect();
        let video: Vec<_> = all.iter().filter(|s| s.track == TrackKind::Video).collect();
        assert_eq!(video.len(), 7);
        assert!(video[0].keyframe && video[3].keyframe && video[6].keyframe);
        assert!(!video[1].keyframe);
        // Audio covers [0, 7/30 s) at 48 kHz: ceil(0.2333 * 48000 / 1024) = 11 frames.
        assert_eq!(all.len() - 7, 11);
        // Globally non-decreasing dts.
        assert!(all.windows(2).all(|w| w[0].dts <= w[1].dts));
    }
}
