//! PCM conversion for the loopback path: whatever the endpoint mix format is
//! (usually 32-bit float, 48 kHz, stereo; sometimes 16/24/32-bit integer,
//! 44.1 kHz or 5.1/7.1) becomes interleaved 16-bit stereo at 48 kHz, which is
//! what the AAC encoder is configured for.

/// Sample encoding of the device mix format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SampleFormat {
    F32,
    I16,
    /// 24-bit packed in 3 bytes.
    I24,
    /// 24-bit in a 32-bit container, or true 32-bit integer.
    I32,
}

impl SampleFormat {
    pub fn bytes(self) -> usize {
        match self {
            Self::F32 | Self::I32 => 4,
            Self::I16 => 2,
            Self::I24 => 3,
        }
    }
}

/// Decode interleaved little-endian samples to f32 in [-1, 1].
/// Trailing bytes that do not form a whole sample are ignored.
pub fn to_f32(bytes: &[u8], fmt: SampleFormat, out: &mut Vec<f32>) {
    let n = bytes.len() / fmt.bytes();
    out.reserve(n);
    match fmt {
        SampleFormat::F32 => out.extend(
            bytes
                .chunks_exact(4)
                .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]])),
        ),
        SampleFormat::I16 => out.extend(
            bytes
                .chunks_exact(2)
                .map(|c| i16::from_le_bytes([c[0], c[1]]) as f32 / 32768.0),
        ),
        SampleFormat::I24 => out.extend(bytes.chunks_exact(3).map(|c| {
            let v = i32::from_le_bytes([0, c[0], c[1], c[2]]) >> 8;
            v as f32 / 8_388_608.0
        })),
        SampleFormat::I32 => out.extend(
            bytes
                .chunks_exact(4)
                .map(|c| i32::from_le_bytes([c[0], c[1], c[2], c[3]]) as f32 / 2_147_483_648.0),
        ),
    }
}

/// Mix `channels`-channel interleaved audio down to stereo.
///
/// Channel order is the WAVEFORMATEXTENSIBLE default (FL FR FC LFE BL BR SL
/// SR ...). Centre goes to both sides at -3 dB, LFE is dropped, remaining
/// channels alternate left/right at -3 dB. Each side is normalised by its
/// total gain so a full-scale signal on every channel cannot clip.
pub fn downmix_to_stereo(input: &[f32], channels: u16, out: &mut Vec<f32>) {
    let ch = channels as usize;
    match ch {
        0 => {}
        1 => {
            out.reserve(input.len() * 2);
            for &s in input {
                out.push(s);
                out.push(s);
            }
        }
        2 => out.extend_from_slice(input),
        _ => {
            const M3DB: f32 = std::f32::consts::FRAC_1_SQRT_2;
            // (left gain, right gain) per channel index.
            let gains: Vec<(f32, f32)> = (0..ch)
                .map(|i| match i {
                    0 => (1.0, 0.0),
                    1 => (0.0, 1.0),
                    2 => (M3DB, M3DB),
                    3 => (0.0, 0.0),
                    i if i % 2 == 0 => (M3DB, 0.0),
                    _ => (0.0, M3DB),
                })
                .collect();
            let norm_l = 1.0 / gains.iter().map(|g| g.0).sum::<f32>();
            let norm_r = 1.0 / gains.iter().map(|g| g.1).sum::<f32>();
            out.reserve(input.len() / ch * 2);
            for frame in input.chunks_exact(ch) {
                let (mut l, mut r) = (0.0f32, 0.0f32);
                for (s, g) in frame.iter().zip(&gains) {
                    l += s * g.0;
                    r += s * g.1;
                }
                out.push(l * norm_l);
                out.push(r * norm_r);
            }
        }
    }
}

/// Convert one f32 sample to i16 with clamping (NaN becomes silence).
pub fn f32_to_i16(x: f32) -> i16 {
    if x.is_nan() {
        return 0;
    }
    let v = (x * 32767.0).round();
    v.clamp(-32768.0, 32767.0) as i16
}

/// Append interleaved f32 samples as little-endian i16 bytes.
pub fn f32_to_i16_bytes(input: &[f32], out: &mut Vec<u8>) {
    out.reserve(input.len() * 2);
    for &s in input {
        out.extend_from_slice(&f32_to_i16(s).to_le_bytes());
    }
}

/// Streaming linear-interpolation resampler for interleaved stereo.
///
/// Linear interpolation is not audiophile grade, but it is only used when
/// the endpoint does not already run at 48 kHz (rare for loopback), it is
/// allocation free per call and it has no group delay to account for.
#[derive(Debug, Clone)]
pub struct StereoResampler {
    in_rate: u32,
    out_rate: u32,
    /// Input frames advanced per output frame.
    step: f64,
    /// Position of the next output frame, in input frames, where index 0 is
    /// `prev` (the last frame of the previous chunk).
    pos: f64,
    prev: Option<[f32; 2]>,
}

impl StereoResampler {
    pub fn new(in_rate: u32, out_rate: u32) -> Self {
        assert!(in_rate > 0 && out_rate > 0);
        Self {
            in_rate,
            out_rate,
            step: in_rate as f64 / out_rate as f64,
            pos: 0.0,
            prev: None,
        }
    }

    pub fn is_passthrough(&self) -> bool {
        self.in_rate == self.out_rate
    }

