//! Fragmented MP4 (ISO BMFF) writer and parser.
//!
//! Each segment file is self-contained and playable on its own:
//!   ftyp + moov(mvhd, trak video [+ trak audio], mvex) + N x (moof + mdat)
//! One fragment per video GOP. Video timescale 90000, audio timescale =
//! sample rate. Brands: iso6, mp41 (not `cmfc`: CMAF allows one track per
//! file and these are muxed A+V). The server serves them in HLS with
//! EXT-X-MAP and EXT-X-BYTERANGE, using `ProbeReport::fragment_ranges`.
//!
//! Stability: the segmenter, recovery and the server's verifier use the
//! public items of this module; extend them, do not change them.
//!
//! Durability: [`Fmp4Writer::write_fragment`] writes the whole fragment with
//! one `write_all` and then `sync_data`s the file, so after a process kill
//! or a power loss the file is "init + K whole fragments + possibly one torn
//! or zero-filled fragment", where K includes every fragment whose write
//! returned. [`salvage`] finds the end of the K-th fragment and truncates
//! there; at most the GOP being written is lost.
//!
//! Hostile input: [`probe`] is run by the server on uploaded files. Every
//! size, count and offset read from the file is bounds-checked with checked
//! arithmetic and capped, so a crafted file can end the scan early but can
//! never panic, spin or allocate without bound.
//!
//! # Implementation notes
//!
//! - Box references are ISO/IEC 14496-12 (ISOBMFF) and 14496-15 (avcC).
//! - The video sample entry carries a `colr` (nclx) box declaring BT.709
//!   primaries, transfer and matrix with limited range, which is what the
//!   capture pipeline produces.
//! - Timestamps are converted from HNS to track ticks from the absolute
//!   decode time of each sample, never by accumulating rounded durations,
//!   so long recordings cannot drift.

use crate::codec::h264;
use crate::media::{AudioTrackConfig, EncodedSample, TrackKind, VideoTrackConfig};
use crate::model::HNS_PER_SEC;
use anyhow::{bail, ensure, Context};
use sha2::{Digest, Sha256};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// One complete moof+mdat pair.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FragmentInfo {
    /// Byte offset of the moof box.
    pub offset: u64,
    /// Byte length of moof + mdat.
    pub len: u64,
    /// Video base decode time, HNS.
    pub start_hns: i64,
    /// Sum of video sample durations, HNS.
    pub duration_hns: i64,
}

/// Result of scanning a segment file. HNS values are converted from 90 kHz
/// ticks, so compare them with `SegmentInfo` using a tolerance of one tick
/// (112 HNS), never exactly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeReport {
    /// Byte length of ftyp+moov.
    pub init_len: u64,
    pub fragments: u32,
    /// One entry per complete fragment, in file order.
    pub fragment_ranges: Vec<FragmentInfo>,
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

pub const VIDEO_TRACK_ID: u32 = 1;
pub const AUDIO_TRACK_ID: u32 = 2;
pub const VIDEO_TIMESCALE: u32 = 90_000;
/// Samples per AAC-LC frame; the default audio sample duration in ticks.
pub const AAC_FRAME_SAMPLES: u32 = 1024;

// Sample flags (14496-12 8.8.3.1). Sync: sample_depends_on = 2 (depends on
// nothing). Non-sync: sample_depends_on = 1 and sample_is_non_sync_sample = 1.
const FLAGS_SYNC: u32 = 0x0200_0000;
const FLAGS_NON_SYNC: u32 = 0x0101_0000;

// tfhd / trun flag bits.
const TFHD_BASE_DATA_OFFSET: u32 = 0x00_0001;
const TFHD_SAMPLE_DESC_INDEX: u32 = 0x00_0002;
const TFHD_DEFAULT_DURATION: u32 = 0x00_0008;
const TFHD_DEFAULT_SIZE: u32 = 0x00_0010;
const TFHD_DEFAULT_FLAGS: u32 = 0x00_0020;
const TFHD_DEFAULT_BASE_IS_MOOF: u32 = 0x02_0000;
const TRUN_DATA_OFFSET: u32 = 0x00_0001;
const TRUN_FIRST_SAMPLE_FLAGS: u32 = 0x00_0004;
const TRUN_DURATION: u32 = 0x00_0100;
const TRUN_SIZE: u32 = 0x00_0200;
const TRUN_FLAGS: u32 = 0x00_0400;
const TRUN_CTO: u32 = 0x00_0800;

/// Convert HNS to ticks of `timescale`, rounding to nearest (ties away from zero).
pub fn hns_to_ticks(hns: i64, timescale: u32) -> i64 {
    round_div(
        i128::from(hns) * i128::from(timescale),
        i128::from(HNS_PER_SEC),
    )
}

/// Convert ticks of `timescale` to HNS, rounding to nearest (ties away from zero).
pub fn ticks_to_hns(ticks: i64, timescale: u32) -> i64 {
    round_div(
        i128::from(ticks) * i128::from(HNS_PER_SEC),
        i128::from(timescale.max(1)),
    )
}

fn round_div(n: i128, d: i128) -> i64 {
    let q = if n >= 0 {
        (n + d / 2) / d
    } else {
        -((-n + d / 2) / d)
    };
    q.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

// ---------------------------------------------------------------------------
// Box writing
// ---------------------------------------------------------------------------

/// Append a box: 32-bit size placeholder, type, body from `f`, then patch size.
fn bx(buf: &mut Vec<u8>, fourcc: &[u8; 4], f: impl FnOnce(&mut Vec<u8>)) {
    let start = buf.len();
    buf.extend_from_slice(&[0, 0, 0, 0]);
    buf.extend_from_slice(fourcc);
    f(buf);
    let size = (buf.len() - start) as u32;
    buf[start..start + 4].copy_from_slice(&size.to_be_bytes());
}

/// Append a full box (box + version + 24-bit flags).
fn fbx(buf: &mut Vec<u8>, fourcc: &[u8; 4], version: u8, flags: u32, f: impl FnOnce(&mut Vec<u8>)) {
    bx(buf, fourcc, |b| {
        b.push(version);
        b.extend_from_slice(&flags.to_be_bytes()[1..]);
        f(b);
    })
}

fn u16be(b: &mut Vec<u8>, v: u16) {
    b.extend_from_slice(&v.to_be_bytes());
}
fn u32be(b: &mut Vec<u8>, v: u32) {
    b.extend_from_slice(&v.to_be_bytes());
}
fn u64be(b: &mut Vec<u8>, v: u64) {
    b.extend_from_slice(&v.to_be_bytes());
}
fn zeros(b: &mut Vec<u8>, n: usize) {
    b.resize(b.len() + n, 0);
}

/// Unity transformation matrix used by mvhd and tkhd.
fn matrix(b: &mut Vec<u8>) {
    for v in [0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
        u32be(b, v);
    }
}

/// ftyp + moov for the given tracks.
fn build_init(
    video: &VideoTrackConfig,
    audio: Option<&AudioTrackConfig>,
) -> anyhow::Result<Vec<u8>> {
    let avcc = build_avcc(video)?;
    let esds = audio.map(build_esds).transpose()?;
    let mut b = Vec::with_capacity(1024);
    bx(&mut b, b"ftyp", |b| {
        b.extend_from_slice(b"iso6");
        u32be(b, 0); // minor version
        b.extend_from_slice(b"iso6mp41");
    });
    bx(&mut b, b"moov", |b| {
        fbx(b, b"mvhd", 0, 0, |b| {
            u32be(b, 0); // creation_time
            u32be(b, 0); // modification_time
            u32be(b, 1000); // timescale
            u32be(b, 0); // duration: unknown, fragments carry the media
            u32be(b, 0x0001_0000); // rate 1.0
            u16be(b, 0x0100); // volume 1.0
            zeros(b, 10);
            matrix(b);
            zeros(b, 24); // pre_defined
            u32be(b, if audio.is_some() { 3 } else { 2 }); // next_track_ID
        });
        trak(
            b,
            VIDEO_TRACK_ID,
            VIDEO_TIMESCALE,
            video.width,
            video.height,
            |b| avc1(b, video, &avcc),
        );
        if let (Some(a), Some(esds)) = (audio, esds.as_ref()) {
            trak(b, AUDIO_TRACK_ID, a.sample_rate, 0, 0, |b| mp4a(b, a, esds));
        }
        bx(b, b"mvex", |b| {
            let mut ids = vec![VIDEO_TRACK_ID];
            if audio.is_some() {
                ids.push(AUDIO_TRACK_ID);
            }
            for id in ids {
                fbx(b, b"trex", 0, 0, |b| {
                    u32be(b, id);
                    u32be(b, 1); // default_sample_description_index
                    u32be(b, 0); // default_sample_duration
                    u32be(b, 0); // default_sample_size
                    u32be(b, 0); // default_sample_flags
                });
            }
        });
    });
    Ok(b)
}

/// One trak. `width`/`height` of 0 mean audio.
fn trak(
    b: &mut Vec<u8>,
    track_id: u32,
    timescale: u32,
    width: u32,
    height: u32,
    sample_entry: impl FnOnce(&mut Vec<u8>),
) {
    let is_video = width != 0;
    bx(b, b"trak", |b| {
        // flags: track_enabled | track_in_movie
        fbx(b, b"tkhd", 0, 0x3, |b| {
            u32be(b, 0); // creation_time
            u32be(b, 0); // modification_time
            u32be(b, track_id);
            u32be(b, 0); // reserved
            u32be(b, 0); // duration
            zeros(b, 8);
            u16be(b, 0); // layer
            u16be(b, 0); // alternate_group
            u16be(b, if is_video { 0 } else { 0x0100 }); // volume
            u16be(b, 0);
            matrix(b);
            u32be(b, width << 16);
            u32be(b, height << 16);
        });
        bx(b, b"mdia", |b| {
            fbx(b, b"mdhd", 0, 0, |b| {
                u32be(b, 0);
                u32be(b, 0);
                u32be(b, timescale);
                u32be(b, 0); // duration
                u16be(b, 0x55c4); // language "und", packed ISO-639-2/T
                u16be(b, 0);
            });
            fbx(b, b"hdlr", 0, 0, |b| {
                u32be(b, 0); // pre_defined
                b.extend_from_slice(if is_video { b"vide" } else { b"soun" });
                zeros(b, 12);
                b.extend_from_slice(if is_video {
                    b"VideoHandler\0".as_slice()
                } else {
                    b"SoundHandler\0".as_slice()
                });
            });
            bx(b, b"minf", |b| {
                if is_video {
                    fbx(b, b"vmhd", 0, 1, |b| zeros(b, 8));
                } else {
                    fbx(b, b"smhd", 0, 0, |b| zeros(b, 4));
                }
                bx(b, b"dinf", |b| {
                    fbx(b, b"dref", 0, 0, |b| {
                        u32be(b, 1);
                        fbx(b, b"url ", 0, 1, |_| {}); // self-contained
                    });
                });
                bx(b, b"stbl", |b| {
                    fbx(b, b"stsd", 0, 0, |b| {
                        u32be(b, 1);
                        sample_entry(b);
                    });
                    // Sample tables are empty: all samples live in fragments.
                    fbx(b, b"stts", 0, 0, |b| u32be(b, 0));
                    fbx(b, b"stsc", 0, 0, |b| u32be(b, 0));
                    fbx(b, b"stsz", 0, 0, |b| {
                        u32be(b, 0);
                        u32be(b, 0);
                    });
                    fbx(b, b"stco", 0, 0, |b| u32be(b, 0));
                });
            });
        });
    });
}

fn avc1(b: &mut Vec<u8>, v: &VideoTrackConfig, avcc: &[u8]) {
    bx(b, b"avc1", |b| {
        zeros(b, 6);
        u16be(b, 1); // data_reference_index
        zeros(b, 16); // pre_defined + reserved
        u16be(b, v.width as u16);
        u16be(b, v.height as u16);
        u32be(b, 0x0048_0000); // 72 dpi
        u32be(b, 0x0048_0000);
        u32be(b, 0);
        u16be(b, 1); // frame_count
        let mut name = [0u8; 32];
        let label = b"segcap";
        name[0] = label.len() as u8;
        name[1..=label.len()].copy_from_slice(label);
        b.extend_from_slice(&name);
        u16be(b, 0x0018); // depth
        u16be(b, 0xffff); // pre_defined = -1
        bx(b, b"avcC", |b| b.extend_from_slice(avcc));
        // nclx: BT.709 primaries (1), transfer (1), matrix (1), limited range.
        bx(b, b"colr", |b| {
            b.extend_from_slice(b"nclx");
            u16be(b, 1);
            u16be(b, 1);
            u16be(b, 1);
            b.push(0); // full_range_flag = 0, reserved = 0
        });
    });
}

/// AVCDecoderConfigurationRecord (14496-15 5.3.3.1).
fn build_avcc(v: &VideoTrackConfig) -> anyhow::Result<Vec<u8>> {
    ensure!(v.sps.len() >= 4, "SPS too short");
    ensure!(!v.pps.is_empty(), "empty PPS");
    ensure!(
        v.sps.len() <= 0xffff && v.pps.len() <= 0xffff,
        "parameter set too large"
    );
    ensure!(
        v.width > 0 && v.height > 0 && v.width <= 0xffff && v.height <= 0xffff,
        "bad video size"
    );
    ensure!(
        v.fps > 0 && v.fps <= VIDEO_TIMESCALE,
        "fps must be in 1..={VIDEO_TIMESCALE}"
    );
    let mut b = vec![
        1,        // configurationVersion
        v.sps[1], // AVCProfileIndication
        v.sps[2], // profile_compatibility
        v.sps[3], // AVCLevelIndication
        0xfc | 3, // lengthSizeMinusOne = 3 (4-byte NAL lengths)
        0xe0 | 1, // one SPS
    ];
    u16be(&mut b, v.sps.len() as u16);
    b.extend_from_slice(&v.sps);
    b.push(1); // one PPS
    u16be(&mut b, v.pps.len() as u16);
    b.extend_from_slice(&v.pps);
    if h264::is_high_profile(v.sps[1]) {
        // High profiles require chroma format and bit depth. Fall back to
        // 4:2:0 8-bit if the SPS cannot be parsed (decoders use the SPS anyway).
        let (chroma, luma, chroma_depth) = match h264::parse_sps(&v.sps) {
            Ok(s) => (
                s.chroma_format_idc as u8,
                s.bit_depth_luma_minus8 as u8,
                s.bit_depth_chroma_minus8 as u8,
            ),
            Err(_) => (1, 0, 0),
        };
        b.push(0xfc | (chroma & 3));
        b.push(0xf8 | (luma & 7));
        b.push(0xf8 | (chroma_depth & 7));
        b.push(0); // numOfSequenceParameterSetExt
    }
    Ok(b)
}

fn mp4a(b: &mut Vec<u8>, a: &AudioTrackConfig, esds: &[u8]) {
    bx(b, b"mp4a", |b| {
        zeros(b, 6);
        u16be(b, 1); // data_reference_index
        zeros(b, 8);
        u16be(b, a.channels);
        u16be(b, 16); // samplesize
        u16be(b, 0);
        u16be(b, 0);
        // 16.16 sample rate; rates above 65535 Hz do not fit and are signalled
        // by the timescale and AudioSpecificConfig instead.
        u32be(
            b,
            if a.sample_rate <= 0xffff {
                a.sample_rate << 16
            } else {
                0
            },
        );
        b.extend_from_slice(esds);
    });
}

/// MPEG-4 descriptor with expandable size field (14496-1 8.3.3).
fn descriptor(b: &mut Vec<u8>, tag: u8, body: &[u8]) {
    b.push(tag);
    let len = body.len();
    let mut groups = Vec::with_capacity(4);
    let mut n = len;
    loop {
        groups.push((n & 0x7f) as u8);
        n >>= 7;
        if n == 0 {
            break;
        }
    }
    for (i, g) in groups.iter().rev().enumerate() {
        let more = i + 1 < groups.len();
        b.push(if more { g | 0x80 } else { *g });
    }
    b.extend_from_slice(body);
}

fn build_esds(a: &AudioTrackConfig) -> anyhow::Result<Vec<u8>> {
    ensure!(a.sample_rate > 0, "audio sample rate must be positive");
    ensure!(a.channels > 0, "audio channel count must be positive");
    ensure!(
        !a.audio_specific_config.is_empty(),
        "empty AudioSpecificConfig"
    );
    let mut dsi = Vec::new();
    descriptor(&mut dsi, 0x05, &a.audio_specific_config);
    let mut dcd = vec![
        0x40,            // objectTypeIndication: MPEG-4 Audio
        (0x05 << 2) | 1, // streamType audio, upStream 0, reserved 1
    ];
    dcd.extend_from_slice(&[0, 0, 0]); // bufferSizeDB
    u32be(&mut dcd, 0); // maxBitrate (unknown)
    u32be(&mut dcd, 0); // avgBitrate (variable)
    dcd.extend_from_slice(&dsi);
    let mut es = Vec::new();
    u16be(&mut es, AUDIO_TRACK_ID as u16); // ES_ID
    es.push(0); // no stream dependence, URL or OCR
    descriptor(&mut es, 0x04, &dcd);
    descriptor(&mut es, 0x06, &[0x02]); // SLConfigDescriptor, predefined = MP4
    let mut esd = Vec::new();
    descriptor(&mut esd, 0x03, &es);
    let mut b = Vec::new();
    fbx(&mut b, b"esds", 0, 0, |b| b.extend_from_slice(&esd));
    Ok(b)
}

// ---------------------------------------------------------------------------
// Fragment writing
// ---------------------------------------------------------------------------

struct TrunEntry {
    duration: u32,
    size: u32,
    flags: u32,
    cto: i32,
}

/// Per-track plan for one traf.
struct TrackRun<'a> {
    track_id: u32,
    base_decode_time: u64,
    /// Tick just past the last sample (base + sum of durations).
    end_ticks: u64,
    entries: Vec<TrunEntry>,
    samples: Vec<&'a EncodedSample>,
    has_cto: bool,
}

