//! Minimal bitstream helpers for the two codecs segcap muxes.
//!
//! - [`h264`]: SPS parsing (dimensions and the fields `avcC` needs) and
//!   splitting an Annex B elementary stream into access units.
//! - [`adts`]: splitting an ADTS AAC stream into raw frames and building the
//!   MPEG-4 AudioSpecificConfig.
//!
//! These exist so the muxer can build correct sample entries and so the
//! simulator and tests can feed real encoder output through the segmenter
//! without any capture hardware.

pub mod h264 {
    use anyhow::{bail, ensure, Context};

    /// Fields of a sequence parameter set that the muxer cares about.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct SpsInfo {
        pub profile_idc: u8,
        /// The byte between profile_idc and level_idc (constraint_set flags).
        pub profile_compat: u8,
        pub level_idc: u8,
        pub chroma_format_idc: u32,
        pub bit_depth_luma_minus8: u32,
        pub bit_depth_chroma_minus8: u32,
        /// Display width in pixels, after frame cropping.
        pub width: u32,
        /// Display height in pixels, after frame cropping.
        pub height: u32,
    }

    /// Profiles whose SPS carries chroma format and bit depth fields, and whose
    /// `avcC` must carry the matching extension fields (ISO/IEC 14496-15 5.3.3.1).
    pub fn is_high_profile(profile_idc: u8) -> bool {
        matches!(
            profile_idc,
            100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
        )
    }

    /// Strip emulation prevention bytes (`00 00 03` becomes `00 00`).
    pub fn nal_to_rbsp(nal: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(nal.len());
        let mut zeros = 0usize;
        for &b in nal {
            if zeros >= 2 && b == 3 {
                zeros = 0;
                continue;
            }
            if b == 0 {
                zeros += 1;
            } else {
                zeros = 0;
            }
            out.push(b);
        }
        out
    }

    /// MSB-first bit reader with Exp-Golomb support.
    pub(crate) struct BitReader<'a> {
        data: &'a [u8],
        bit: usize,
    }

    impl<'a> BitReader<'a> {
        pub(crate) fn new(data: &'a [u8]) -> Self {
            Self { data, bit: 0 }
        }

        pub(crate) fn u1(&mut self) -> anyhow::Result<u32> {
            let byte = self
                .data
                .get(self.bit / 8)
                .context("bitstream ended early")?;
            let v = (byte >> (7 - (self.bit % 8))) & 1;
            self.bit += 1;
            Ok(u32::from(v))
        }

        pub(crate) fn bits(&mut self, n: u32) -> anyhow::Result<u32> {
            debug_assert!(n <= 32);
            let mut v: u64 = 0;
            for _ in 0..n {
                v = (v << 1) | u64::from(self.u1()?);
            }
            Ok(v as u32)
        }

        /// Unsigned Exp-Golomb.
        pub(crate) fn ue(&mut self) -> anyhow::Result<u32> {
            let mut zeros = 0u32;
            while self.u1()? == 0 {
                zeros += 1;
                ensure!(zeros <= 31, "invalid Exp-Golomb code");
            }
            let rest = u64::from(self.bits(zeros)?);
            let v = (1u64 << zeros) - 1 + rest;
            u32::try_from(v).context("Exp-Golomb value out of range")
        }

        /// Signed Exp-Golomb.
        pub(crate) fn se(&mut self) -> anyhow::Result<i32> {
            let k = i64::from(self.ue()?);
            let v = if k % 2 == 1 { (k + 1) / 2 } else { -(k / 2) };
            Ok(v as i32)
        }
    }

    fn skip_scaling_list(r: &mut BitReader<'_>, size: usize) -> anyhow::Result<()> {
        let mut last: i64 = 8;
        let mut next: i64 = 8;
        for _ in 0..size {
            if next != 0 {
                // (last + delta + 256) % 256 per 7.3.2.1.1.1, in i64 so a
                // hostile delta cannot overflow.
                let delta = i64::from(r.se()?);
                next = (last + delta).rem_euclid(256);
            }
            if next != 0 {
                last = next;
            }
        }
        Ok(())
    }

    /// Parse an SPS NAL unit (including its one-byte NAL header, without a
    /// start code). Implements the subset of 7.3.2.1.1 needed to reach the
    /// frame size and cropping fields.
    pub fn parse_sps(nal: &[u8]) -> anyhow::Result<SpsInfo> {
        ensure!(!nal.is_empty(), "empty SPS");
        ensure!(
            nal[0] & 0x1f == 7,
            "NAL type {} is not an SPS",
            nal[0] & 0x1f
        );
        let rbsp = nal_to_rbsp(&nal[1..]);
        let mut r = BitReader::new(&rbsp);
        let profile_idc = r.bits(8)? as u8;
        let profile_compat = r.bits(8)? as u8;
        let level_idc = r.bits(8)? as u8;
        let _sps_id = r.ue()?;

        let mut chroma_format_idc = 1;
        let mut separate_colour_plane = false;
        let mut bit_depth_luma_minus8 = 0;
        let mut bit_depth_chroma_minus8 = 0;
        if is_high_profile(profile_idc) {
            chroma_format_idc = r.ue()?;
            ensure!(chroma_format_idc <= 3, "bad chroma_format_idc");
            if chroma_format_idc == 3 {
                separate_colour_plane = r.u1()? == 1;
            }
            bit_depth_luma_minus8 = r.ue()?;
            bit_depth_chroma_minus8 = r.ue()?;
            let _qpprime_y_zero_transform_bypass = r.u1()?;
            if r.u1()? == 1 {
                let lists = if chroma_format_idc == 3 { 12 } else { 8 };
                for i in 0..lists {
                    if r.u1()? == 1 {
                        skip_scaling_list(&mut r, if i < 6 { 16 } else { 64 })?;
                    }
                }
            }
        }

        let _log2_max_frame_num_minus4 = r.ue()?;
        match r.ue()? {
            0 => {
                let _log2_max_poc_lsb_minus4 = r.ue()?;
            }
            1 => {
                let _delta_pic_order_always_zero = r.u1()?;
                let _offset_for_non_ref_pic = r.se()?;
                let _offset_for_top_to_bottom_field = r.se()?;
                let cycle = r.ue()?;
                ensure!(cycle <= 255, "bad num_ref_frames_in_pic_order_cnt_cycle");
                for _ in 0..cycle {
                    let _ = r.se()?;
                }
            }
            2 => {}
            other => bail!("bad pic_order_cnt_type {other}"),
        }
        let _max_num_ref_frames = r.ue()?;
        let _gaps_allowed = r.u1()?;
        let width_mbs = u64::from(r.ue()?) + 1;
        let height_map_units = u64::from(r.ue()?) + 1;
        let frame_mbs_only = u64::from(r.u1()?);
        if frame_mbs_only == 0 {
            let _mb_adaptive_frame_field = r.u1()?;
        }
        let _direct_8x8_inference = r.u1()?;
        let (mut cl, mut cr, mut ct, mut cb) = (0u64, 0u64, 0u64, 0u64);
        if r.u1()? == 1 {
            cl = u64::from(r.ue()?);
            cr = u64::from(r.ue()?);
            ct = u64::from(r.ue()?);
            cb = u64::from(r.ue()?);
        }

        // Cropping units, Table 6-1 and equations 7-19..7-22.
        let chroma_array_type = if separate_colour_plane {
            0
        } else {
            chroma_format_idc
        };
        let (crop_x, crop_y) = if chroma_array_type == 0 {
            (1, 2 - frame_mbs_only)
        } else {
            let sub_w = if chroma_format_idc == 3 { 1 } else { 2 };
            let sub_h = if chroma_format_idc == 1 { 2 } else { 1 };
            (sub_w, sub_h * (2 - frame_mbs_only))
        };
        let full_w = width_mbs * 16;
        let full_h = (2 - frame_mbs_only) * height_map_units * 16;
        let crop_w = crop_x * (cl + cr);
        let crop_h = crop_y * (ct + cb);
        ensure!(crop_w < full_w && crop_h < full_h, "cropping exceeds frame");
        Ok(SpsInfo {
            profile_idc,
            profile_compat,
            level_idc,
            chroma_format_idc,
            bit_depth_luma_minus8,
            bit_depth_chroma_minus8,
            width: u32::try_from(full_w - crop_w)?,
            height: u32::try_from(full_h - crop_h)?,
        })
    }

    /// One coded picture from an Annex B stream.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct AccessUnit {
        /// AVCC payload (4-byte length prefixes), parameter sets and AUDs removed.
        pub avcc: Vec<u8>,
        /// Contains an IDR slice.
        pub keyframe: bool,
        pub sps: Option<Vec<u8>>,
        pub pps: Option<Vec<u8>>,
    }

    /// `slice_type` of a coded slice NAL unit (types 1 and 5, with the NAL
    /// header byte), reduced modulo 5: 0 P, 1 B, 2 I, 3 SP, 4 SI. `None` for
    /// other NAL types or a slice header that does not parse.
    pub fn slice_type(nal: &[u8]) -> Option<u32> {
        let t = nal.first()? & 0x1f;
        if t != 1 && t != 5 {
            return None;
        }
        // first_mb_in_slice and slice_type fit in the first few bytes.
        let head = &nal[1..nal.len().min(17)];
        let rbsp = nal_to_rbsp(head);
        let mut r = BitReader::new(&rbsp);
        r.ue().ok()?;
        Some(r.ue().ok()? % 5)
    }

    /// Whether an AVCC access unit contains a B slice.
    pub fn has_b_slice(avcc: &[u8]) -> bool {
        let mut p = 0usize;
        while let Some(len) = avcc.get(p..p + 4) {
            let n = u32::from_be_bytes([len[0], len[1], len[2], len[3]]) as usize;
            let Some(nal) = avcc.get(p + 4..).and_then(|r| r.get(..n)) else {
                break;
            };
            if slice_type(nal) == Some(1) {
                return true;
            }
            p += 4 + n;
        }
        false
    }

    fn is_vcl(nal_type: u8) -> bool {
        (1..=5).contains(&nal_type)
    }

    /// Split an Annex B elementary stream into access units.
    ///
    /// Boundaries follow 7.4.1.2.3 in simplified form: a new access unit
    /// starts at an AUD (type 9), or at an SEI/SPS/PPS, or at a slice whose
    /// `first_mb_in_slice` is 0, once the current unit already holds a slice.
    /// This handles streams with and without AUDs and multi-slice pictures.
    ///
    /// Errors if the stream does not start with a start code.
    pub fn split_access_units(stream: &[u8]) -> Result<Vec<AccessUnit>, crate::media::AnnexBError> {
        let mut units = Vec::new();
        let mut cur: Vec<&[u8]> = Vec::new();
        let mut cur_has_vcl = false;
        for nal in crate::media::split_annexb(stream)? {
            if nal.is_empty() {
                continue;
            }
            let t = nal[0] & 0x1f;
            // 7.4.1.2.3: an AUD, SPS, PPS, SEI or NAL type 14 to 18 after
            // the VCL NAL units of a picture starts the next access unit.
            // Parameter sets seen before an AUD (some encoders emit them
            // that way) stay with the access unit that follows.
            let starts_new = match t {
                6..=9 | 14..=18 => cur_has_vcl,
                // first_mb_in_slice is ue(v); a value of 0 encodes as a single '1' bit.
                _ if is_vcl(t) => cur_has_vcl && nal.get(1).is_some_and(|b| b & 0x80 != 0),
                _ => false,
            };
            if starts_new && !cur.is_empty() {
                if let Some(u) = build_unit(&cur) {
                    units.push(u);
                }
                cur.clear();
                cur_has_vcl = false;
            }
            cur_has_vcl |= is_vcl(t);
            cur.push(nal);
        }
        if let Some(u) = build_unit(&cur) {
            units.push(u);
        }
        Ok(units)
    }

    fn build_unit(nals: &[&[u8]]) -> Option<AccessUnit> {
        let mut avcc = Vec::new();
        let mut keyframe = false;
        let mut sps = None;
        let mut pps = None;
        let mut has_vcl = false;
        for nal in nals {
            match nal[0] & 0x1f {
                7 => sps = Some(nal.to_vec()),
                8 => pps = Some(nal.to_vec()),
                // AUD, end of sequence/stream, filler: not part of the sample.
                9..=12 => {}
                // Subset SPS, depth parameter sets, reserved: not AVC.
                15..=18 => {}
                t => {
                    keyframe |= t == 5;
                    has_vcl |= is_vcl(t);
                    avcc.extend_from_slice(&(nal.len() as u32).to_be_bytes());
                    avcc.extend_from_slice(nal);
                }
            }
        }
        has_vcl.then_some(AccessUnit {
            avcc,
            keyframe,
            sps,
            pps,
        })
    }
}