    /// Resample interleaved stereo `input`, appending to `out`.
    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        if self.is_passthrough() {
            out.extend_from_slice(input);
            return;
        }
        let frames = input.len() / 2;
        if frames == 0 {
            return;
        }
        let offset = usize::from(self.prev.is_some());
        let len = frames + offset;
        let at = |i: usize| -> [f32; 2] {
            if offset == 1 && i == 0 {
                self.prev.unwrap_or([0.0; 2])
            } else {
                let j = (i - offset) * 2;
                [input[j], input[j + 1]]
            }
        };
        while self.pos < (len - 1) as f64 {
            let i = self.pos as usize;
            let frac = (self.pos - i as f64) as f32;
            let a = at(i);
            let b = at(i + 1);
            out.push(a[0] + (b[0] - a[0]) * frac);
            out.push(a[1] + (b[1] - a[1]) * frac);
            self.pos += self.step;
        }
        self.pos -= (len - 1) as f64;
        self.prev = Some(at(len - 1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn f32_to_i16_clamps_and_rounds() {
        assert_eq!(f32_to_i16(0.0), 0);
        assert_eq!(f32_to_i16(1.0), 32767);
        assert_eq!(f32_to_i16(-1.0), -32767);
        assert_eq!(f32_to_i16(2.5), 32767);
        assert_eq!(f32_to_i16(-7.0), -32768);
        assert_eq!(f32_to_i16(f32::NAN), 0);
        assert_eq!(f32_to_i16(0.5), 16384);
        let mut b = Vec::new();
        f32_to_i16_bytes(&[1.0, -1.0], &mut b);
        assert_eq!(b, vec![0xff, 0x7f, 0x01, 0x80]);
    }

    #[test]
    fn decodes_integer_formats() {
        let mut v = Vec::new();
        to_f32(&(-16384i16).to_le_bytes(), SampleFormat::I16, &mut v);
        assert_eq!(v, vec![-0.5]);
        v.clear();
        // 24-bit: 0x400000 = +0.5, 0xC00000 = -0.5
        to_f32(
            &[0x00, 0x00, 0x40, 0x00, 0x00, 0xC0],
            SampleFormat::I24,
            &mut v,
        );
        assert_eq!(v, vec![0.5, -0.5]);
        v.clear();
        to_f32(&(i32::MIN).to_le_bytes(), SampleFormat::I32, &mut v);
        assert_eq!(v, vec![-1.0]);
        v.clear();
        let mut bytes = 0.25f32.to_le_bytes().to_vec();
        bytes.push(7); // trailing partial sample ignored
        to_f32(&bytes, SampleFormat::F32, &mut v);
        assert_eq!(v, vec![0.25]);
    }

    #[test]
    fn downmix_mono_stereo_surround() {
        let mut out = Vec::new();
        downmix_to_stereo(&[0.1, 0.2], 1, &mut out);
        assert_eq!(out, vec![0.1, 0.1, 0.2, 0.2]);
        out.clear();
        downmix_to_stereo(&[0.1, 0.2], 2, &mut out);
        assert_eq!(out, vec![0.1, 0.2]);
        out.clear();
        // 5.1 with every channel at full scale must not exceed 1.0.
        downmix_to_stereo(&[1.0; 6], 6, &mut out);
        assert_eq!(out.len(), 2);
        assert!((out[0] - 1.0).abs() < 1e-6 && (out[1] - 1.0).abs() < 1e-6);
        out.clear();
        // Only front-left active in 7.1: lands on the left side only.
        let mut f = [0.0f32; 8];
        f[0] = 1.0;
        downmix_to_stereo(&f, 8, &mut out);
        assert!(out[0] > 0.0 && out[1] == 0.0);
        out.clear();
        // LFE alone is dropped.
        let mut f = [0.0f32; 6];
        f[3] = 1.0;
        downmix_to_stereo(&f, 6, &mut out);
        assert_eq!(out, vec![0.0, 0.0]);
    }

    #[test]
    fn resampler_preserves_dc_and_rate() {
        let mut r = StereoResampler::new(44_100, 48_000);
        let chunk: Vec<f32> = [0.5f32, -0.25].repeat(441); // 10 ms
        let mut out = Vec::new();
        for _ in 0..100 {
            r.process(&chunk, &mut out); // 1 second total
        }
        let frames = out.len() / 2;
        assert!((47_995..=48_001).contains(&frames), "{frames}");
        for f in out.chunks_exact(2) {
            assert!((f[0] - 0.5).abs() < 1e-6 && (f[1] + 0.25).abs() < 1e-6);
        }
    }

    #[test]
    fn resampler_interpolates_ramp_across_chunks() {
        let mut r = StereoResampler::new(2, 4); // upsample x2
        let mut out = Vec::new();
        r.process(&[0.0, 0.0, 1.0, 1.0], &mut out);
        r.process(&[2.0, 2.0], &mut out);
        let left: Vec<f32> = out.chunks_exact(2).map(|f| f[0]).collect();
        assert_eq!(left, vec![0.0, 0.5, 1.0, 1.5]);
    }

    #[test]
    fn resampler_passthrough() {
        let mut r = StereoResampler::new(48_000, 48_000);
        let mut out = Vec::new();
        r.process(&[0.1, 0.2, 0.3, 0.4], &mut out);
        assert_eq!(out, vec![0.1, 0.2, 0.3, 0.4]);
    }
}