/// Build the run for one track. Each sample's duration runs to the next
/// sample's dts; the last sample uses its own `duration`, or `nominal_ticks`
/// if that is not positive. Every duration must come out as at least one
/// tick, and the first dts must be after `prev_last_dts_ticks` (the last
/// sample of this track in the previous fragment).
fn plan_track<'a>(
    track_id: u32,
    timescale: u32,
    samples: Vec<&'a EncodedSample>,
    nominal_ticks: u32,
    is_video: bool,
    prev_last_dts_ticks: Option<i64>,
) -> anyhow::Result<TrackRun<'a>> {
    let mut entries = Vec::with_capacity(samples.len());
    let mut has_cto = false;
    let mut base = 0u64;
    let mut end = 0u64;
    for (i, s) in samples.iter().enumerate() {
        ensure!(s.dts >= 0, "negative dts {} on track {track_id}", s.dts);
        // An empty sample can never be decoded, and salvage would read a
        // fragment holding one as corrupt.
        ensure!(
            !s.data.is_empty(),
            "empty sample at dts {} on track {track_id}",
            s.dts
        );
        ensure!(
            u32::try_from(s.data.len()).is_ok(),
            "sample of {} bytes at dts {} on track {track_id} is too large",
            s.data.len(),
            s.dts
        );
        let t = hns_to_ticks(s.dts, timescale);
        if i == 0 {
            if let Some(prev) = prev_last_dts_ticks {
                ensure!(
                    t > prev,
                    "dts goes backwards across fragments on track {track_id} \
                     ({t} ticks after {prev})"
                );
            }
            base = t as u64;
        }
        let duration = match samples.get(i + 1) {
            Some(next) => {
                ensure!(
                    next.dts > s.dts,
                    "dts not increasing on track {track_id}: {} then {}",
                    s.dts,
                    next.dts
                );
                hns_to_ticks(next.dts, timescale) - t
            }
            None if s.duration > 0 => {
                let end_hns = s
                    .dts
                    .checked_add(s.duration)
                    .context("dts + duration overflows")?;
                hns_to_ticks(end_hns, timescale) - t
            }
            None => i64::from(nominal_ticks),
        };
        ensure!(
            duration > 0,
            "sample at dts {} on track {track_id} lasts less than one tick of 1/{timescale} s",
            s.dts
        );
        let cto = hns_to_ticks(s.pts, timescale) - t;
        has_cto |= cto != 0;
        let flags = if !is_video || s.keyframe {
            FLAGS_SYNC
        } else {
            FLAGS_NON_SYNC
        };
        let duration = u32::try_from(duration).context("sample duration out of range")?;
        end = (t as u64)
            .checked_add(u64::from(duration))
            .context("decode time overflows")?;
        entries.push(TrunEntry {
            duration,
            size: u32::try_from(s.data.len()).context("sample too large")?,
            flags,
            cto: i32::try_from(cto).context("composition offset out of range")?,
        });
    }
    Ok(TrackRun {
        track_id,
        base_decode_time: base,
        end_ticks: end,
        entries,
        samples,
        has_cto,
    })
}