pub mod adts {
    use crate::media::AudioTrackConfig;
    use anyhow::{bail, ensure};

    pub const SAMPLE_RATES: [u32; 13] = [
        96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
    ];

    /// AAC frames from an ADTS stream, headers removed.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct AdtsStream {
        pub config: AudioTrackConfig,
        pub frames: Vec<Vec<u8>>,
    }

    /// Build a 2-byte AudioSpecificConfig: object type (5 bits), sampling
    /// frequency index (4), channel configuration (4), 3 zero bits.
    pub fn audio_specific_config(object_type: u8, freq_index: u8, channels: u8) -> Vec<u8> {
        let v: u16 = (u16::from(object_type & 0x1f) << 11)
            | (u16::from(freq_index & 0x0f) << 7)
            | (u16::from(channels & 0x0f) << 3);
        v.to_be_bytes().to_vec()
    }

    /// Parse a whole ADTS stream. All frames must share one configuration.
    pub fn parse(data: &[u8]) -> anyhow::Result<AdtsStream> {
        let mut pos = 0usize;
        let mut frames = Vec::new();
        let mut first: Option<(u8, u8, u8)> = None;
        while pos < data.len() {
            let h = &data[pos..];
            ensure!(h.len() >= 7, "truncated ADTS header at byte {pos}");
            ensure!(
                h[0] == 0xff && h[1] & 0xf0 == 0xf0,
                "lost ADTS sync at byte {pos}"
            );
            let protection_absent = h[1] & 1 == 1;
            let profile = (h[2] >> 6) & 0x3;
            let freq_index = (h[2] >> 2) & 0xf;
            let channels = ((h[2] & 1) << 2) | (h[3] >> 6);
            let frame_len =
                (usize::from(h[3] & 0x3) << 11) | (usize::from(h[4]) << 3) | usize::from(h[5] >> 5);
            let raw_blocks = h[6] & 0x3;
            let header_len = if protection_absent { 7 } else { 9 };
            ensure!(
                usize::from(freq_index) < SAMPLE_RATES.len(),
                "reserved sampling frequency index"
            );
            ensure!(
                raw_blocks == 0,
                "multiple raw data blocks per ADTS frame are not supported"
            );
            ensure!(frame_len > header_len, "bad ADTS frame length");
            ensure!(
                pos + frame_len <= data.len(),
                "truncated ADTS frame at byte {pos}"
            );
            let cfg = (profile, freq_index, channels);
            match first {
                None => first = Some(cfg),
                Some(f) if f != cfg => bail!("ADTS configuration changed mid-stream"),
                _ => {}
            }
            frames.push(data[pos + header_len..pos + frame_len].to_vec());
            pos += frame_len;
        }
        let Some((profile, freq_index, channels)) = first else {
            bail!("no ADTS frames");
        };
        ensure!(
            channels != 0,
            "channel configuration 0 (PCE) is not supported"
        );
        Ok(AdtsStream {
            config: AudioTrackConfig {
                sample_rate: SAMPLE_RATES[usize::from(freq_index)],
                // Channel configuration 7 is 7.1: eight channels.
                channels: if channels == 7 {
                    8
                } else {
                    u16::from(channels)
                },
                audio_specific_config: audio_specific_config(profile + 1, freq_index, channels),
            },
            frames,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // SPS from x264, 640x360 High profile (360 is not a multiple of 16, so
    // this exercises cropping).
    const SPS_640X360: [u8; 26] = [
        0x67, 0x64, 0x00, 0x1e, 0xac, 0xb2, 0x01, 0x40, 0x5f, 0xf2, 0xe0, 0x22, 0x00, 0x00, 0x03,
        0x00, 0x02, 0x00, 0x00, 0x03, 0x00, 0x78, 0x1e, 0x2c, 0x5c, 0x90,
    ];

    #[test]
    fn sps_dimensions_with_cropping() {
        let s = h264::parse_sps(&SPS_640X360).unwrap();
        assert_eq!((s.width, s.height), (640, 360));
        assert_eq!(s.profile_idc, 100);
        assert_eq!(s.chroma_format_idc, 1);
        assert_eq!(s.bit_depth_luma_minus8, 0);
    }

    #[test]
    fn rbsp_strips_emulation_prevention() {
        assert_eq!(
            h264::nal_to_rbsp(&[0, 0, 3, 1, 0, 0, 3, 0, 0, 3]),
            vec![0, 0, 1, 0, 0, 0, 0]
        );
    }

    #[test]
    fn exp_golomb() {
        // 1 | 010 | 011 | 00100 | 00101 -> ue 0, 1, 2, 3; se(00101 = 4) = -2
        let data = [0b1010_0110, 0b0100_0010, 0b1000_0000];
        let mut r = h264::BitReader::new(&data);
        assert_eq!(r.ue().unwrap(), 0);
        assert_eq!(r.ue().unwrap(), 1);
        assert_eq!(r.ue().unwrap(), 2);
        assert_eq!(r.ue().unwrap(), 3);
        assert_eq!(r.se().unwrap(), -2);
    }

    #[test]
    fn access_units_split_on_aud_and_first_slice() {
        let mut s = Vec::new();
        let mut nal = |bytes: &[u8]| {
            s.extend_from_slice(&[0, 0, 0, 1]);
            s.extend_from_slice(bytes);
        };
        nal(&[0x09, 0x10]); // AUD
        nal(&[0x67, 1, 2]); // SPS
        nal(&[0x68, 3]); // PPS
        nal(&[0x65, 0x88, 1]); // IDR, first_mb = 0
        nal(&[0x65, 0x40, 2]); // IDR, second slice (first_mb != 0)
        nal(&[0x41, 0x9a, 3]); // P, first_mb = 0, no AUD: still a new unit
        nal(&[0x09, 0x30]);
        nal(&[0x41, 0x9a, 4]);
        nal(&[0x0b]); // end of stream, dropped
        let units = h264::split_access_units(&s).unwrap();
        assert_eq!(units.len(), 3);
        assert!(units[0].keyframe);
        assert_eq!(units[0].sps.as_deref(), Some(&[0x67, 1, 2][..]));
        assert_eq!(
            units[0].avcc,
            vec![0, 0, 0, 3, 0x65, 0x88, 1, 0, 0, 0, 3, 0x65, 0x40, 2]
        );
        assert!(!units[1].keyframe);
        assert_eq!(units[2].avcc, vec![0, 0, 0, 3, 0x41, 0x9a, 4]);
    }

    #[test]
    fn adts_parse() {
        // AAC-LC, 44100 Hz (index 4), stereo, protection absent, 2-byte payload.
        let frame = |p: u8| {
            let len = 9u16;
            vec![
                0xff,
                0xf1,
                (1 << 6) | (4 << 2),
                (2 << 6) | ((len >> 11) as u8 & 3),
                (len >> 3) as u8,
                ((len & 7) as u8) << 5 | 0x1f,
                0xfc,
                p,
                p,
            ]
        };
        let mut data = frame(1);
        data.extend(frame(2));
        let s = adts::parse(&data).unwrap();
        assert_eq!(s.config.sample_rate, 44100);
        assert_eq!(s.config.channels, 2);
        assert_eq!(s.config.audio_specific_config, vec![0x12, 0x10]);
        assert_eq!(s.frames, vec![vec![1, 1], vec![2, 2]]);
    }

    #[test]
    fn parameter_sets_before_an_aud_stay_with_the_next_unit() {
        let sps = [0x67u8, 0x42, 0xc0, 0x1e];
        let pps = [0x68u8, 0xce, 0x3c, 0x80];
        let mut s = Vec::new();
        for nal in [&sps[..], &pps[..], &[0x09, 0xf0], &[0x65, 0x88, 0x84]] {
            s.extend_from_slice(&[0, 0, 0, 1]);
            s.extend_from_slice(nal);
        }
        for nal in [&[0x09u8, 0xf0][..], &[0x41, 0x9a, 0x01]] {
            s.extend_from_slice(&[0, 0, 0, 1]);
            s.extend_from_slice(nal);
        }
        let units = h264::split_access_units(&s).unwrap();
        assert_eq!(units.len(), 2);
        assert!(units[0].keyframe);
        assert_eq!(units[0].sps.as_deref(), Some(&sps[..]));
        assert_eq!(units[0].pps.as_deref(), Some(&pps[..]));
        assert!(!units[1].keyframe && units[1].sps.is_none());
    }

    #[test]
    fn adts_channel_config_7_is_eight_channels() {
        // 48 kHz (index 3), AAC LC, channel configuration 7, 1 frame.
        let len = 7 + 4;
        let mut f = vec![
            0xff,
            0xf1,
            (1 << 6) | (3 << 2) | (7 >> 2),
            ((7 & 3) << 6) | ((len >> 11) as u8 & 3),
            (len >> 3) as u8,
            ((len & 7) << 5) as u8 | 0x1f,
            0xfc,
        ];
        f.extend_from_slice(&[0x21, 0x10, 0x04, 0x60]);
        let s = adts::parse(&f).unwrap();
        assert_eq!(s.config.channels, 8);
        assert_eq!(s.config.audio_specific_config, vec![0x11, 0xb8]);
    }

    #[test]
    fn hostile_bitstreams_never_panic() {
        // A deterministic xorshift fuzz over SPS, access unit and ADTS
        // parsing, seeded with valid prefixes so parsing gets deep.
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        for _ in 0..20_000 {
            let len = (next() % 64) as usize;
            let mut b: Vec<u8> = (0..len).map(|_| next() as u8).collect();
            let mut sps = vec![0x67u8, 100, 0, 40];
            sps.extend_from_slice(&b);
            let _ = h264::parse_sps(&sps);
            // Exp-Golomb values of all ones: maximal ue/se.
            let _ = h264::parse_sps(&[0x67, 100, 0, 40, 0, 0, 0, 0, 0, 0xff, 0xff]);
            let mut annexb = vec![0, 0, 1];
            annexb.append(&mut b.clone());
            let _ = h264::split_access_units(&annexb);
            b.splice(0..0, [0xff, 0xf1]);
            let _ = adts::parse(&b);
        }
    }

    #[test]
    fn slice_types() {
        // first_mb_in_slice 0 ('1'), slice_type ue: 0 P '1', 1 B '010',
        // 7 I '0001000', 6 B '00111'.
        assert_eq!(h264::slice_type(&[0x41, 0b1100_0000]), Some(0));
        assert_eq!(h264::slice_type(&[0x01, 0b1010_0000]), Some(1));
        assert_eq!(h264::slice_type(&[0x65, 0b1000_1000]), Some(2));
        assert_eq!(h264::slice_type(&[0x01, 0b1001_1100]), Some(1));
        assert_eq!(h264::slice_type(&[0x67, 0xff]), None);
        let mut avcc = vec![0, 0, 0, 2, 0x41, 0b1100_0000];
        assert!(!h264::has_b_slice(&avcc));
        avcc.extend_from_slice(&[0, 0, 0, 2, 0x01, 0b1010_0000]);
        assert!(h264::has_b_slice(&avcc));
        assert!(!h264::has_b_slice(&[0, 0, 0, 99, 0x01]));
    }
}
