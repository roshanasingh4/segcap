//! Fragmented MP4 (ISO BMFF) writer and parser.
//!
//! Each segment file is self-contained and playable on its own:
//!   ftyp + moov(mvhd, trak video [+ trak audio], mvex) + N x (moof + mdat)
//! One fragment per video GOP. Video timescale 90000, audio timescale =
//! sample rate. Brands: iso6, mp41 (not `cmfc`: CMAF allows one track per
//! file and these are muxed A+V). The server serves them in HLS with
//! EXT-X-MAP and EXT-X-BYTERANGE, using `ProbeReport::fragment_ranges`.
//!
//! CONTRACT (used by segmenter, recovery and the server's verifier):
//!
//! Implementation notes
//! - Box references are ISO/IEC 14496-12 (ISOBMFF) and 14496-15 (avcC).
//! - Every fragment is assembled in memory and handed to the OS with a single
//!   `write_all`, so after a crash the file is "init + K whole fragments +
//!   possibly one torn fragment". [`probe`] finds the end of the K-th
//!   fragment and [`salvage`] truncates there.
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
    ensure!(v.fps > 0, "fps must be positive");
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
    entries: Vec<TrunEntry>,
    samples: Vec<&'a EncodedSample>,
    has_cto: bool,
}

/// Build the run for one track. Each sample's duration runs to the next
/// sample's dts; the last sample uses its own `duration`, or `nominal_ticks`
/// if that is 0.
fn plan_track<'a>(
    track_id: u32,
    timescale: u32,
    samples: Vec<&'a EncodedSample>,
    nominal_ticks: u32,
    is_video: bool,
) -> anyhow::Result<TrackRun<'a>> {
    let mut entries = Vec::with_capacity(samples.len());
    let mut has_cto = false;
    let mut base = 0u64;
    for (i, s) in samples.iter().enumerate() {
        ensure!(s.dts >= 0, "negative dts {} on track {track_id}", s.dts);
        let t = hns_to_ticks(s.dts, timescale);
        if i == 0 {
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
            None if s.duration > 0 => hns_to_ticks(s.dts + s.duration, timescale) - t,
            None => i64::from(nominal_ticks),
        };
        let cto = hns_to_ticks(s.pts, timescale) - t;
        has_cto |= cto != 0;
        let flags = if !is_video || s.keyframe {
            FLAGS_SYNC
        } else {
            FLAGS_NON_SYNC
        };
        entries.push(TrunEntry {
            duration: u32::try_from(duration).context("sample duration out of range")?,
            size: u32::try_from(s.data.len()).context("sample too large")?,
            flags,
            cto: i32::try_from(cto).context("composition offset out of range")?,
        });
    }
    Ok(TrackRun {
        track_id,
        base_decode_time: base,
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

/// Writes one segment file. Not thread-safe; owned by the segmenter.
pub struct Fmp4Writer {
    file: File,
    path: PathBuf,
    hasher: Sha256,
    /// Bytes durably handed to the OS so far (init + whole fragments).
    len: u64,
    sequence: u32,
    nominal_video_ticks: u32,
    audio_rate: Option<u32>,
    /// Set if a failed write could not be rolled back; the file then has a
    /// torn tail and further appends would be unreachable by `probe`.
    poisoned: bool,
}

impl Fmp4Writer {
    pub fn create(
        path: &Path,
        video: &VideoTrackConfig,
        audio: Option<&AudioTrackConfig>,
    ) -> anyhow::Result<Self> {
        let init = build_init(video, audio)?;
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)
            .with_context(|| format!("create {}", path.display()))?;
        file.write_all(&init)
            .with_context(|| format!("write init segment to {}", path.display()))?;
        file.flush()?;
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
            poisoned: false,
        })
    }

    /// Write one fragment containing these samples (video GOP + overlapping audio).
    /// Flushes to the OS before returning.
    ///
    /// Within each track samples must have strictly increasing dts. Each
    /// sample lasts until the next one; the last sample of a track uses its
    /// `duration`, or the nominal frame duration (video) or 1024 samples
    /// (AAC) when that is 0.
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
            )?);
        }
        let sequence = self.sequence + 1;
        let frag = build_fragment(sequence, &runs)?;

        if let Err(e) = self.file.write_all(&frag).and_then(|()| self.file.flush()) {
            // Roll back a partial write so the next fragment lands on a box
            // boundary. If even that fails, refuse further writes.
            let rolled_back = self.file.set_len(self.len).is_ok()
                && self.file.seek(SeekFrom::Start(self.len)).is_ok();
            self.poisoned = !rolled_back;
            return Err(e).with_context(|| format!("write fragment to {}", self.path.display()));
        }
        self.hasher.update(&frag);
        self.len += frag.len() as u64;
        self.sequence = sequence;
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
    let mut tracks = Vec::new();
    for (t, body) in children(p)? {
        if &t == b"trak" {
            tracks.push(parse_trak(body)?);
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

/// What one traf contributes.
#[derive(Debug)]
struct TrafInfo {
    track_id: u32,
    base_decode_time: Option<u64>,
    samples: u32,
    duration_ticks: u64,
    /// Absolute byte ranges [start, end) of the sample data.
    data: Vec<(u64, u64)>,
}

fn parse_moof(
    p: &[u8],
    moof_start: u64,
    tracks: &[TrackInfo],
) -> Result<Vec<TrafInfo>, FormatError> {
    let mut out = Vec::new();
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
        };
        let mut cursor = base;
        for (t, body) in children(traf)? {
            match &t {
                b"tfdt" => {
                    let mut r = Rd::new(body);
                    let (v, _) = r.full()?;
                    info.base_decode_time = Some(if v == 1 {
                        r.u64()?
                    } else {
                        u64::from(r.u32()?)
                    });
                }
                b"trun" => {
                    let mut r = Rd::new(body);
                    let (_, tf) = r.full()?;
                    let count = r.u32()?;
                    if tf & TRUN_DATA_OFFSET != 0 {
                        let off = r.u32()? as i32;
                        cursor = base
                            .checked_add_signed(i64::from(off))
                            .ok_or_else(|| malformed("data offset out of range"))?;
                    }
                    if tf & TRUN_FIRST_SAMPLE_FLAGS != 0 {
                        r.u32()?;
                    }
                    let per_sample = [TRUN_DURATION, TRUN_SIZE, TRUN_FLAGS, TRUN_CTO]
                        .iter()
                        .filter(|&&f| tf & f != 0)
                        .count();
                    // Reject counts the payload cannot possibly hold before looping.
                    if (count as usize).saturating_mul(per_sample * 4) > body.len() {
                        return Err(malformed("trun sample count exceeds box"));
                    }
                    let mut size_sum = 0u64;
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
                        if tf & TRUN_CTO != 0 {
                            r.u32()?;
                        }
                        info.duration_ticks += u64::from(d);
                        size_sum += u64::from(s);
                    }
                    info.samples += count;
                    info.data.push((cursor, cursor + size_sum));
                    cursor += size_sum;
                }
                _ => {}
            }
        }
        out.push(info);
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
    if pos + 8 > file_len {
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
            if pos + 16 > file_len {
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
    Ok(Some(BoxHeader {
        typ,
        start: pos,
        header_len,
        end: pos.saturating_add(size),
    }))
}

/// Upper bound on metadata boxes we read into memory (moov, moof).
const MAX_META_BOX: u64 = 64 * 1024 * 1024;

fn read_payload(f: &mut File, h: &BoxHeader) -> anyhow::Result<Vec<u8>> {
    let len = h.end - h.start - h.header_len;
    if len > MAX_META_BOX {
        return Err(malformed(format!("{} box too large", String::from_utf8_lossy(&h.typ))).into());
    }
    let mut buf = vec![0u8; len as usize];
    f.seek(SeekFrom::Start(h.start + h.header_len))?;
    f.read_exact(&mut buf)?;
    Ok(buf)
}

/// Scan a file. Errors are either `std::io::Error` or [`FormatError`]
/// (inside `anyhow`); a truncated or garbled tail after the init segment is
/// not an error, it just ends the scan.
fn scan(path: &Path) -> anyhow::Result<ProbeReport> {
    let mut f = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let file_len = f.metadata()?.len();

    // Phase 1: ftyp then moov (free/skip/uuid allowed in between).
    let mut pos = 0u64;
    let mut seen_ftyp = false;
    let (tracks, init_len) = loop {
        let Some(h) = read_header(&mut f, pos, file_len)? else {
            return Err(malformed("file ends before the init segment is complete").into());
        };
        if h.end > file_len {
            return Err(malformed("file ends before the init segment is complete").into());
        }
        match &h.typ {
            b"ftyp" if pos == 0 => seen_ftyp = true,
            b"moov" if seen_ftyp => break (parse_moov(&read_payload(&mut f, &h)?)?, h.end),
            b"free" | b"skip" | b"uuid" if seen_ftyp => {}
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
    let video = tracks
        .iter()
        .find(|t| &t.handler == b"vide")
        .ok_or_else(|| malformed("no video track"))?
        .clone();
    let audio = tracks.iter().find(|t| &t.handler == b"soun").cloned();

    // Phase 2: moof + mdat pairs until the first incomplete or unexpected box.
    let mut rep = ProbeReport {
        init_len,
        fragments: 0,
        fragment_ranges: Vec::new(),
        video_samples: 0,
        audio_samples: 0,
        complete_len: init_len,
        duration_hns: 0,
        start_hns: 0,
        has_audio: audio.is_some(),
        width: video.width,
        height: video.height,
    };
    let mut video_start: Option<u64> = None;
    let mut video_end: u64 = 0;
    pos = init_len;
    while let Some(h) = read_header(&mut f, pos, file_len)? {
        if h.end > file_len {
            break; // torn box
        }
        match &h.typ {
            b"moof" => {
                let Ok(trafs) = parse_moof(&read_payload(&mut f, &h)?, h.start, &tracks) else {
                    break;
                };
                let Some(mdat) = read_header(&mut f, h.end, file_len)? else {
                    break;
                };
                if &mdat.typ != b"mdat" || mdat.end > file_len {
                    break;
                }
                let payload = (mdat.start + mdat.header_len, mdat.end);
                let in_mdat = trafs
                    .iter()
                    .flat_map(|t| t.data.iter())
                    .all(|&(s, e)| s >= payload.0 && e <= payload.1);
                if !in_mdat {
                    break; // sample data points outside its mdat: corrupt
                }
                // Video span of this fragment, in ticks. A fragment without
                // video (never written by segcap) gets an empty span.
                let mut frag_span = (video_end, video_end);
                for t in &trafs {
                    if t.track_id == video.id {
                        rep.video_samples += t.samples;
                        let base = t.base_decode_time.unwrap_or(video_end);
                        video_start.get_or_insert(base);
                        frag_span = (base, base + t.duration_ticks);
                        video_end = video_end.max(base + t.duration_ticks);
                    } else if audio.as_ref().is_some_and(|a| a.id == t.track_id) {
                        rep.audio_samples += t.samples;
                    }
                }
                let ts = video.timescale;
                let start_hns = ticks_to_hns(frag_span.0 as i64, ts);
                rep.fragment_ranges.push(FragmentInfo {
                    offset: h.start,
                    len: mdat.end - h.start,
                    start_hns,
                    // Difference of converted end points, so consecutive
                    // fragments tile exactly in HNS.
                    duration_hns: ticks_to_hns(frag_span.1 as i64, ts) - start_hns,
                });
                rep.fragments += 1;
                rep.complete_len = mdat.end;
                pos = mdat.end;
            }
            // Boxes that may legally sit between fragments.
            b"free" | b"skip" | b"styp" | b"sidx" | b"prft" | b"emsg" | b"uuid" => pos = h.end,
            _ => break,
        }
    }
    if let Some(start) = video_start {
        let ts = video.timescale;
        let start_hns = ticks_to_hns(start as i64, ts);
        rep.start_hns = start_hns;
        rep.duration_hns = ticks_to_hns(video_end as i64, ts) - start_hns;
    }
    Ok(rep)
}

/// Parse a segment (possibly truncated by a crash) and describe what is complete.
pub fn probe(path: &Path) -> anyhow::Result<ProbeReport> {
    scan(path)
}

/// Truncate a crashed segment to its last complete fragment. Returns the
/// report for the salvaged file, or `None` if not even one fragment survived.
///
/// I/O errors (including a missing file) are returned as errors so the
/// caller never deletes data it merely failed to read. A file whose init
/// segment is incomplete or malformed has nothing playable and yields `None`.
pub fn salvage(path: &Path) -> anyhow::Result<Option<ProbeReport>> {
    let rep = match scan(path) {
        Ok(r) => r,
        Err(e) if e.downcast_ref::<FormatError>().is_some() => return Ok(None),
        Err(e) => return Err(e),
    };
    if rep.fragments == 0 {
        return Ok(None);
    }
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
            data: vec![n as u8; len],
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
            plan_track(1, 90_000, vec![&v, &nk], 3000, true).unwrap(),
            plan_track(2, 48_000, vec![&a], 1024, false).unwrap(),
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
        let trafs = parse_moof(top[0].1, 0, &tracks).unwrap();
        let mdat_payload = (top[0].1.len() + 8 + 8) as u64;
        assert_eq!(trafs[0].data, vec![(mdat_payload, mdat_payload + 12)]);
        assert_eq!(trafs[1].data, vec![(mdat_payload + 12, mdat_payload + 22)]);
        assert_eq!(trafs[0].duration_ticks, 6000);
        assert_eq!(trafs[1].duration_ticks, 1024);
        let mfhd = child(top[0].1, b"mfhd").unwrap().unwrap();
        assert_eq!(&mfhd[4..8], &7u32.to_be_bytes());
    }
}