/// Serialize moof + mdat for the planned tracks.
fn build_fragment(sequence: u32, runs: &[TrackRun<'_>]) -> anyhow::Result<Vec<u8>> {
    let payload_len: u64 = runs
        .iter()
        .flat_map(|r| r.entries.iter())
        .map(|e| u64::from(e.size))
        .sum();
    let mut moof =
        Vec::with_capacity(128 + runs.iter().map(|r| r.entries.len() * 16).sum::<usize>());
    // Positions of each trun's data_offset field, to patch once moof's size is known.
    let mut offset_fields = Vec::with_capacity(runs.len());
    bx(&mut moof, b"moof", |b| {
        fbx(b, b"mfhd", 0, 0, |b| u32be(b, sequence));
        for r in runs {
            bx(b, b"traf", |b| {
                fbx(b, b"tfhd", 0, TFHD_DEFAULT_BASE_IS_MOOF, |b| {
                    u32be(b, r.track_id)
                });
                fbx(b, b"tfdt", 1, 0, |b| u64be(b, r.base_decode_time));
                let mut flags = TRUN_DATA_OFFSET | TRUN_DURATION | TRUN_SIZE | TRUN_FLAGS;
                if r.has_cto {
                    flags |= TRUN_CTO;
                }
                // Version 1 makes composition offsets signed.
                fbx(b, b"trun", u8::from(r.has_cto), flags, |b| {
                    u32be(b, r.entries.len() as u32);
                    offset_fields.push(b.len());
                    u32be(b, 0); // data_offset placeholder
                    for e in &r.entries {
                        u32be(b, e.duration);
                        u32be(b, e.size);
                        u32be(b, e.flags);
                        if r.has_cto {
                            b.extend_from_slice(&e.cto.to_be_bytes());
                        }
                    }
                });
            });
        }
    });
    let mdat_header_len: u64 = if payload_len + 8 > u64::from(u32::MAX) {
        16
    } else {
        8
    };
    // default-base-is-moof: offsets are relative to the first byte of moof.
    let mut offset = moof.len() as u64 + mdat_header_len;
    for (r, &field) in runs.iter().zip(&offset_fields) {
        let v = i32::try_from(offset).context("fragment too large for 32-bit data_offset")?;
        moof[field..field + 4].copy_from_slice(&v.to_be_bytes());
        offset += r.entries.iter().map(|e| u64::from(e.size)).sum::<u64>();
    }

    let mut out = Vec::with_capacity(moof.len() + 16 + payload_len as usize);
    out.extend_from_slice(&moof);
    if mdat_header_len == 16 {
        u32be(&mut out, 1);
        out.extend_from_slice(b"mdat");
        u64be(&mut out, payload_len + 16);
    } else {
        u32be(&mut out, (payload_len + 8) as u32);
        out.extend_from_slice(b"mdat");
    }
    for r in runs {
        for s in &r.samples {
            out.extend_from_slice(&s.data);
        }
    }
    Ok(out)
}

/// Per-track state the writer keeps across fragments.
#[derive(Debug, Clone, Copy, Default)]
struct TrackState {
    /// dts (ticks) of the last sample written.
    last_dts: Option<i64>,
    /// First sample's dts and the end of the last sample, in ticks.
    first_ticks: Option<u64>,
    end_ticks: u64,
}

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InjectFailure {
    /// Write half the fragment, then fail; rollback works.
    PartialWrite,
    /// Write half the fragment, then fail, and the rollback fails too.
    PartialWriteNoRollback,
}

/// Writes one segment file. Not thread-safe; owned by the segmenter.
pub struct Fmp4Writer {
    file: File,
    path: PathBuf,
    hasher: Sha256,
    /// Bytes written and synced so far (init + whole fragments).
    len: u64,
    sequence: u32,
    nominal_video_ticks: u32,
    audio_rate: Option<u32>,
    video: TrackState,
    audio: TrackState,
    /// Set if a failed write could not be rolled back; the file then has a
    /// torn tail and further appends would be unreachable by `probe`.
    poisoned: bool,
    #[cfg(test)]
    inject: Option<InjectFailure>,
}

impl Fmp4Writer {
    /// Create the file (failing if it already exists: a path collision must
    /// never wipe an earlier segment) and write the init segment.
    pub fn create(
        path: &Path,
        video: &VideoTrackConfig,
        audio: Option<&AudioTrackConfig>,
    ) -> anyhow::Result<Self> {
        let init = build_init(video, audio)?;
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .with_context(|| format!("create {}", path.display()))?;
        file.write_all(&init)
            .with_context(|| format!("write init segment to {}", path.display()))?;
        file.sync_data()
            .with_context(|| format!("fsync {}", path.display()))?;
        let mut hasher = Sha256::new();
        hasher.update(&init);
        Ok(Self {
            file,
            path: path.to_path_buf(),
            hasher,
            len: init.len() as u64,
            sequence: 0,
            nominal_video_ticks: (VIDEO_TIMESCALE / video.fps).max(1),
            audio_rate: audio.map(|a| a.sample_rate),
            video: TrackState::default(),
            audio: TrackState::default(),
            poisoned: false,
            #[cfg(test)]
            inject: None,
        })
    }

    /// Write one fragment containing these samples (video GOP + overlapping
    /// audio) and `sync_data` the file before returning, so the fragment
    /// survives a process kill and a power loss.
    ///
    /// Within each track samples must have strictly increasing dts, also
    /// across fragments. Each sample lasts until the next one; the last
    /// sample of a track uses its `duration`, or the nominal frame duration
    /// (video) or 1024 samples (AAC) when that is not positive. Every
    /// duration must be at least one tick. Rejected input writes nothing.
    pub fn write_fragment(&mut self, samples: &[EncodedSample]) -> anyhow::Result<()> {
        ensure!(
            !self.poisoned,
            "writer for {} failed earlier",
            self.path.display()
        );
        ensure!(!samples.is_empty(), "empty fragment");
        let video: Vec<_> = samples
            .iter()
            .filter(|s| s.track == TrackKind::Video)
            .collect();
        let audio: Vec<_> = samples
            .iter()
            .filter(|s| s.track == TrackKind::Audio)
            .collect();
        let mut runs = Vec::with_capacity(2);
        if !video.is_empty() {
            runs.push(plan_track(
                VIDEO_TRACK_ID,
                VIDEO_TIMESCALE,
                video,
                self.nominal_video_ticks,
                true,
                self.video.last_dts,
            )?);
        }
        if !audio.is_empty() {
            let Some(rate) = self.audio_rate else {
                bail!("audio sample but the file has no audio track");
            };
            runs.push(plan_track(
                AUDIO_TRACK_ID,
                rate,
                audio,
                AAC_FRAME_SAMPLES,
                false,
                self.audio.last_dts,
            )?);
        }
        let sequence = self.sequence + 1;
        let frag = build_fragment(sequence, &runs)?;

        if let Err(e) = self.write_and_sync(&frag) {
            // Roll back a partial write so the next fragment lands on a box
            // boundary. If even that fails, refuse further writes.
            let rolled_back = self.rollback().is_ok();
            self.poisoned = !rolled_back;
            return Err(e).with_context(|| format!("write fragment to {}", self.path.display()));
        }
        self.hasher.update(&frag);
        self.len += frag.len() as u64;
        self.sequence = sequence;
        for r in &runs {
            let st = if r.track_id == VIDEO_TRACK_ID {
                &mut self.video
            } else {
                &mut self.audio
            };
            st.first_ticks.get_or_insert(r.base_decode_time);
            st.end_ticks = r.end_ticks;
            st.last_dts = r.samples.last().map(|s| {
                hns_to_ticks(
                    s.dts,
                    if r.track_id == VIDEO_TRACK_ID {
                        VIDEO_TIMESCALE
                    } else {
                        self.audio_rate.unwrap_or(1)
                    },
                )
            });
        }
        Ok(())
    }

    fn write_and_sync(&mut self, frag: &[u8]) -> std::io::Result<()> {
        #[cfg(test)]
        if let Some(inject) = self.inject {
            let _ = inject;
            self.file.write_all(&frag[..frag.len() / 2])?;
            return Err(std::io::Error::other("injected write failure"));
        }
        self.file.write_all(frag)?;
        // One fdatasync per fragment (about one per second): the fragment is
        // on stable storage before the caller is told it was written.
        self.file.sync_data()
    }

    fn rollback(&mut self) -> std::io::Result<()> {
        #[cfg(test)]
        if self.inject == Some(InjectFailure::PartialWriteNoRollback) {
            return Err(std::io::Error::other("injected rollback failure"));
        }
        self.file.set_len(self.len)?;
        self.file.seek(SeekFrom::Start(self.len))?;
        Ok(())
    }

    /// Bytes written so far.
    pub fn len(&self) -> u64 {
        self.len
    }

    /// True until the first fragment is written.
    pub fn is_empty(&self) -> bool {
        self.sequence == 0
    }

    /// Number of fragments written so far.
    pub fn fragments(&self) -> u32 {
        self.sequence
    }

    /// Video span written so far, in HNS converted from ticks: (start, end).
    /// Matches what [`probe`] reports for the file, exactly.
    pub fn video_span_hns(&self) -> Option<(i64, i64)> {
        let first = self.video.first_ticks?;
        Some((
            ticks_to_hns(first as i64, VIDEO_TIMESCALE),
            ticks_to_hns(self.video.end_ticks as i64, VIDEO_TIMESCALE),
        ))
    }

    /// fsync and close. Returns file size.
    pub fn finish(self) -> anyhow::Result<u64> {
        self.finish_with_sha256().map(|(len, _)| len)
    }

    /// fsync and close. Returns file size and the lowercase hex SHA-256 of
    /// every byte written, computed incrementally so sealing a segment does
    /// not need to read it back.
    pub fn finish_with_sha256(mut self) -> anyhow::Result<(u64, String)> {
        ensure!(
            !self.poisoned,
            "writer for {} failed earlier",
            self.path.display()
        );
        self.file.flush()?;
        self.file
            .sync_all()
            .with_context(|| format!("fsync {}", self.path.display()))?;
        Ok((self.len, hex::encode(self.hasher.finalize())))
    }
}

// ---------------------------------------------------------------------------
// Parsing
// ---------------------------------------------------------------------------

/// The file is not (or not yet) a valid segment. Distinct from I/O errors so
/// that salvage can tell "nothing playable" from "could not read the disk".
#[derive(Debug, thiserror::Error)]
#[error("malformed fMP4: {0}")]
pub struct FormatError(pub String);

fn malformed(msg: impl Into<String>) -> FormatError {
    FormatError(msg.into())
}

/// Bounds-checked big-endian reader over a box payload.
struct Rd<'a> {
    d: &'a [u8],
    p: usize,
}

impl<'a> Rd<'a> {
    fn new(d: &'a [u8]) -> Self {
        Self { d, p: 0 }
    }
    fn take(&mut self, n: usize) -> Result<&'a [u8], FormatError> {
        let end = self.p.checked_add(n).filter(|&e| e <= self.d.len());
        let end = end.ok_or_else(|| malformed("box payload too short"))?;
        let s = &self.d[self.p..end];
        self.p = end;
        Ok(s)
    }
    fn u16(&mut self) -> Result<u16, FormatError> {
        let b = self.take(2)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }
    fn u32(&mut self) -> Result<u32, FormatError> {
        let b = self.take(4)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }
    fn u64(&mut self) -> Result<u64, FormatError> {
        let b = self.take(8)?;
        let mut a = [0u8; 8];
        a.copy_from_slice(b);
        Ok(u64::from_be_bytes(a))
    }
    fn skip(&mut self, n: usize) -> Result<(), FormatError> {
        self.take(n).map(|_| ())
    }
    /// version, flags of a full box.
    fn full(&mut self) -> Result<(u8, u32), FormatError> {
        let v = self.u32()?;
        Ok(((v >> 24) as u8, v & 0x00ff_ffff))
    }
}

/// Iterate the child boxes of an in-memory payload.
/// A child box: type and payload.
type ChildBox<'a> = ([u8; 4], &'a [u8]);

fn children(payload: &[u8]) -> Result<Vec<ChildBox<'_>>, FormatError> {
    let mut out = Vec::new();
    let mut r = Rd::new(payload);
    while r.p < payload.len() {
        let start = r.p;
        let size32 = r.u32()?;
        let mut t = [0u8; 4];
        t.copy_from_slice(r.take(4)?);
        let size = match size32 {
            0 => (payload.len() - start) as u64,
            1 => r.u64()?,
            n => u64::from(n),
        };
        let header = (r.p - start) as u64;
        if size < header || start as u64 + size > payload.len() as u64 {
            return Err(malformed(format!(
                "child box {} has bad size {size}",
                String::from_utf8_lossy(&t)
            )));
        }
        let end = start + size as usize;
        out.push((t, &payload[r.p..end]));
        r.p = end;
    }
    Ok(out)
}

fn child<'a>(payload: &'a [u8], t: &[u8; 4]) -> Result<Option<&'a [u8]>, FormatError> {
    Ok(children(payload)?
        .into_iter()
        .find(|(ty, _)| ty == t)
        .map(|(_, p)| p))
}

#[derive(Debug, Clone, Default)]
struct TrackInfo {
    id: u32,
    handler: [u8; 4],
    timescale: u32,
    width: u32,
    height: u32,
    default_duration: u32,
    default_size: u32,
}

fn parse_trak(p: &[u8]) -> Result<TrackInfo, FormatError> {
    let mut t = TrackInfo::default();
    let tkhd = child(p, b"tkhd")?.ok_or_else(|| malformed("trak without tkhd"))?;
    let mut r = Rd::new(tkhd);
    let (version, _) = r.full()?;
    r.skip(if version == 1 { 16 } else { 8 })?;
    t.id = r.u32()?;
    if tkhd.len() >= 8 {
        let mut r = Rd::new(&tkhd[tkhd.len() - 8..]);
        t.width = r.u32()? >> 16;
        t.height = r.u32()? >> 16;
    }
    let mdia = child(p, b"mdia")?.ok_or_else(|| malformed("trak without mdia"))?;
    let mdhd = child(mdia, b"mdhd")?.ok_or_else(|| malformed("mdia without mdhd"))?;
    let mut r = Rd::new(mdhd);
    let (version, _) = r.full()?;
    r.skip(if version == 1 { 16 } else { 8 })?;
    t.timescale = r.u32()?;
    if t.timescale == 0 {
        return Err(malformed("timescale 0"));
    }
    let hdlr = child(mdia, b"hdlr")?.ok_or_else(|| malformed("mdia without hdlr"))?;
    let mut r = Rd::new(hdlr);
    r.full()?;
    r.skip(4)?;
    t.handler.copy_from_slice(r.take(4)?);
    // Prefer the coded size from the visual sample entry over tkhd.
    let stsd = child(mdia, b"minf")?
        .map(|m| child(m, b"stbl"))
        .transpose()?
        .flatten()
        .map(|s| child(s, b"stsd"))
        .transpose()?
        .flatten();
    if let (Some(stsd), b"vide") = (stsd, &t.handler) {
        let mut r = Rd::new(stsd);
        r.full()?;
        if r.u32()? > 0 {
            let entries = children(&stsd[r.p..])?;
            if let Some((_, entry)) = entries.first() {
                let mut r = Rd::new(entry);
                r.skip(24)?;
                let w = u32::from(r.u16()?);
                let h = u32::from(r.u16()?);
                if w > 0 && h > 0 {
                    t.width = w;
                    t.height = h;
                }
            }
        }
    }
    Ok(t)
}

fn parse_moov(p: &[u8]) -> Result<Vec<TrackInfo>, FormatError> {
    let mut tracks: Vec<TrackInfo> = Vec::new();
    for (t, body) in children(p)? {
        if &t == b"trak" {
            if tracks.len() >= MAX_TRACKS {
                return Err(malformed("too many tracks"));
            }
            let tr = parse_trak(body)?;
            if tracks.iter().any(|o| o.id == tr.id) {
                return Err(malformed(format!("duplicate track id {}", tr.id)));
            }
            tracks.push(tr);
        }
    }
    if let Some(mvex) = child(p, b"mvex")? {
        for (t, body) in children(mvex)? {
            if &t == b"trex" {
                let mut r = Rd::new(body);
                r.full()?;
                let id = r.u32()?;
                let _desc = r.u32()?;
                let dur = r.u32()?;
                let size = r.u32()?;
                if let Some(tr) = tracks.iter_mut().find(|tr| tr.id == id) {
                    tr.default_duration = dur;
                    tr.default_size = size;
                }
            }
        }
    }
    Ok(tracks)
}

/// Hostile-input limits. The server runs [`probe`] on uploaded files, so no
/// field may make it allocate, loop or compute without bound.
/// Samples per moof, summed over all its truns and trafs.
const MAX_SAMPLES_PER_MOOF: u32 = 1_000_000;
/// Tracks per file; segcap writes two. Bounds every per-traf track lookup.
const MAX_TRACKS: usize = 8;
/// Top-level boxes skipped (free, skip, uuid, ...) per file, before the
/// moov and between fragments together.
const MAX_SKIPPED_BOXES: u32 = 10_000;
/// Upper bound on fragments scanned per file (a 60 s segment has 60).
const MAX_FRAGMENTS: u32 = if cfg!(test) { 64 } else { 100_000 };
/// Upper bound on the boxes read into memory.
const MAX_MOOV: u64 = 4 * 1024 * 1024;
const MAX_MOOF: u64 = 16 * 1024 * 1024;

/// What one traf contributes.
#[derive(Debug)]
struct TrafInfo {
    track_id: u32,
    base_decode_time: Option<u64>,
    samples: u32,
    duration_ticks: u64,
    /// Absolute byte ranges [start, end) of each trun's sample data.
    data: Vec<(u64, u64)>,
    /// Absolute (offset, size) of every sample; filled only on request.
    sample_ranges: Vec<(u64, u32)>,
    /// (duration in ticks, composition offset) of every sample; filled
    /// only on request.
    sample_timing: Vec<(u32, i32)>,
    /// True if the traf addresses its data relative to its own moof
    /// (`default-base-is-moof`, no explicit base offset), so the fragment
    /// can be moved to another file offset unchanged.
    base_is_moof: bool,
}

