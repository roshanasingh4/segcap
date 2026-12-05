//! MPEG-4 AudioSpecificConfig helpers for the AAC-LC track.

use anyhow::{bail, Result};

/// Samples per AAC-LC frame.
pub const AAC_FRAME_SAMPLES: u64 = 1024;

const SAMPLE_RATES: [u32; 13] = [
    96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025, 8_000,
    7_350,
];

/// Size of `HEAACWAVEINFO` minus its embedded `WAVEFORMATEX`: the prefix
/// Media Foundation puts before the AudioSpecificConfig in `MF_MT_USER_DATA`
/// (wPayloadType, wAudioProfileLevelIndication, wStructType, wReserved1,
/// dwReserved2).
pub const HEAACWAVEINFO_PREFIX: usize = 12;

pub fn sampling_frequency_index(rate: u32) -> Option<u8> {
    SAMPLE_RATES
        .iter()
        .position(|&r| r == rate)
        .map(|i| i as u8)
}

/// Build a 2-byte AudioSpecificConfig for AAC-LC (object type 2).
/// 48 kHz stereo is `[0x11, 0x90]`.
pub fn aac_lc_asc(rate: u32, channels: u16) -> Result<Vec<u8>> {
    let Some(idx) = sampling_frequency_index(rate) else {
        bail!("sample rate {rate} Hz has no AAC sampling frequency index");
    };
    if !(1..=7).contains(&channels) {
        bail!("{channels} channels cannot be signalled in an AAC-LC channel configuration");
    }
    let object_type: u16 = 2;
    let v: u16 = (object_type << 11) | ((idx as u16) << 7) | ((channels & 0xf) << 3);
    Ok(v.to_be_bytes().to_vec())
}

/// Extract the AudioSpecificConfig from the encoder output type's
/// `MF_MT_USER_DATA` blob, validating that it describes `rate`/`channels`
/// AAC. Returns `None` if the blob is missing or inconsistent, in which case
/// the caller should construct the config with [`aac_lc_asc`].
pub fn asc_from_mf_user_data(blob: &[u8], rate: u32, channels: u16) -> Option<Vec<u8>> {
    let asc = blob.get(HEAACWAVEINFO_PREFIX..)?;
    if asc.len() < 2 {
        return None;
    }
    let object_type = asc[0] >> 3;
    let idx = ((asc[0] & 0x07) << 1) | (asc[1] >> 7);
    let ch = (asc[1] >> 3) & 0x0f;
    if object_type != 2 || Some(idx) != sampling_frequency_index(rate) || ch as u16 != channels {
        return None;
    }
    Some(asc.to_vec())
}

/// Encoder priming to drop, in whole AAC frames, derived from the sample
/// time the MFT put on its first output. An encoder that reports priming
/// does so with a negative first timestamp (output frame 0 then starts
/// before the first input sample). A missing, zero or positive time means
/// nothing was reported. More than one second is treated as nonsense.
pub fn priming_frames(first_output_time_hns: Option<i64>, rate: u32) -> u64 {
    let Some(t) = first_output_time_hns else {
        return 0;
    };
    if !(-10_000_000..0).contains(&t) {
        return 0;
    }
    let samples = (-t) as u128 * rate as u128 / 10_000_000;
    // Round to the nearest whole frame.
    ((samples + AAC_FRAME_SAMPLES as u128 / 2) / AAC_FRAME_SAMPLES as u128) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn priming_from_first_output_time() {
        assert_eq!(priming_frames(None, 48_000), 0);
        assert_eq!(priming_frames(Some(0), 48_000), 0);
        assert_eq!(priming_frames(Some(213_333), 48_000), 0);
        // 1024 samples at 48 kHz = 213333 hns.
        assert_eq!(priming_frames(Some(-213_333), 48_000), 1);
        // 2112 samples (common AAC encoder delay) rounds to 2 frames.
        assert_eq!(priming_frames(Some(-440_000), 48_000), 2);
        assert_eq!(priming_frames(Some(-20_000_000), 48_000), 0);
    }

    #[test]
    fn known_configs() {
        assert_eq!(aac_lc_asc(48_000, 2).unwrap(), vec![0x11, 0x90]);
        assert_eq!(aac_lc_asc(44_100, 2).unwrap(), vec![0x12, 0x10]);
        assert_eq!(aac_lc_asc(48_000, 1).unwrap(), vec![0x11, 0x88]);
        assert!(aac_lc_asc(47_000, 2).is_err());
        assert!(aac_lc_asc(48_000, 0).is_err());
    }

    #[test]
    fn parses_mf_user_data() {
        let mut blob = vec![0u8; HEAACWAVEINFO_PREFIX];
        blob.extend_from_slice(&[0x11, 0x90]);
        assert_eq!(
            asc_from_mf_user_data(&blob, 48_000, 2),
            Some(vec![0x11, 0x90])
        );
        // Wrong rate or too short is rejected.
        assert_eq!(asc_from_mf_user_data(&blob, 44_100, 2), None);
        assert_eq!(asc_from_mf_user_data(&blob[..13], 48_000, 2), None);
        assert_eq!(asc_from_mf_user_data(&[], 48_000, 2), None);
    }
}