fn add(a: u64, b: u64) -> Result<u64, FormatError> {
    a.checked_add(b)
        .ok_or_else(|| malformed("arithmetic overflow"))
}

fn parse_moof(
    p: &[u8],
    moof_start: u64,
    tracks: &[TrackInfo],
    collect_samples: bool,
) -> Result<Vec<TrafInfo>, FormatError> {
    let mut out: Vec<TrafInfo> = Vec::new();
    let mut total_samples = 0u32;
    for (t, traf) in children(p)? {
        if &t != b"traf" {
            continue;
        }
        let tfhd = child(traf, b"tfhd")?.ok_or_else(|| malformed("traf without tfhd"))?;
        let mut r = Rd::new(tfhd);
        let (_, flags) = r.full()?;
        let track_id = r.u32()?;
        let track = tracks
            .iter()
            .find(|tr| tr.id == track_id)
            .ok_or_else(|| malformed(format!("traf for unknown track {track_id}")))?;
        if out.iter().any(|o| o.track_id == track_id) {
            return Err(malformed(format!("second traf for track {track_id}")));
        }
        let base = if flags & TFHD_BASE_DATA_OFFSET != 0 {
            r.u64()?
        } else {
            // default-base-is-moof, or (for the first traf) the implicit
            // moof-relative base that most writers rely on.
            moof_start
        };
        if flags & TFHD_SAMPLE_DESC_INDEX != 0 {
            r.u32()?;
        }
        let def_dur = if flags & TFHD_DEFAULT_DURATION != 0 {
            r.u32()?
        } else {
            track.default_duration
        };
        let def_size = if flags & TFHD_DEFAULT_SIZE != 0 {
            r.u32()?
        } else {
            track.default_size
        };
        if flags & TFHD_DEFAULT_FLAGS != 0 {
            r.u32()?;
        }
        let mut info = TrafInfo {
            track_id,
            base_decode_time: None,
            samples: 0,
            duration_ticks: 0,
            data: Vec::new(),
            sample_ranges: Vec::new(),
            sample_timing: Vec::new(),
            base_is_moof: flags & TFHD_BASE_DATA_OFFSET == 0
                && flags & TFHD_DEFAULT_BASE_IS_MOOF != 0,
        };
        let mut cursor = base;
        // End of the previous trun's data in this traf: runs must be
        // ascending and must not overlap.
        let mut prev_end = 0u64;
        for (t, body) in children(traf)? {
            match &t {
                b"tfdt" => {
                    let mut r = Rd::new(body);
                    let (v, _) = r.full()?;
                    let tfdt = if v == 1 {
                        r.u64()?
                    } else {
                        u64::from(r.u32()?)
                    };
                    if tfdt > i64::MAX as u64 {
                        return Err(malformed("tfdt out of range"));
                    }
                    info.base_decode_time = Some(tfdt);
                }
                b"trun" => {
                    let mut r = Rd::new(body);
                    let (_, tf) = r.full()?;
                    let count = r.u32()?;
                    // Without an explicit offset a run starts where the
                    // previous one ended, which this parser tracks in
                    // absolute terms: still position independent.
                    if tf & TRUN_DATA_OFFSET != 0 {
                        let off = r.u32()? as i32;
                        cursor = base
                            .checked_add_signed(i64::from(off))
                            .ok_or_else(|| malformed("data offset out of range"))?;
                    }
                    if tf & TRUN_FIRST_SAMPLE_FLAGS != 0 {
                        r.u32()?;
                    }
                    let per_sample = 4 * [TRUN_DURATION, TRUN_SIZE, TRUN_FLAGS, TRUN_CTO]
                        .iter()
                        .filter(|&&f| tf & f != 0)
                        .count();
                    // Bound the count before looping: by what the payload can
                    // hold, and by a fixed cap on the whole moof.
                    let remaining = body.len() - r.p;
                    if per_sample > 0 && count as usize > remaining / per_sample {
                        return Err(malformed("trun sample count exceeds the box"));
                    }
                    total_samples = total_samples
                        .checked_add(count)
                        .filter(|&n| n <= MAX_SAMPLES_PER_MOOF)
                        .ok_or_else(|| malformed("too many samples in one moof"))?;
                    if cursor < prev_end {
                        return Err(malformed("trun data overlaps the previous run"));
                    }
                    if count > 0 && tf & TRUN_SIZE == 0 && def_size == 0 {
                        return Err(malformed("trun without sample sizes"));
                    }
                    let mut size_sum = 0u64;
                    let mut dur_sum = 0u64;
                    if per_sample == 0 && !collect_samples {
                        // Constant fields: no need to iterate.
                        size_sum = u64::from(count) * u64::from(def_size);
                        dur_sum = u64::from(count) * u64::from(def_dur);
                    } else {
                        for _ in 0..count {
                            let d = if tf & TRUN_DURATION != 0 {
                                r.u32()?
                            } else {
                                def_dur
                            };
                            let s = if tf & TRUN_SIZE != 0 {
                                r.u32()?
                            } else {
                                def_size
                            };
                            if tf & TRUN_FLAGS != 0 {
                                r.u32()?;
                            }
                            let cto = if tf & TRUN_CTO != 0 {
                                // Signed in v1. A v0 offset above i32::MAX
                                // reads as negative here, which is as far
                                // from "no reordering" as its true value.
                                r.u32()? as i32
                            } else {
                                0
                            };
                            if collect_samples {
                                info.sample_ranges.push((add(cursor, size_sum)?, s));
                                info.sample_timing.push((d, cto));
                            }
                            dur_sum = add(dur_sum, u64::from(d))?;
                            size_sum = add(size_sum, u64::from(s))?;
                        }
                    }
                    info.duration_ticks = add(info.duration_ticks, dur_sum)?;
                    info.samples = info
                        .samples
                        .checked_add(count)
                        .ok_or_else(|| malformed("sample count overflow"))?;
                    let end = add(cursor, size_sum)?;
                    info.data.push((cursor, end));
                    prev_end = end;
                    cursor = end;
                }
                _ => {}
            }
        }
        out.push(info);
    }
    if total_samples == 0 {
        return Err(malformed("moof without samples"));
    }
    Ok(out)
}

#[derive(Debug, Clone, Copy)]
struct BoxHeader {
    typ: [u8; 4],
    start: u64,
    header_len: u64,
    end: u64,
}

/// Read a top-level box header at `pos`. `None` means the header itself is
/// cut off or nonsensical, which ends the scan.
fn read_header(f: &mut File, pos: u64, file_len: u64) -> std::io::Result<Option<BoxHeader>> {
    if file_len.saturating_sub(pos) < 8 {
        return Ok(None);
    }
    let mut h = [0u8; 16];
    f.seek(SeekFrom::Start(pos))?;
    f.read_exact(&mut h[..8])?;
    let size32 = u32::from_be_bytes([h[0], h[1], h[2], h[3]]);
    let mut typ = [0u8; 4];
    typ.copy_from_slice(&h[4..8]);
    let (size, header_len) = match size32 {
        0 => (file_len - pos, 8),
        1 => {
            if file_len - pos < 16 {
                return Ok(None);
            }
            f.read_exact(&mut h[8..16])?;
            let mut a = [0u8; 8];
            a.copy_from_slice(&h[8..16]);
            (u64::from_be_bytes(a), 16)
        }
        n => (u64::from(n), 8),
    };
    if size < header_len {
        return Ok(None);
    }
    let Some(end) = pos.checked_add(size) else {
        return Ok(None);
    };
    Ok(Some(BoxHeader {
        typ,
        start: pos,
        header_len,
        end,
    }))
}

/// Read a box payload into memory, refusing anything above `max` bytes.
fn read_payload(f: &mut File, h: &BoxHeader, max: u64) -> anyhow::Result<Vec<u8>> {
    let len = h.end - h.start - h.header_len;
    if len > max {
        return Err(malformed(format!("{} box too large", String::from_utf8_lossy(&h.typ))).into());
    }
    let mut buf = vec![0u8; len as usize];
    f.seek(SeekFrom::Start(h.start + h.header_len))?;
    f.read_exact(&mut buf)?;
    Ok(buf)
}

/// Scan state shared by [`probe`] and [`salvage`].
struct Scanner {
    f: File,
    file_len: u64,
    tracks: Vec<TrackInfo>,
    video: TrackInfo,
    audio: Option<TrackInfo>,
    init_len: u64,
    skipped_before_moov: u32,
}

impl Scanner {
    /// Open and parse the init segment. Errors are `std::io::Error` or
    /// [`FormatError`] (inside `anyhow`).
    fn open(path: &Path) -> anyhow::Result<Self> {
        let f = File::open(path).with_context(|| format!("open {}", path.display()))?;
        Self::from_file(f)
    }

    /// [`Scanner::open`] on a file that is already open. Every read seeks
    /// first, so the handle's position does not matter.
    fn from_file(mut f: File) -> anyhow::Result<Self> {
        let file_len = f.metadata()?.len();
        // ftyp then moov (free/skip/uuid allowed in between).
        let mut pos = 0u64;
        let mut seen_ftyp = false;
        let mut skipped = 0u32;
        let (tracks, init_len) = loop {
            let Some(h) = read_header(&mut f, pos, file_len)? else {
                return Err(malformed("file ends before the init segment is complete").into());
            };
            if h.end > file_len {
                return Err(malformed("file ends before the init segment is complete").into());
            }
            match &h.typ {
                b"ftyp" if pos == 0 => seen_ftyp = true,
                b"moov" if seen_ftyp => {
                    break (parse_moov(&read_payload(&mut f, &h, MAX_MOOV)?)?, h.end)
                }
                b"free" | b"skip" | b"uuid" if seen_ftyp => {
                    skipped += 1;
                    if skipped > MAX_SKIPPED_BOXES {
                        return Err(malformed("too many boxes before moov").into());
                    }
                }
                t => {
                    return Err(malformed(format!(
                        "unexpected box '{}' at {pos} before moov",
                        String::from_utf8_lossy(t)
                    ))
                    .into())
                }
            }
            pos = h.end;
        };
        if skipped > 0 {
            tracing::debug!(skipped, "skipped boxes before moov");
        }
        let video = tracks
            .iter()
            .find(|t| &t.handler == b"vide")
            .ok_or_else(|| malformed("no video track"))?
            .clone();
        let audio = tracks.iter().find(|t| &t.handler == b"soun").cloned();
        Ok(Self {
            f,
            file_len,
            tracks,
            video,
            audio,
            init_len,
            skipped_before_moov: skipped,
        })
    }

    /// Walk moof + mdat pairs from the end of the init segment, stopping at
    /// the first incomplete, unexpected or invalid box, or at `limit` bytes.
    /// Only I/O errors are returned; bad bytes simply end the scan.
    fn scan(&mut self, limit: u64) -> anyhow::Result<ProbeReport> {
        self.scan_with(limit, None)
    }

    /// [`Scanner::scan`], optionally describing every fragment in `detail`.
    fn scan_with(
        &mut self,
        limit: u64,
        mut detail: Option<&mut Vec<FragmentDetail>>,
    ) -> anyhow::Result<ProbeReport> {
        let file_len = self.file_len.min(limit);
        let ts = self.video.timescale;
        let mut rep = ProbeReport {
            init_len: self.init_len,
            fragments: 0,
            fragment_ranges: Vec::new(),
            video_samples: 0,
            audio_samples: 0,
            complete_len: self.init_len,
            duration_hns: 0,
            start_hns: 0,
            has_audio: self.audio.is_some(),
            width: self.video.width,
            height: self.video.height,
        };
        let mut video_start: Option<u64> = None;
        let mut video_end: u64 = 0;
        let mut skipped = self.skipped_before_moov;
        let mut pos = self.init_len;
        while rep.fragments < MAX_FRAGMENTS {
            let Some(h) = read_header(&mut self.f, pos, file_len)? else {
                break;
            };
            if h.end > file_len {
                break; // torn box
            }
            match &h.typ {
                b"moof" => {
                    let Some(frag) = self.fragment_at(&h, file_len, video_end, detail.is_some())?
                    else {
                        break;
                    };
                    // Video decode time must not go backwards: a fragment
                    // that starts before the previous one ended is corrupt.
                    if frag.has_video && video_start.is_some() && frag.span.0 < video_end {
                        break;
                    }
                    let (Some(video_samples), Some(audio_samples)) = (
                        rep.video_samples.checked_add(frag.video_samples),
                        rep.audio_samples.checked_add(frag.audio_samples),
                    ) else {
                        break;
                    };
                    if detail.is_some() && video_samples > MAX_DETAILED_VIDEO_SAMPLES {
                        // Stop collecting; `probe_detailed` rejects the file.
                        rep.video_samples = video_samples;
                        break;
                    }
                    rep.video_samples = video_samples;
                    rep.audio_samples = audio_samples;
                    if let Some(detail) = detail.as_deref_mut() {
                        detail.push(FragmentDetail {
                            offset: h.start,
                            len: frag.end - h.start,
                            sequence_offset: frag.sequence_offset,
                            relocatable: frag.relocatable,
                            video_base_ticks: frag.span.0,
                            video_durations: frag.video_sample_timing.iter().map(|t| t.0).collect(),
                            video_reordered: frag.video_sample_timing.iter().any(|t| t.1 != 0),
                            audio_samples: frag.audio_samples,
                        });
                    }
                    if frag.has_video {
                        video_start.get_or_insert(frag.span.0);
                        video_end = video_end.max(frag.span.1);
                    }
                    let start_hns = ticks_to_hns(frag.span.0 as i64, ts);
                    rep.fragment_ranges.push(FragmentInfo {
                        offset: h.start,
                        len: frag.end - h.start,
                        start_hns,
                        // Difference of converted end points, so consecutive
                        // fragments tile exactly in HNS.
                        duration_hns: ticks_to_hns(frag.span.1 as i64, ts) - start_hns,
                    });
                    rep.fragments += 1;
                    rep.complete_len = frag.end;
                    pos = frag.end;
                }
                // Boxes that may legally sit between fragments.
                b"free" | b"skip" | b"styp" | b"sidx" | b"prft" | b"emsg" | b"uuid" => {
                    skipped += 1;
                    if skipped > MAX_SKIPPED_BOXES {
                        break;
                    }
                    pos = h.end;
                }
                _ => break,
            }
        }
        if let Some(start) = video_start {
            let start_hns = ticks_to_hns(start as i64, ts);
            rep.start_hns = start_hns;
            rep.duration_hns = ticks_to_hns(video_end as i64, ts) - start_hns;
        }
        Ok(rep)
    }

    /// Validate the moof at `h` and the mdat after it. `None` if the pair is
    /// incomplete or invalid (which ends a scan).
    fn fragment_at(
        &mut self,
        h: &BoxHeader,
        file_len: u64,
        prev_video_end: u64,
        collect_samples: bool,
    ) -> anyhow::Result<Option<Fragment>> {
        let payload = match read_payload(&mut self.f, h, MAX_MOOF) {
            Ok(p) => p,
            Err(e) if is_format_error(&e) => return Ok(None),
            Err(e) => return Err(e),
        };
        let Ok(trafs) = parse_moof(&payload, h.start, &self.tracks, collect_samples) else {
            return Ok(None);
        };
        let Some(mdat) = read_header(&mut self.f, h.end, file_len)? else {
            return Ok(None);
        };
        if &mdat.typ != b"mdat" || mdat.end > file_len {
            return Ok(None);
        }
        let body = (mdat.start + mdat.header_len, mdat.end);
        // Every run must lie inside this mdat, and no two runs may share
        // bytes (so the sample sizes sum to at most the mdat payload).
        let mut ranges: Vec<(u64, u64)> =
            trafs.iter().flat_map(|t| t.data.iter().copied()).collect();
        ranges.sort_unstable();
        let in_mdat = ranges.iter().all(|&(s, e)| s >= body.0 && e <= body.1);
        let disjoint = ranges.windows(2).all(|w| w[0].1 <= w[1].0);
        let total: u64 = ranges.iter().map(|&(s, e)| e - s).sum();
        if !in_mdat || !disjoint || total > body.1 - body.0 {
            return Ok(None); // sample data outside its mdat or aliased: corrupt
        }
        let mut frag = Fragment {
            end: mdat.end,
            span: (prev_video_end, prev_video_end),
            has_video: false,
            video_samples: 0,
            audio_samples: 0,
            video_sample_ranges: Vec::new(),
            video_sample_timing: Vec::new(),
            relocatable: trafs.iter().all(|t| t.base_is_moof),
            sequence_offset: mfhd_sequence_pos(&payload)
                .and_then(|p| (h.start + h.header_len).checked_add(p as u64)),
        };
        for t in trafs {
            if t.track_id == self.video.id {
                let base = t.base_decode_time.unwrap_or(prev_video_end);
                let Some(end) = base
                    .checked_add(t.duration_ticks)
                    .filter(|&e| e <= i64::MAX as u64)
                else {
                    return Ok(None);
                };
                frag.span = (base, end);
                frag.has_video = true;
                frag.video_samples = frag.video_samples.saturating_add(t.samples);
                frag.video_sample_ranges.extend(t.sample_ranges);
                frag.video_sample_timing.extend(t.sample_timing);
            } else if self.audio.as_ref().is_some_and(|a| a.id == t.track_id) {
                frag.audio_samples = frag.audio_samples.saturating_add(t.samples);
            }
        }
        Ok(Some(frag))
    }

    /// Check that every video sample of the fragment at `offset` is a walk of
    /// AVCC length-prefixed NAL units ending exactly at the sample end. A
    /// zero-filled region (what NTFS can leave after a power loss when the
    /// file size was extended but the data never written) fails this, since
    /// a NAL length of 0 is invalid.
    fn video_payload_plausible(&mut self, offset: u64) -> anyhow::Result<bool> {
        let Some(h) = read_header(&mut self.f, offset, self.file_len)? else {
            return Ok(false);
        };
        let Some(frag) = self.fragment_at(&h, self.file_len, 0, true)? else {
            return Ok(false);
        };
        // Read only the 4-byte NAL lengths, skipping NAL bodies; samples are
        // ascending, so a buffered reader mostly seeks within its buffer.
        let mut r = std::io::BufReader::with_capacity(64 * 1024, &self.f);
        let mut pos = r.seek(SeekFrom::Start(0))?;
        for (start, size) in frag.video_sample_ranges {
            if size == 0 {
                return Ok(false);
            }
            let end = start + u64::from(size);
            let mut p = start;
            while p < end {
                if end - p < 4 {
                    return Ok(false);
                }
                r.seek_relative(p as i64 - pos as i64)?;
                let mut len = [0u8; 4];
                r.read_exact(&mut len)?;
                pos = p + 4;
                let n = u64::from(u32::from_be_bytes(len));
                if n == 0 || n > end - p - 4 {
                    return Ok(false);
                }
                p += 4 + n;
            }
        }
        Ok(true)
    }
}

/// One validated moof + mdat pair.
struct Fragment {
    /// Byte offset just past the mdat.
    end: u64,
    /// Video decode span in ticks.
    span: (u64, u64),
    has_video: bool,
    video_samples: u32,
    audio_samples: u32,
    video_sample_ranges: Vec<(u64, u32)>,
    /// (duration, composition offset) per video sample; only on request.
    video_sample_timing: Vec<(u32, i32)>,
    /// Every traf is `default-base-is-moof`.
    relocatable: bool,
    /// Absolute offset of mfhd's sequence_number field.
    sequence_offset: Option<u64>,
}

/// Position of the 4-byte sequence_number inside a moof payload.
fn mfhd_sequence_pos(payload: &[u8]) -> Option<usize> {
    let mut r = Rd::new(payload);
    while r.p < payload.len() {
        let start = r.p;
        let size32 = r.u32().ok()?;
        let typ = r.take(4).ok()?;
        let size = match size32 {
            0 => (payload.len() - start) as u64,
            1 => r.u64().ok()?,
            n => u64::from(n),
        };
        let end = (start as u64).checked_add(size)?;
        if size < (r.p - start) as u64 || end > payload.len() as u64 {
            return None;
        }
        if typ == b"mfhd" {
            // version + flags, then the sequence number.
            let pos = r.p.checked_add(4)?;
            return (pos.checked_add(4)? <= end as usize).then_some(pos);
        }
        r.p = end as usize;
    }
    None
}

/// One fragment as [`probe_detailed`] sees it: where it is, and when each
/// of its video samples is decoded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FragmentDetail {
    /// Byte offset of the moof box.
    pub offset: u64,
    /// Byte length of moof + mdat.
    pub len: u64,
    /// Absolute byte offset of the 32-bit `mfhd` sequence number, if the
    /// moof has one.
    pub sequence_offset: Option<u64>,
    /// True if every track fragment addresses its samples relative to the
    /// moof (`default-base-is-moof`), so the moof + mdat bytes stay valid
    /// at any other file offset.
    pub relocatable: bool,
    /// Video base decode time in ticks of the video timescale.
    pub video_base_ticks: u64,
    /// Duration of every video sample, in ticks, in decode order.
    pub video_durations: Vec<u32>,
    /// True if any video sample has a non-zero composition offset
    /// (presentation order differs from decode order).
    pub video_reordered: bool,
    pub audio_samples: u32,
}

/// [`ProbeReport`] plus per-sample video timing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetailedProbe {
    pub report: ProbeReport,
    pub video_timescale: u32,
    /// One entry per `report.fragment_ranges` entry, same order.
    pub fragments: Vec<FragmentDetail>,
}

/// Upper bound on the video samples [`probe_detailed`] describes, so the
/// per-sample table of a crafted file stays small (a real 60 s segment at
/// 240 fps has 14 400).
pub const MAX_DETAILED_VIDEO_SAMPLES: u32 = 1_000_000;

/// Like [`probe`], and with the same hostile-input guarantees, but also
/// returns the decode time of every video sample and what is needed to
/// copy fragments into another file. Unlike `probe`, a file with more than
/// [`MAX_DETAILED_VIDEO_SAMPLES`] video samples is a [`FormatError`].
pub fn probe_detailed(path: &Path) -> anyhow::Result<DetailedProbe> {
    detailed(Scanner::open(path)?)
}

/// [`probe_detailed`] through a handle the caller already holds, so the
/// bytes parsed are those of the same open file the caller hashes and
/// copies, whatever happens to the path in the meantime. The handle's
/// position is shared with `file` and is left unspecified.
pub fn probe_detailed_file(file: &File) -> anyhow::Result<DetailedProbe> {
    detailed(Scanner::from_file(file.try_clone()?)?)
}

fn detailed(mut scanner: Scanner) -> anyhow::Result<DetailedProbe> {
    let mut fragments = Vec::new();
    let report = scanner.scan_with(u64::MAX, Some(&mut fragments))?;
    if report.video_samples > MAX_DETAILED_VIDEO_SAMPLES {
        return Err(malformed("too many video samples in one segment").into());
    }
    Ok(DetailedProbe {
        report,
        video_timescale: scanner.video.timescale,
        fragments,
    })
}

/// Parse a segment (possibly truncated by a crash) and describe what is
/// complete. Never panics on hostile input: anything invalid after the init
/// segment just ends the scan, and the report covers the valid prefix.
pub fn probe(path: &Path) -> anyhow::Result<ProbeReport> {
    Scanner::open(path)?.scan(u64::MAX)
}

/// Truncate a crashed segment to its last complete fragment. Returns the
/// report for the salvaged file, or `None` if not even one fragment survived.
///
/// Beyond [`probe`]'s structural checks, the video payloads of the last two
/// fragments must be well-formed AVCC (see `video_payload_plausible`);
/// trailing fragments that fail are dropped, which catches a zero-filled
/// tail after power loss. Plausibility alone never empties a file: if the
/// first fragment fails too, the structurally valid fragments are kept.
///
/// I/O errors (including a missing file) are returned as errors so the
/// caller never deletes data it merely failed to read. A file whose init
/// segment is incomplete or malformed has nothing playable and yields `None`.
pub fn salvage(path: &Path) -> anyhow::Result<Option<ProbeReport>> {
    let mut scanner = match Scanner::open(path) {
        Ok(s) => s,
        Err(e) if is_format_error(&e) => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut rep = scanner.scan(u64::MAX)?;
    if rep.fragments == 0 {
        return Ok(None);
    }
    // Only the last two fragments can hold data that never reached the
    // disk: earlier ones were sync_data'ed before the next was written.
    let n = rep.fragment_ranges.len();
    let mut first_bad = None;
    for i in n.saturating_sub(2)..n {
        if !scanner.video_payload_plausible(rep.fragment_ranges[i].offset)? {
            first_bad = Some(i);
            break;
        }
    }
    match first_bad {
        Some(0) => {
            // Never delete a structurally valid file on these grounds alone.
            tracing::warn!(
                path = %path.display(),
                "every fragment fails the AVCC check; keeping them all"
            );
        }
        Some(i) => {
            let limit = rep.fragment_ranges[i].offset;
            tracing::warn!(
                path = %path.display(),
                offset = limit,
                dropped = n - i,
                "dropping trailing fragments whose video payload is not valid AVCC"
            );
            rep = scanner.scan(limit)?;
        }
        None => {}
    }
    drop(scanner);
    let f = OpenOptions::new()
        .write(true)
        .open(path)
        .with_context(|| format!("open {} for truncation", path.display()))?;
    let len = f.metadata()?.len();
    if len != rep.complete_len {
        f.set_len(rep.complete_len)
            .with_context(|| format!("truncate {}", path.display()))?;
    }
    // fsync even if no truncation was needed: the bytes we are about to
    // declare sealed may still only be in the page cache.
    f.sync_all()
        .with_context(|| format!("fsync {}", path.display()))?;
    Ok(Some(rep))
}

/// True if `err` (from [`probe`]) means the bytes are not a valid segment,
/// as opposed to an I/O failure.
pub fn is_format_error(err: &anyhow::Error) -> bool {
    err.downcast_ref::<FormatError>().is_some()
}

/// A well-formed AVCC payload of exactly `len` bytes (one NAL unit), for
/// tests across the crate. `len` must be at least 5.
#[cfg(test)]
pub(crate) fn test_avcc(len: usize, fill: u8) -> Vec<u8> {
    assert!(len >= 5);
    let mut v = ((len - 4) as u32).to_be_bytes().to_vec();
    v.push(0x41); // non-IDR slice NAL header
    v.resize(len, fill | 1);
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    fn video_cfg() -> VideoTrackConfig {
        VideoTrackConfig {
            width: 640,
            height: 360,
            fps: 30,
            sps: vec![
                0x67, 0x64, 0x00, 0x1e, 0xac, 0xb2, 0x01, 0x40, 0x5f, 0xf2, 0xe0, 0x22, 0x00, 0x00,
                0x03, 0x00, 0x02, 0x00, 0x00, 0x03, 0x00, 0x78, 0x1e, 0x2c, 0x5c, 0x90,
            ],
            pps: vec![0x68, 0xeb, 0xe3, 0xcb, 0x22, 0xc0],
        }
    }

    fn audio_cfg() -> AudioTrackConfig {
        AudioTrackConfig {
            sample_rate: 48000,
            channels: 2,
            audio_specific_config: vec![0x11, 0x90],
        }
    }

    fn vsample(n: i64, key: bool, len: usize) -> EncodedSample {
        let dts = n * HNS_PER_SEC / 30;
        EncodedSample {
            track: TrackKind::Video,
            pts: dts,
            dts,
            duration: 0,
            keyframe: key,
            data: test_avcc(len.max(5), n as u8),
        }
    }

    fn asample(k: i64) -> EncodedSample {
        let dts = k * 1024 * HNS_PER_SEC / 48000;
        EncodedSample {
            track: TrackKind::Audio,
            pts: dts,
            dts,
            duration: 0,
            keyframe: true,
            data: vec![0xaa; 10],
        }
    }

    #[test]
    fn hns_tick_conversion() {
        assert_eq!(hns_to_ticks(HNS_PER_SEC, 90_000), 90_000);
        // 1/30 s floored to HNS still maps to exactly 3000 ticks.
        for n in 0..10_000i64 {
            let dts = n * HNS_PER_SEC / 30;
            assert_eq!(hns_to_ticks(dts, 90_000), n * 3000);
            let a = n * 1024 * HNS_PER_SEC / 44_100;
            assert_eq!(hns_to_ticks(a, 44_100), n * 1024);
        }
        assert_eq!(ticks_to_hns(3000, 90_000), 333_333);
        assert_eq!(hns_to_ticks(-HNS_PER_SEC, 1000), -1000);
        // Intermediate products use i128; results saturate instead of wrapping.
        assert_eq!(hns_to_ticks(i64::MAX, 90_000), 83_010_348_331_692_982);
        assert_eq!(ticks_to_hns(i64::MAX, 1), i64::MAX);
    }

    #[test]
    fn descriptor_lengths() {
        let mut b = Vec::new();
        descriptor(&mut b, 5, &[1, 2]);
        assert_eq!(b, vec![5, 2, 1, 2]);
        let mut b = Vec::new();
        descriptor(&mut b, 4, &[0; 200]);
        assert_eq!(&b[..3], &[4, 0x81, 0x48]);
    }

    #[test]
    fn avcc_high_profile_extension() {
        let a = build_avcc(&video_cfg()).unwrap();
        assert_eq!(&a[..6], &[1, 0x64, 0x00, 0x1e, 0xff, 0xe1]);
        assert_eq!(&a[a.len() - 4..], &[0xfd, 0xf8, 0xf8, 0]);
    }

    #[test]
    fn init_segment_structure() {
        let init = build_init(&video_cfg(), Some(&audio_cfg())).unwrap();
        let top = children(&init).unwrap();
        assert_eq!(top.len(), 2);
        assert_eq!(&top[0].0, b"ftyp");
        assert_eq!(top[0].1, b"iso6\0\0\0\0iso6mp41");
        let tracks = parse_moov(top[1].1).unwrap();
        assert_eq!(tracks.len(), 2);
        assert_eq!((tracks[0].id, &tracks[0].handler), (1, b"vide"));
        assert_eq!(
            (tracks[0].width, tracks[0].height, tracks[0].timescale),
            (640, 360, 90_000)
        );
        assert_eq!(
            (tracks[1].id, &tracks[1].handler, tracks[1].timescale),
            (2, b"soun", 48_000)
        );
    }

    fn write_test_file(path: &Path, gops: i64) -> (u64, Vec<u64>) {
        let _ = std::fs::remove_file(path);
        let mut w = Fmp4Writer::create(path, &video_cfg(), Some(&audio_cfg())).unwrap();
        let mut ends = Vec::new();
        let mut a = 0i64;
        for g in 0..gops {
            let mut samples: Vec<_> = (0..30)
                .map(|i| vsample(g * 30 + i, i == 0, 100 + i as usize))
                .collect();
            let gop_end = (g + 1) * HNS_PER_SEC;
            while asample(a).dts < gop_end {
                samples.push(asample(a));
                a += 1;
            }
            w.write_fragment(&samples).unwrap();
            ends.push(w.len());
        }
        (w.finish().unwrap(), ends)
    }

    #[test]
    fn write_then_probe() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("seg.mp4");
        let (len, _) = write_test_file(&p, 3);
        assert_eq!(std::fs::metadata(&p).unwrap().len(), len);
        let r = probe(&p).unwrap();
        assert_eq!(r.fragments, 3);
        assert_eq!(r.video_samples, 90);
        assert_eq!(r.audio_samples, (3u32 * 48000).div_ceil(1024));
        assert_eq!(r.complete_len, len);
        assert_eq!(r.start_hns, 0);
        assert_eq!(r.duration_hns, 3 * HNS_PER_SEC);
        assert!(r.has_audio);
        assert_eq!((r.width, r.height), (640, 360));
        assert_eq!(r.fragment_ranges.len(), 3);
        assert_eq!(r.fragment_ranges[0].offset, r.init_len);
        for w in r.fragment_ranges.windows(2) {
            assert_eq!(w[0].offset + w[0].len, w[1].offset);
            assert_eq!(w[0].start_hns + w[0].duration_hns, w[1].start_hns);
        }
        let last = r.fragment_ranges.last().unwrap();
        assert_eq!(last.offset + last.len, len);
        assert_eq!(
            (last.start_hns, last.duration_hns),
            (2 * HNS_PER_SEC, HNS_PER_SEC)
        );
    }

    #[test]
    fn probe_and_salvage_truncated() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("seg.mp4");
        let (len, ends) = write_test_file(&p, 3);
        // Cut in the middle of the third fragment.
        let cut = ends[1] + (len - ends[1]) / 2;
        let f = OpenOptions::new().write(true).open(&p).unwrap();
        f.set_len(cut).unwrap();
        drop(f);
        let r = probe(&p).unwrap();
        assert_eq!(r.fragments, 2);
        assert_eq!(r.complete_len, ends[1]);
        assert_eq!(r.duration_hns, 2 * HNS_PER_SEC);
        let s = salvage(&p).unwrap().unwrap();
        assert_eq!(s, r);
        assert_eq!(std::fs::metadata(&p).unwrap().len(), ends[1]);
        // Idempotent.
        assert_eq!(salvage(&p).unwrap().unwrap(), r);

        // Every possible cut point yields a consistent answer.
        let (len, ends) = write_test_file(&p, 2);
        let full = std::fs::read(&p).unwrap();
        for cut in (0..=len).step_by(97).chain([len]) {
            std::fs::write(&p, &full[..cut as usize]).unwrap();
            let expect = ends.iter().filter(|&&e| e <= cut).count() as u32;
            match probe(&p) {
                Ok(r) => {
                    assert_eq!(r.fragments, expect, "cut {cut}");
                    assert!(r.complete_len <= cut);
                }
                Err(e) => {
                    assert!(is_format_error(&e), "cut {cut}: {e}");
                    assert_eq!(expect, 0);
                }
            }
        }
    }

    #[test]
    fn salvage_nothing_playable() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("seg.mp4");
        let w = Fmp4Writer::create(&p, &video_cfg(), None).unwrap();
        drop(w);
        assert_eq!(salvage(&p).unwrap(), None);
        std::fs::write(&p, [0u8; 4096]).unwrap(); // zero-filled after power loss
        assert_eq!(salvage(&p).unwrap(), None);
        std::fs::write(&p, b"").unwrap();
        assert_eq!(salvage(&p).unwrap(), None);
        // A missing file is an I/O error, not "nothing playable".
        assert!(salvage(&dir.path().join("missing.mp4")).is_err());
    }

    #[test]
    fn trailing_garbage_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("seg.mp4");
        let (len, _) = write_test_file(&p, 1);
        let mut f = OpenOptions::new().append(true).open(&p).unwrap();
        f.write_all(&[0u8; 333]).unwrap();
        drop(f);
        let r = probe(&p).unwrap();
        assert_eq!((r.fragments, r.complete_len), (1, len));
    }

    #[test]
    fn rejects_non_monotonic_dts() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("seg.mp4");
        let mut w = Fmp4Writer::create(&p, &video_cfg(), None).unwrap();
        let err = w.write_fragment(&[vsample(1, true, 10), vsample(0, false, 10)]);
        assert!(err.is_err());
        // Audio without an audio track is rejected too.
        assert!(w.write_fragment(&[asample(0)]).is_err());
        assert!(w.write_fragment(&[]).is_err());
        // The writer is still usable after rejected input.
        w.write_fragment(&[vsample(0, true, 10)]).unwrap();
        w.finish().unwrap();
        assert_eq!(probe(&p).unwrap().fragments, 1);
    }

    #[test]
    fn fragment_layout() {
        let mut v = vsample(0, true, 5);
        v.duration = 333_333;
        let mut nk = vsample(1, false, 7);
        nk.pts += 333_333; // composition offset of one frame
        let a = asample(0);
        let runs = vec![
            plan_track(1, 90_000, vec![&v, &nk], 3000, true, None).unwrap(),
            plan_track(2, 48_000, vec![&a], 1024, false, None).unwrap(),
        ];
        assert_eq!(runs[0].entries[0].duration, 3000);
        assert_eq!(runs[0].entries[1].duration, 3000);
        assert_eq!(runs[0].entries[0].flags, FLAGS_SYNC);
        assert_eq!(runs[0].entries[1].flags, FLAGS_NON_SYNC);
        assert_eq!(runs[0].entries[1].cto, 3000);
        assert!(runs[0].has_cto);
        let frag = build_fragment(7, &runs).unwrap();
        let top = children(&frag).unwrap();
        assert_eq!(&top[0].0, b"moof");
        assert_eq!(&top[1].0, b"mdat");
        assert_eq!(top[1].1.len(), 5 + 7 + 10);
        let tracks = vec![
            TrackInfo {
                id: 1,
                handler: *b"vide",
                timescale: 90_000,
                ..Default::default()
            },
            TrackInfo {
                id: 2,
                handler: *b"soun",
                timescale: 48_000,
                ..Default::default()
            },
        ];
        let trafs = parse_moof(top[0].1, 0, &tracks, false).unwrap();
        let mdat_payload = (top[0].1.len() + 8 + 8) as u64;
        assert_eq!(trafs[0].data, vec![(mdat_payload, mdat_payload + 12)]);
        assert_eq!(trafs[1].data, vec![(mdat_payload + 12, mdat_payload + 22)]);
        assert_eq!(trafs[0].duration_ticks, 6000);
        assert_eq!(trafs[1].duration_ticks, 1024);
        let mfhd = child(top[0].1, b"mfhd").unwrap().unwrap();
        assert_eq!(&mfhd[4..8], &7u32.to_be_bytes());
    }

    fn find(d: &[u8], pat: &[u8], from: usize) -> usize {
        (from..d.len()).find(|&i| d[i..].starts_with(pat)).unwrap()
    }

    /// A 3-fragment file, its bytes and the fragment end offsets.
    fn sample_file(dir: &Path) -> (PathBuf, Vec<u8>, Vec<u64>) {
        let p = dir.join("base.mp4");
        let (_, ends) = write_test_file(&p, 3);
        let data = std::fs::read(&p).unwrap();
        (p, data, ends)
    }

    /// Probe crafted bytes: must not panic and must keep exactly the
    /// fragments before `bad_from` (the first fragment that was altered).
    fn probe_crafted(dir: &Path, bytes: &[u8], expect_fragments: u32) -> ProbeReport {
        let p = dir.join("crafted.mp4");
        std::fs::write(&p, bytes).unwrap();
        let r = probe(&p).unwrap();
        assert_eq!(r.fragments, expect_fragments);
        assert_eq!(r.fragment_ranges.len() as u32, expect_fragments);
        r
    }

    #[test]
    fn hostile_trun_counts() {
        let dir = tempfile::tempdir().unwrap();
        let (_, data, ends) = sample_file(dir.path());
        let m = ends[0] as usize; // second fragment starts here
                                  // trun with no per-sample fields and sample_count = u32::MAX.
        let mut d = data.clone();
        let trun = find(&d, b"trun", m);
        d[trun + 4..trun + 8].copy_from_slice(&[0, 0, 0, 1]);
        d[trun + 8..trun + 12].copy_from_slice(&u32::MAX.to_be_bytes());
        probe_crafted(dir.path(), &d, 1);
        // Per-sample sizes of u32::MAX: data cannot fit the mdat.
        let mut d = data.clone();
        let trun = find(&d, b"trun", m);
        for i in 0..30 {
            let o = trun + 16 + i * 12 + 4;
            d[o..o + 4].copy_from_slice(&u32::MAX.to_be_bytes());
        }
        probe_crafted(dir.path(), &d, 1);
        // A moof made only of empty truns with huge counts, then an mdat.
        let mut traf = Vec::new();
        traf.extend_from_slice(&16u32.to_be_bytes());
        traf.extend_from_slice(b"tfhd");
        traf.extend_from_slice(&[0, 2, 0, 0]);
        traf.extend_from_slice(&1u32.to_be_bytes());
        for _ in 0..64 {
            traf.extend_from_slice(&16u32.to_be_bytes());
            traf.extend_from_slice(b"trun");
            traf.extend_from_slice(&[0, 0, 0, 0]);
            traf.extend_from_slice(&u32::MAX.to_be_bytes());
        }
        let mut d = data[..m].to_vec();
        d.extend_from_slice(&((traf.len() + 16) as u32).to_be_bytes());
        d.extend_from_slice(b"moof");
        d.extend_from_slice(&((traf.len() + 8) as u32).to_be_bytes());
        d.extend_from_slice(b"traf");
        d.extend_from_slice(&traf);
        d.extend_from_slice(&8u32.to_be_bytes());
        d.extend_from_slice(b"mdat");
        probe_crafted(dir.path(), &d, 1);
    }

    #[test]
    fn hostile_tfdt_and_offsets() {
        let dir = tempfile::tempdir().unwrap();
        let (_, data, ends) = sample_file(dir.path());
        let m = ends[0] as usize;
        // tfdt = u64::MAX in the second fragment.
        let mut d = data.clone();
        let tfdt = find(&d, b"tfdt", m);
        d[tfdt + 8..tfdt + 16].copy_from_slice(&u64::MAX.to_be_bytes());
        probe_crafted(dir.path(), &d, 1);
        // tfdt just below i64::MAX: base + duration would overflow i64.
        let mut d = data.clone();
        let tfdt = find(&d, b"tfdt", m);
        d[tfdt + 8..tfdt + 16].copy_from_slice(&(i64::MAX as u64 - 10).to_be_bytes());
        probe_crafted(dir.path(), &d, 1);
        // tfhd with an explicit base_data_offset near 2^64: rebuild the
        // second moof's first traf with a 24-byte tfhd.
        let mut d = data.clone();
        let tfhd = find(&d, b"tfhd", m) - 4;
        let mut new_tfhd = 24u32.to_be_bytes().to_vec();
        new_tfhd.extend_from_slice(b"tfhd");
        new_tfhd.extend_from_slice(&[0, 0, 0, 1]); // base-data-offset present
        new_tfhd.extend_from_slice(&1u32.to_be_bytes());
        new_tfhd.extend_from_slice(&(u64::MAX - 8).to_be_bytes());
        d.splice(tfhd..tfhd + 16, new_tfhd);
        // Grow the enclosing traf and moof sizes by 8.
        for name in [&b"traf"[..], &b"moof"[..]] {
            let at = if name == b"moof" {
                m
            } else {
                find(&d, b"traf", m) - 4
            };
            let size = u32::from_be_bytes(d[at..at + 4].try_into().unwrap()) + 8;
            d[at..at + 4].copy_from_slice(&size.to_be_bytes());
        }
        probe_crafted(dir.path(), &d, 1);
    }

    #[test]
    fn oversized_or_empty_moof_ends_the_scan_and_salvage_keeps_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let (_, data, ends) = sample_file(dir.path());
        // A moof claiming 17 MiB (sparse) after three good fragments.
        let p = dir.path().join("big.mp4");
        let mut d = data.clone();
        let big = 17 * 1024 * 1024u32;
        d.extend_from_slice(&big.to_be_bytes());
        d.extend_from_slice(b"moof");
        std::fs::write(&p, &d).unwrap();
        let f = OpenOptions::new().write(true).open(&p).unwrap();
        f.set_len(data.len() as u64 + u64::from(big)).unwrap();
        drop(f);
        assert_eq!(probe(&p).unwrap().fragments, 3);
        let s = salvage(&p).unwrap().unwrap();
        assert_eq!(s.fragments, 3);
        assert_eq!(std::fs::metadata(&p).unwrap().len(), ends[2]);
        // Empty moof + mdat pairs end the scan immediately.
        let mut d = data[..ends[0] as usize].to_vec();
        for _ in 0..1000 {
            d.extend_from_slice(&8u32.to_be_bytes());
            d.extend_from_slice(b"moof");
            d.extend_from_slice(&8u32.to_be_bytes());
            d.extend_from_slice(b"mdat");
        }
        probe_crafted(dir.path(), &d, 1);
    }

    #[test]
    fn fragment_count_is_capped() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("many.mp4");
        let mut w = Fmp4Writer::create(&p, &video_cfg(), None).unwrap();
        for n in 0..(MAX_FRAGMENTS as i64 + 6) {
            w.write_fragment(&[vsample(n, true, 8)]).unwrap();
        }
        w.finish().unwrap();
        assert_eq!(probe(&p).unwrap().fragments, MAX_FRAGMENTS);
    }

    #[test]
    fn salvage_drops_zero_filled_tail_fragment() {
        let dir = tempfile::tempdir().unwrap();
        let (p, data, ends) = sample_file(dir.path());
        // Power loss on NTFS: the last fragment's boxes are intact (metadata
        // was journaled) but its payload reads back as zeros.
        let mut d = data.clone();
        let last_mdat = find(&d, b"mdat", ends[1] as usize) + 4;
        for b in &mut d[last_mdat..] {
            *b = 0;
        }
        std::fs::write(&p, &d).unwrap();
        assert_eq!(probe(&p).unwrap().fragments, 3); // structure is fine
        let s = salvage(&p).unwrap().unwrap();
        assert_eq!(s.fragments, 2);
        assert_eq!(std::fs::metadata(&p).unwrap().len(), ends[1]);
        // The kept fragments pass the same check: salvage is now a no-op.
        assert_eq!(salvage(&p).unwrap().unwrap(), s);
    }

    #[test]
    fn signed_composition_offsets_and_large_tfdt() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("cto.mp4");
        // 20 hours into a session: tfdt above 32 bits at 90 kHz.
        let base = 20 * 3600 * HNS_PER_SEC;
        let mut w = Fmp4Writer::create(&p, &video_cfg(), None).unwrap();
        let samples: Vec<_> = (0..30i64)
            .map(|i| {
                let mut s = vsample(i, i == 0, 20);
                s.dts += base;
                // pts one frame before dts on odd frames: negative offsets.
                s.pts = s.dts - if i % 2 == 1 { HNS_PER_SEC / 30 } else { 0 };
                s
            })
            .collect();
        w.write_fragment(&samples).unwrap();
        w.finish().unwrap();
        let data = std::fs::read(&p).unwrap();
        let trun = find(&data, b"trun", 0);
        assert_eq!(data[trun + 4], 1, "version 1 trun for signed offsets");
        // Second entry: duration, size, flags, cto = -3000.
        let cto = trun + 16 + 16 + 12;
        assert_eq!(
            i32::from_be_bytes(data[cto..cto + 4].try_into().unwrap()),
            -3000
        );
        let tfdt = find(&data, b"tfdt", 0);
        let t = u64::from_be_bytes(data[tfdt + 8..tfdt + 16].try_into().unwrap());
        assert!(t > u64::from(u32::MAX));
        let r = probe(&p).unwrap();
        assert_eq!(r.start_hns, base);
        assert_eq!(r.duration_hns, HNS_PER_SEC);
        let d = probe_detailed(&p).unwrap();
        assert!(d.fragments[0].video_reordered);
        assert_eq!(d.fragments[0].video_base_ticks, t);
    }

    #[test]
    fn detailed_probe_describes_every_fragment() {
        let dir = tempfile::tempdir().unwrap();
        let (p, data, _) = sample_file(dir.path());
        let d = probe_detailed(&p).unwrap();
        assert_eq!(d.report, probe(&p).unwrap());
        assert_eq!(d.video_timescale, VIDEO_TIMESCALE);
        assert_eq!(d.fragments.len(), d.report.fragment_ranges.len());
        assert!(d.fragments.len() >= 2);
        for (g, (f, range)) in d
            .fragments
            .iter()
            .zip(&d.report.fragment_ranges)
            .enumerate()
        {
            assert_eq!((f.offset, f.len), (range.offset, range.len));
            assert!(f.relocatable && !f.video_reordered);
            assert_eq!(f.video_base_ticks, g as u64 * 90_000);
            assert_eq!(f.video_durations, vec![3000u32; 30]);
            assert!(f.audio_samples > 0);
            // The writer numbers fragments from 1.
            let at = f.sequence_offset.unwrap() as usize;
            assert_eq!(&data[at - 8..at - 4], b"mfhd");
            assert_eq!(
                u32::from_be_bytes(data[at..at + 4].try_into().unwrap()),
                g as u32 + 1
            );
        }

        // Fragments mean the same at any offset: push them all back by a
        // free box and the description only shifts.
        let init = init_of(&data);
        let moved = [&init[..], &cbx(b"free", &[0u8; 100]), &data[init.len()..]].concat();
        let q = dir.path().join("moved.mp4");
        std::fs::write(&q, &moved).unwrap();
        let m = probe_detailed(&q).unwrap();
        assert_eq!(m.fragments.len(), d.fragments.len());
        for (a, b) in m.fragments.iter().zip(&d.fragments) {
            assert_eq!(a.offset, b.offset + 108);
            assert_eq!(a.sequence_offset, b.sequence_offset.map(|o| o + 108));
            assert_eq!(
                (a.len, a.video_base_ticks, &a.video_durations),
                (b.len, b.video_base_ticks, &b.video_durations)
            );
        }
    }

    #[test]
    fn detailed_probe_flags_what_cannot_be_moved_and_caps_its_table() {
        let dir = tempfile::tempdir().unwrap();
        let (_, data, _) = sample_file(dir.path());
        let init = init_of(&data);
        let payload = test_avcc(20, 0x11);
        // No mfhd, default-base-is-moof: movable, nothing to renumber.
        let plain = cfrag(0, 3000, &payload);
        // Same fragment without the default-base-is-moof flag.
        let mut legacy = cfrag(3000, 3000, &payload);
        let tfhd = find(&legacy, b"tfhd", 0);
        legacy[tfhd + 4..tfhd + 8].copy_from_slice(&[0; 4]);
        let p = dir.path().join("crafted.mp4");
        std::fs::write(&p, [&init[..], &plain, &legacy].concat()).unwrap();
        let d = probe_detailed(&p).unwrap();
        assert_eq!(d.fragments.len(), 2);
        assert_eq!(d.fragments[0].sequence_offset, None);
        assert!(d.fragments[0].relocatable);
        assert!(!d.fragments[1].relocatable);
        assert_eq!(d.fragments[1].video_durations, vec![3000]);

        // mfhd too short to hold a sequence number: reported as absent.
        let moof = cbx(b"moof", &cbx(b"mfhd", &[0, 0]));
        assert_eq!(mfhd_sequence_pos(&moof[8..]), None);
        assert_eq!(
            mfhd_sequence_pos(&[0, 0, 0, 3, b'm', b'f', b'h', b'd']),
            None
        );
        assert_eq!(mfhd_sequence_pos(&[0xff; 7]), None);
        assert_eq!(mfhd_sequence_pos(&cbx(b"mfhd", &[0; 8])), Some(12));

        // A sample table with no per-sample fields costs the file nothing
        // per sample; the detailed probe refuses to expand it forever.
        let count = 600_000u32;
        let body = vec![0x55u8; count as usize];
        let frag = |tfdt: u64| {
            let trun = cbx(
                b"trun",
                &[1u32, count, 0]
                    .iter()
                    .flat_map(|v| v.to_be_bytes())
                    .collect::<Vec<_>>(),
            );
            // tfhd: default-base-is-moof + default duration and size.
            let tfhd = ctfhd(
                0x02_0018,
                1,
                &[1u32.to_be_bytes(), 1u32.to_be_bytes()].concat(),
            );
            let mut moof = cbx(b"moof", &cbx(b"traf", &[tfhd, ctfdt(tfdt), trun].concat()));
            let len = moof.len();
            let off = find(&moof, b"trun", 0) + 12;
            moof[off..off + 4].copy_from_slice(&(len as u32 + 8).to_be_bytes());
            [moof, cbx(b"mdat", &body)].concat()
        };
        std::fs::write(&p, [&init[..], &frag(0), &frag(u64::from(count))].concat()).unwrap();
        assert_eq!(probe(&p).unwrap().video_samples, 2 * count);
        let err = probe_detailed(&p).unwrap_err();
        assert!(is_format_error(&err), "{err:#}");
    }

    #[test]
    fn writer_enforces_its_invariants() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("inv.mp4");
        let mut w = Fmp4Writer::create(&p, &video_cfg(), None).unwrap();
        w.write_fragment(&[vsample(30, true, 8)]).unwrap();
        // Backwards (and equal) dts across fragments.
        assert!(w.write_fragment(&[vsample(29, true, 8)]).is_err());
        assert!(w.write_fragment(&[vsample(30, true, 8)]).is_err());
        // Sub-tick spacing gives a zero-tick duration.
        let mut a = vsample(60, true, 8);
        let mut b = vsample(60, false, 8);
        b.dts += 50;
        b.pts = b.dts;
        assert!(w.write_fragment(&[a.clone(), b]).is_err());
        // dts + duration overflow.
        a.duration = i64::MAX;
        assert!(w.write_fragment(&[a]).is_err());
        // Still usable, and the bad attempts wrote nothing.
        w.write_fragment(&[vsample(31, false, 8)]).unwrap();
        assert_eq!(w.fragments(), 2);
        w.finish().unwrap();
        assert_eq!(probe(&p).unwrap().fragments, 2);
        // A path collision fails instead of wiping the file.
        assert!(Fmp4Writer::create(&p, &video_cfg(), None).is_err());
        assert_eq!(probe(&p).unwrap().fragments, 2);
        // Frame rates above the timescale are refused.
        let fast = VideoTrackConfig {
            fps: VIDEO_TIMESCALE + 1,
            ..video_cfg()
        };
        assert!(Fmp4Writer::create(&dir.path().join("f.mp4"), &fast, None).is_err());
    }

    #[test]
    fn write_failure_rolls_back_or_poisons() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("rb.mp4");
        let mut w = Fmp4Writer::create(&p, &video_cfg(), None).unwrap();
        w.write_fragment(&[vsample(0, true, 100)]).unwrap();
        let good = w.len();
        w.inject = Some(InjectFailure::PartialWrite);
        assert!(w.write_fragment(&[vsample(1, false, 100)]).is_err());
        assert_eq!(std::fs::metadata(&p).unwrap().len(), good);
        w.inject = None;
        // The same sample can be retried: nothing about it was recorded.
        w.write_fragment(&[vsample(1, false, 100)]).unwrap();
        assert_eq!(probe(&p).unwrap().fragments, 2);

        w.inject = Some(InjectFailure::PartialWriteNoRollback);
        assert!(w.write_fragment(&[vsample(2, false, 100)]).is_err());
        w.inject = None;
        assert!(w.write_fragment(&[vsample(3, false, 100)]).is_err());
        assert!(w.finish().is_err());
        // The torn tail is still recoverable.
        assert_eq!(salvage(&p).unwrap().unwrap().fragments, 2);
    }

    #[test]
    fn colr_box_declares_bt709_limited() {
        let init = build_init(&video_cfg(), None).unwrap();
        let at = find(&init, b"colr", 0);
        assert_eq!(&init[at + 4..at + 15], b"nclx\0\x01\0\x01\0\x01\0");
    }

    // Box builders for crafted inputs (mirroring the review harness).
    fn cbx(t: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut v = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        v.extend_from_slice(t);
        v.extend_from_slice(body);
        v
    }
    fn ctfhd(flags: u32, id: u32, extra: &[u8]) -> Vec<u8> {
        cbx(
            b"tfhd",
            &[&flags.to_be_bytes()[..], &id.to_be_bytes(), extra].concat(),
        )
    }
    fn ctfdt(t: u64) -> Vec<u8> {
        cbx(
            b"tfdt",
            &[&(1u32 << 24).to_be_bytes()[..], &t.to_be_bytes()].concat(),
        )
    }
    /// One-sample video fragment with its payload right after the moof.
    fn cfrag(tfdt: u64, dur: u32, payload: &[u8]) -> Vec<u8> {
        let trun = cbx(
            b"trun",
            &[0x301u32, 1, 88, dur, payload.len() as u32]
                .iter()
                .flat_map(|v| v.to_be_bytes())
                .collect::<Vec<_>>(),
        );
        let moof = cbx(
            b"moof",
            &cbx(
                b"traf",
                &[ctfhd(0x02_0000, 1, &[]), ctfdt(tfdt), trun].concat(),
            ),
        );
        assert_eq!(moof.len(), 80);
        [moof, cbx(b"mdat", payload)].concat()
    }
    fn init_of(data: &[u8]) -> Vec<u8> {
        let ftyp = u32::from_be_bytes(data[..4].try_into().unwrap()) as usize;
        let moov = u32::from_be_bytes(data[ftyp..ftyp + 4].try_into().unwrap()) as usize;
        data[..ftyp + moov].to_vec()
    }

    #[test]
    fn total_samples_per_moof_are_capped_and_runs_may_not_alias() {
        let dir = tempfile::tempdir().unwrap();
        let (_, data, _) = sample_file(dir.path());
        let init = init_of(&data);
        // 200 truns of 1M samples, default size 1, all over one 1 MB mdat.
        let build = |n: usize, count: u32| {
            let moof_len = 8 + 8 + 20 + 20 + n * 20;
            let mut traf = [ctfhd(0x02_0010, 1, &1u32.to_be_bytes()), ctfdt(0)].concat();
            for _ in 0..n {
                let body: Vec<u8> = [1u32, count, moof_len as u32 + 8]
                    .iter()
                    .flat_map(|v| v.to_be_bytes())
                    .collect();
                traf.extend(cbx(b"trun", &body));
            }
            let moof = cbx(b"moof", &cbx(b"traf", &traf));
            assert_eq!(moof.len(), moof_len);
            [init.clone(), moof, cbx(b"mdat", &vec![1u8; 1_000_000])].concat()
        };
        let p = dir.path().join("t.mp4");
        std::fs::write(&p, build(200, 1_000_000)).unwrap();
        assert_eq!(probe(&p).unwrap().fragments, 0);
        assert!(salvage(&p).unwrap().is_none());
        // Two runs over the same bytes: aliased, rejected.
        std::fs::write(&p, build(2, 10)).unwrap();
        assert_eq!(probe(&p).unwrap().fragments, 0);
        // One run of 1M one-byte samples is legal, and salvage stays cheap.
        std::fs::write(&p, build(1, 1_000_000)).unwrap();
        assert_eq!(probe(&p).unwrap().video_samples, 1_000_000);
        assert_eq!(salvage(&p).unwrap().unwrap().fragments, 1);
    }

    #[test]
    fn track_and_traf_limits() {
        let dir = tempfile::tempdir().unwrap();
        let (_, data, _) = sample_file(dir.path());
        let init = init_of(&data);
        let ftyp = u32::from_be_bytes(data[..4].try_into().unwrap()) as usize;
        let trak = |id: u32, h: &[u8; 4]| {
            let tkhd = cbx(b"tkhd", &[&[0u8; 12][..], &id.to_be_bytes()].concat());
            let mdhd = cbx(
                b"mdhd",
                &[&[0u8; 12][..], &90_000u32.to_be_bytes()].concat(),
            );
            let hdlr = cbx(b"hdlr", &[&[0u8; 8][..], h].concat());
            cbx(
                b"trak",
                &[tkhd, cbx(b"mdia", &[mdhd, hdlr].concat())].concat(),
            )
        };
        let p = dir.path().join("t.mp4");
        // Nine tracks, and two tracks sharing an id, are both refused.
        let many: Vec<u8> = (1..=9).flat_map(|i| trak(i, b"vide")).collect();
        std::fs::write(&p, [&data[..ftyp], &cbx(b"moov", &many)].concat()).unwrap();
        assert!(is_format_error(&probe(&p).unwrap_err()));
        let dup = [trak(1, b"vide"), trak(1, b"soun")].concat();
        std::fs::write(&p, [&data[..ftyp], &cbx(b"moov", &dup)].concat()).unwrap();
        assert!(is_format_error(&probe(&p).unwrap_err()));
        // A second traf for the same track in one moof ends the scan.
        let mk = |t: u64| {
            let trun: Vec<u8> = [0x301u32, 1, 160, 3000, 5]
                .iter()
                .flat_map(|v| v.to_be_bytes())
                .collect();
            cbx(
                b"traf",
                &[ctfhd(0x02_0000, 1, &[]), ctfdt(t), cbx(b"trun", &trun)].concat(),
            )
        };
        let moof = cbx(b"moof", &[mk(0), mk(1 << 40)].concat());
        assert_eq!(moof.len(), 152);
        let d = [init.clone(), moof, cbx(b"mdat", &[0, 0, 0, 1, 0x41])].concat();
        std::fs::write(&p, d).unwrap();
        assert_eq!(probe(&p).unwrap().fragments, 0);
    }

    #[test]
    fn skipped_boxes_are_capped() {
        let dir = tempfile::tempdir().unwrap();
        let (_, data, ends) = sample_file(dir.path());
        let ftyp = u32::from_be_bytes(data[..4].try_into().unwrap()) as usize;
        let frees = |n: usize| cbx(b"free", &[]).repeat(n);
        let p = dir.path().join("t.mp4");
        // Before the moov: refused past the cap, fine below it.
        let d = [
            &data[..ftyp],
            &frees(MAX_SKIPPED_BOXES as usize + 1),
            &data[ftyp..],
        ]
        .concat();
        std::fs::write(&p, d).unwrap();
        assert!(is_format_error(&probe(&p).unwrap_err()));
        let d = [&data[..ftyp], &frees(100), &data[ftyp..]].concat();
        std::fs::write(&p, d).unwrap();
        assert_eq!(probe(&p).unwrap().fragments, 3);
        // Between fragments: the scan ends at the cap, keeping the prefix.
        let m = ends[0] as usize;
        let d = [
            &data[..m],
            &frees(MAX_SKIPPED_BOXES as usize + 1),
            &data[m..],
        ]
        .concat();
        std::fs::write(&p, d).unwrap();
        assert_eq!(probe(&p).unwrap().fragments, 1);
    }

    #[test]
    fn video_time_going_backwards_ends_the_scan() {
        let dir = tempfile::tempdir().unwrap();
        let (_, data, _) = sample_file(dir.path());
        let init = init_of(&data);
        let nal = [0u8, 0, 0, 1, 0x41];
        let p = dir.path().join("t.mp4");
        let d = [
            init.clone(),
            cfrag(900_000, 3000, &nal),
            cfrag(0, 3000, &nal),
        ]
        .concat();
        std::fs::write(&p, d).unwrap();
        let r = probe(&p).unwrap();
        assert_eq!(r.fragments, 1);
        assert_eq!(r.start_hns, 100_000_000);
        // Overlapping (starts before the previous end) is just as bad.
        let d = [init, cfrag(0, 3000, &nal), cfrag(2999, 3000, &nal)].concat();
        std::fs::write(&p, d).unwrap();
        assert_eq!(probe(&p).unwrap().fragments, 1);
    }

    #[test]
    fn salvage_checks_only_the_tail_and_never_empties_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let (_, data, _) = sample_file(dir.path());
        let init = init_of(&data);
        let good = [0u8, 0, 0, 1, 0x41];
        let zero = [0u8; 5];
        let p = dir.path().join("t.mp4");
        // Zero-filled first fragment, good tail: only the tail is checked
        // (the start was synced long ago), so all three are kept.
        let d = [
            init.clone(),
            cfrag(0, 3000, &zero),
            cfrag(3000, 3000, &good),
            cfrag(6000, 3000, &good),
        ]
        .concat();
        std::fs::write(&p, &d).unwrap();
        assert_eq!(salvage(&p).unwrap().unwrap().fragments, 3);
        // Every fragment zero-filled: structurally valid, so kept rather
        // than deleted.
        let d = [
            init.clone(),
            cfrag(0, 3000, &zero),
            cfrag(3000, 3000, &zero),
        ]
        .concat();
        std::fs::write(&p, &d).unwrap();
        let s = salvage(&p).unwrap().unwrap();
        assert_eq!(s.fragments, 2);
        assert_eq!(std::fs::metadata(&p).unwrap().len(), d.len() as u64);
        // Empty sample in the last fragment: dropped, the rest kept.
        let d = [init, cfrag(0, 3000, &good), cfrag(3000, 3000, &[])].concat();
        std::fs::write(&p, &d).unwrap();
        assert_eq!(salvage(&p).unwrap().unwrap().fragments, 1);
    }

    #[test]
    fn writer_rejects_empty_samples() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("e.mp4");
        let mut w = Fmp4Writer::create(&p, &video_cfg(), Some(&audio_cfg())).unwrap();
        let mut v = vsample(0, true, 8);
        v.data.clear();
        assert!(w.write_fragment(&[v]).is_err());
        let mut a = asample(0);
        a.data.clear();
        assert!(w.write_fragment(&[vsample(0, true, 8), a]).is_err());
        assert_eq!(w.fragments(), 0);
        w.write_fragment(&[vsample(0, true, 8)]).unwrap();
    }
}
