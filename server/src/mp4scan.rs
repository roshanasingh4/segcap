//! Minimal, independent ISO BMFF scanner.
//!
//! Production verification uses `segcap_core::fmp4::probe`. This scanner is
//! a second implementation of the subset the server cares about (box
//! structure, fragment byte ranges, video durations), used by
//! [`crate::verify::ScanProber`] in tests and available as a fallback. It
//! walks top-level boxes with seeks (never reading `mdat` payloads), so it
//! is cheap even for large files, and reads only `moov` and each `moof`.
//!
//! Box header: 4-byte big-endian size + 4-byte type; size 1 means a 64-bit
//! size follows, size 0 means "to end of file".

use segcap_core::fmp4::{FragmentInfo, ProbeReport};
use std::io::{Read, Seek, SeekFrom};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanReport {
    /// Bytes before the first `moof` (ftyp + moov).
    pub init_len: u64,
    pub fragments: Vec<FragmentInfo>,
    pub file_len: u64,
    pub video_track_id: u32,
    pub video_timescale: u32,
    pub video_samples: u32,
    pub width: u32,
    pub height: u32,
}

impl ScanReport {
    pub fn duration_hns(&self) -> i64 {
        self.fragments.iter().map(|f| f.duration_hns).sum()
    }

    /// The same facts in the shape `segcap_core::fmp4::probe` reports.
    /// Audio is not inspected by this scanner.
    pub fn into_probe_report(self) -> ProbeReport {
        let last = self.fragments.last().expect("scan guarantees one fragment");
        ProbeReport {
            init_len: self.init_len,
            fragments: self.fragments.len() as u32,
            complete_len: last.offset + last.len,
            duration_hns: self.duration_hns(),
            start_hns: self.fragments[0].start_hns,
            fragment_ranges: self.fragments,
            video_samples: self.video_samples,
            audio_samples: 0,
            has_audio: false,
            width: self.width,
            height: self.height,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ScanError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("malformed mp4: {0}")]
    Malformed(String),
}

fn bad(msg: impl Into<String>) -> ScanError {
    ScanError::Malformed(msg.into())
}

/// Largest `moov`/`moof` we are willing to read into memory.
const MAX_META_BOX: u64 = 64 << 20;

#[derive(Debug, Clone, Copy)]
struct BoxHeader {
    typ: [u8; 4],
    offset: u64,
    header_len: u64,
    size: u64,
}

fn read_header<R: Read + Seek>(
    r: &mut R,
    offset: u64,
    file_len: u64,
) -> Result<BoxHeader, ScanError> {
    let remaining = file_len - offset;
    if remaining < 8 {
        return Err(bad(format!(
            "{remaining} trailing bytes at offset {offset}"
        )));
    }
    r.seek(SeekFrom::Start(offset))?;
    let mut h = [0u8; 8];
    r.read_exact(&mut h)?;
    let size32 = u32::from_be_bytes([h[0], h[1], h[2], h[3]]);
    let typ = [h[4], h[5], h[6], h[7]];
    let (size, header_len) = match size32 {
        0 => (remaining, 8),
        1 => {
            let mut l = [0u8; 8];
            r.read_exact(&mut l)?;
            (u64::from_be_bytes(l), 16)
        }
        n => (u64::from(n), 8),
    };
    if size < header_len {
        return Err(bad(format!(
            "box {} at {offset} has size {size}",
            fourcc(&typ)
        )));
    }
    if size > remaining {
        return Err(bad(format!(
            "box {} at {offset} needs {size} bytes, only {remaining} left (truncated)",
            fourcc(&typ)
        )));
    }
    Ok(BoxHeader {
        typ,
        offset,
        header_len,
        size,
    })
}

fn fourcc(t: &[u8; 4]) -> String {
    t.iter()
        .map(|&b| if b.is_ascii_graphic() { b as char } else { '?' })
        .collect()
}

fn read_body<R: Read + Seek>(r: &mut R, h: &BoxHeader) -> Result<Vec<u8>, ScanError> {
    let len = h.size - h.header_len;
    if len > MAX_META_BOX {
        return Err(bad(format!(
            "{} box too large ({len} bytes)",
            fourcc(&h.typ)
        )));
    }
    r.seek(SeekFrom::Start(h.offset + h.header_len))?;
    let mut buf = vec![0u8; len as usize];
    r.read_exact(&mut buf)?;
    Ok(buf)
}

/// Iterate child boxes inside an in-memory box body.
fn children(mut data: &[u8]) -> impl Iterator<Item = Result<([u8; 4], &[u8]), ScanError>> {
    std::iter::from_fn(move || {
        if data.is_empty() {
            return None;
        }
        if data.len() < 8 {
            data = &[];
            return Some(Err(bad("truncated child box header")));
        }
        let size32 = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as u64;
        let typ = [data[4], data[5], data[6], data[7]];
        let (size, hl) = match size32 {
            0 => (data.len() as u64, 8u64),
            1 if data.len() >= 16 => (u64::from_be_bytes(data[8..16].try_into().unwrap()), 16),
            1 => {
                data = &[];
                return Some(Err(bad("truncated 64-bit child box header")));
            }
            n => (n, 8),
        };
        if size < hl || size > data.len() as u64 {
            data = &[];
            return Some(Err(bad(format!(
                "child box {} has bad size {size}",
                fourcc(&typ)
            ))));
        }
        let body = &data[hl as usize..size as usize];
        data = &data[size as usize..];
        Some(Ok((typ, body)))
    })
}

fn find<'a>(data: &'a [u8], typ: &[u8; 4]) -> Result<Option<&'a [u8]>, ScanError> {
    for c in children(data) {
        let (t, body) = c?;
        if &t == typ {
            return Ok(Some(body));
        }
    }
    Ok(None)
}

/// Cursor over a big-endian byte slice.
struct Be<'a>(&'a [u8]);

impl Be<'_> {
    fn take(&mut self, n: usize) -> Result<&[u8], ScanError> {
        if self.0.len() < n {
            return Err(bad("box body too short"));
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Ok(a)
    }
    fn u8(&mut self) -> Result<u8, ScanError> {
        Ok(self.take(1)?[0])
    }
    fn u32(&mut self) -> Result<u32, ScanError> {
        Ok(u32::from_be_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn u64(&mut self) -> Result<u64, ScanError> {
        Ok(u64::from_be_bytes(self.take(8)?.try_into().unwrap()))
    }
    /// FullBox version and 24-bit flags.
    fn full(&mut self) -> Result<(u8, u32), ScanError> {
        let v = self.u8()?;
        let f = self.take(3)?;
        Ok((v, u32::from_be_bytes([0, f[0], f[1], f[2]])))
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct TrackInfo {
    track_id: u32,
    timescale: u32,
    is_video: bool,
    default_sample_duration: u32,
    width: u32,
    height: u32,
}

fn parse_moov(moov: &[u8]) -> Result<Vec<TrackInfo>, ScanError> {
    let mut tracks = Vec::new();
    let mut trex_defaults = Vec::new();
    for c in children(moov) {
        let (t, body) = c?;
        match &t {
            b"trak" => {
                let mut ti = TrackInfo::default();
                let tkhd = find(body, b"tkhd")?.ok_or_else(|| bad("trak without tkhd"))?;
                let mut b = Be(tkhd);
                let (v, _) = b.full()?;
                b.take(if v == 1 { 16 } else { 8 })?;
                ti.track_id = b.u32()?;
                // reserved, duration, reserved[2], layer, alt group, volume,
                // reserved, matrix[9], then 16.16 width and height.
                b.take(if v == 1 { 4 + 8 } else { 4 + 4 } + 8 + 8 + 36)?;
                ti.width = b.u32()? >> 16;
                ti.height = b.u32()? >> 16;
                let mdia = find(body, b"mdia")?.ok_or_else(|| bad("trak without mdia"))?;
                let mdhd = find(mdia, b"mdhd")?.ok_or_else(|| bad("mdia without mdhd"))?;
                let mut b = Be(mdhd);
                let (v, _) = b.full()?;
                b.take(if v == 1 { 16 } else { 8 })?;
                ti.timescale = b.u32()?;
                if let Some(hdlr) = find(mdia, b"hdlr")? {
                    let mut b = Be(hdlr);
                    b.full()?;
                    b.take(4)?;
                    ti.is_video = b.take(4)? == b"vide";
                }
                tracks.push(ti);
            }
            b"mvex" => {
                for c in children(body) {
                    let (t, body) = c?;
                    if &t == b"trex" {
                        let mut b = Be(body);
                        b.full()?;
                        let id = b.u32()?;
                        b.take(4)?;
                        trex_defaults.push((id, b.u32()?));
                    }
                }
            }
            _ => {}
        }
    }
    for (id, dur) in trex_defaults {
        if let Some(t) = tracks.iter_mut().find(|t| t.track_id == id) {
            t.default_sample_duration = dur;
        }
    }
    Ok(tracks)
}

/// Timing of one track within one fragment, in track timescale units.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TrafTiming {
    base: u64,
    duration: u64,
    samples: u32,
}

/// Timing for the given track, or `None` if the fragment has no run for it.
fn parse_moof(moof: &[u8], track: &TrackInfo) -> Result<Option<TrafTiming>, ScanError> {
    for c in children(moof) {
        let (t, traf) = c?;
        if &t != b"traf" {
            continue;
        }
        let tfhd = find(traf, b"tfhd")?.ok_or_else(|| bad("traf without tfhd"))?;
        let mut b = Be(tfhd);
        let (_, flags) = b.full()?;
        if b.u32()? != track.track_id {
            continue;
        }
        if flags & 0x01 != 0 {
            b.take(8)?;
        }
        if flags & 0x02 != 0 {
            b.take(4)?;
        }
        let default_dur = if flags & 0x08 != 0 {
            b.u32()?
        } else {
            track.default_sample_duration
        };

        let mut base = 0u64;
        let mut total = 0u64;
        let mut samples = 0u32;
        for c in children(traf) {
            let (t, body) = c?;
            match &t {
                b"tfdt" => {
                    let mut b = Be(body);
                    let (v, _) = b.full()?;
                    base = if v == 1 {
                        b.u64()?
                    } else {
                        u64::from(b.u32()?)
                    };
                }
                b"trun" => {
                    let mut b = Be(body);
                    let (_, flags) = b.full()?;
                    let count = b.u32()?;
                    samples = samples.saturating_add(count);
                    if flags & 0x001 != 0 {
                        b.take(4)?;
                    }
                    if flags & 0x004 != 0 {
                        b.take(4)?;
                    }
                    let per_sample = [0x100u32, 0x200, 0x400, 0x800]
                        .iter()
                        .filter(|&&f| flags & f != 0)
                        .count();
                    if flags & 0x100 == 0 {
                        total += u64::from(count) * u64::from(default_dur);
                        b.take(per_sample * 4 * count as usize)?;
                    } else {
                        for _ in 0..count {
                            total += u64::from(b.u32()?);
                            b.take((per_sample - 1) * 4)?;
                        }
                    }
                }
                _ => {}
            }
        }
        return Ok(Some(TrafTiming {
            base,
            duration: total,
            samples,
        }));
    }
    Ok(None)
}

fn to_hns(units: u64, timescale: u32) -> i64 {
    // Round to nearest; i128 avoids overflow for any realistic input.
    let ts = i128::from(timescale);
    ((i128::from(units) * 10_000_000 + ts / 2) / ts) as i64
}

/// Scan a segment file. Fails on anything a strict player would choke on:
/// truncation, trailing garbage, `mdat` outside a fragment, missing video.
pub fn scan<R: Read + Seek>(r: &mut R) -> Result<ScanReport, ScanError> {
    let file_len = r.seek(SeekFrom::End(0))?;
    let mut offset = 0u64;
    let mut video: Option<TrackInfo> = None;
    let mut init_len: Option<u64> = None;
    let mut fragments = Vec::new();
    // moof start + parsed timing, waiting for its mdat.
    let mut open_moof: Option<(u64, TrafTiming)> = None;
    let mut video_samples = 0u32;
    let mut saw_ftyp = false;

    while offset < file_len {
        let h = read_header(r, offset, file_len)?;
        match &h.typ {
            b"ftyp" | b"styp" => saw_ftyp = true,
            b"moov" => {
                if init_len.is_some() {
                    return Err(bad("moov after first moof"));
                }
                let tracks = parse_moov(&read_body(r, &h)?)?;
                video = tracks.into_iter().find(|t| t.is_video);
                if video.is_none() {
                    return Err(bad("no video track"));
                }
            }
            b"moof" => {
                if open_moof.is_some() {
                    return Err(bad(format!("moof at {offset} follows a moof without mdat")));
                }
                let v = video.ok_or_else(|| bad("moof before moov"))?;
                if v.timescale == 0 {
                    return Err(bad("video timescale is zero"));
                }
                init_len.get_or_insert(offset);
                let timing = parse_moof(&read_body(r, &h)?, &v)?
                    .ok_or_else(|| bad(format!("moof at {offset} has no video traf")))?;
                open_moof = Some((offset, timing));
            }
            b"mdat" => {
                let (start, t) = open_moof
                    .take()
                    .ok_or_else(|| bad(format!("mdat at {offset} outside a fragment")))?;
                let v = video.expect("moof implies video");
                video_samples = video_samples.saturating_add(t.samples);
                fragments.push(FragmentInfo {
                    offset: start,
                    len: offset + h.size - start,
                    start_hns: to_hns(t.base, v.timescale),
                    duration_hns: to_hns(t.duration, v.timescale),
                });
            }
            // free, skip, sidx, mfra, prft, emsg, uuid, meta: ignored.
            _ => {}
        }
        offset += h.size;
    }

    if open_moof.is_some() {
        return Err(bad("last moof has no mdat (truncated)"));
    }
    if !saw_ftyp {
        return Err(bad("missing ftyp"));
    }
    let video = video.ok_or_else(|| bad("missing moov"))?;
    if fragments.is_empty() {
        return Err(bad("no fragments"));
    }
    Ok(ScanReport {
        init_len: init_len.expect("fragments imply a moof"),
        fragments,
        file_len,
        video_track_id: video.track_id,
        video_timescale: video.timescale,
        video_samples,
        width: video.width,
        height: video.height,
    })
}

/// Tiny fMP4 writer for tests (here and in integration tests). Produces
/// structurally valid files: ftyp, moov(mvhd, trak(tkhd, mdia(mdhd, hdlr)),
/// mvex(trex)), then moof(mfhd, traf(tfhd, tfdt, trun)) + mdat per fragment.
#[doc(hidden)]
pub mod synth {
    pub struct Fragment {
        pub base_decode_time: u64,
        /// (duration, size) per sample, in track timescale units / bytes.
        pub samples: Vec<(u32, u32)>,
    }

    fn bx(typ: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut v = Vec::with_capacity(body.len() + 8);
        v.extend_from_slice(&((body.len() + 8) as u32).to_be_bytes());
        v.extend_from_slice(typ);
        v.extend_from_slice(body);
        v
    }

    fn full(typ: &[u8; 4], version: u8, flags: u32, body: &[u8]) -> Vec<u8> {
        let mut b = vec![version];
        b.extend_from_slice(&flags.to_be_bytes()[1..]);
        b.extend_from_slice(body);
        bx(typ, &b)
    }

    pub const TRACK_ID: u32 = 1;

    pub fn init(timescale: u32, width: u32, height: u32) -> Vec<u8> {
        let mut out = bx(b"ftyp", b"iso6\0\0\0\0iso6cmfcmp41");
        let mut mvhd = vec![0u8; 8];
        mvhd.extend_from_slice(&1000u32.to_be_bytes());
        mvhd.extend_from_slice(&[0u8; 84]);
        let mut tkhd = vec![0u8; 8];
        tkhd.extend_from_slice(&TRACK_ID.to_be_bytes());
        tkhd.extend_from_slice(&[0u8; 60]);
        tkhd.extend_from_slice(&(width << 16).to_be_bytes());
        tkhd.extend_from_slice(&(height << 16).to_be_bytes());
        let mut mdhd = vec![0u8; 8];
        mdhd.extend_from_slice(&timescale.to_be_bytes());
        mdhd.extend_from_slice(&[0u8; 8]);
        let mut hdlr = vec![0u8; 4];
        hdlr.extend_from_slice(b"vide");
        hdlr.extend_from_slice(&[0u8; 13]);
        let mdia = [full(b"mdhd", 0, 0, &mdhd), full(b"hdlr", 0, 0, &hdlr)].concat();
        let trak = [full(b"tkhd", 0, 3, &tkhd), bx(b"mdia", &mdia)].concat();
        let mut trex = TRACK_ID.to_be_bytes().to_vec();
        trex.extend_from_slice(&1u32.to_be_bytes());
        trex.extend_from_slice(&[0u8; 12]);
        let moov = [
            full(b"mvhd", 0, 0, &mvhd),
            bx(b"trak", &trak),
            bx(b"mvex", &full(b"trex", 0, 0, &trex)),
        ]
        .concat();
        out.extend(bx(b"moov", &moov));
        out
    }

    pub fn fragment(seq: u32, f: &Fragment) -> Vec<u8> {
        let mfhd = full(b"mfhd", 0, 0, &seq.to_be_bytes());
        let tfhd = full(b"tfhd", 0, 0x020000, &TRACK_ID.to_be_bytes());
        let tfdt = full(b"tfdt", 1, 0, &f.base_decode_time.to_be_bytes());
        let mut trun = (f.samples.len() as u32).to_be_bytes().to_vec();
        trun.extend_from_slice(&0u32.to_be_bytes()); // data offset, patched below
        for (d, s) in &f.samples {
            trun.extend_from_slice(&d.to_be_bytes());
            trun.extend_from_slice(&s.to_be_bytes());
        }
        let trun = full(b"trun", 0, 0x000301, &trun);
        let traf = bx(b"traf", &[tfhd, tfdt, trun].concat());
        let mut moof = bx(b"moof", &[mfhd, traf].concat());
        // data_offset: from moof start to first byte of mdat payload.
        let data_offset = (moof.len() + 8) as u32;
        let pos = moof.len() - (8 * f.samples.len()) - 4;
        moof[pos..pos + 4].copy_from_slice(&data_offset.to_be_bytes());
        let payload_len: usize = f.samples.iter().map(|&(_, s)| s as usize).sum();
        let payload: Vec<u8> = (0..payload_len).map(|i| (i % 251) as u8).collect();
        [moof, bx(b"mdat", &payload)].concat()
    }

    /// A whole segment: init + fragments.
    pub fn segment(timescale: u32, fragments: &[Fragment]) -> Vec<u8> {
        let mut out = init(timescale, 1920, 1080);
        for (i, f) in fragments.iter().enumerate() {
            out.extend(fragment(i as u32 + 1, f));
        }
        out
    }

    /// `n` fragments of `gop` frames at 30 fps (timescale 90000), each
    /// sample `sample_size` bytes, starting at `start` (timescale units).
    pub fn simple_segment(n: usize, gop: usize, sample_size: u32, start: u64) -> Vec<u8> {
        let frags: Vec<Fragment> = (0..n)
            .map(|i| Fragment {
                base_decode_time: start + (i * gop) as u64 * 3000,
                samples: vec![(3000, sample_size); gop],
            })
            .collect();
        segment(90_000, &frags)
    }
}

#[cfg(test)]
mod tests {
    use super::synth::*;
    use super::*;
    use std::io::Cursor;

    #[test]
    fn scans_synthetic_segment() {
        let data = simple_segment(3, 60, 100, 90_000);
        let r = scan(&mut Cursor::new(&data)).unwrap();
        assert_eq!(r.fragments.len(), 3);
        assert_eq!(r.video_timescale, 90_000);
        assert_eq!(r.file_len, data.len() as u64);
        // Ranges tile the file after the init part.
        let mut expect = r.init_len;
        for f in &r.fragments {
            assert_eq!(f.offset, expect);
            assert_eq!(&data[f.offset as usize + 4..f.offset as usize + 8], b"moof");
            expect += f.len;
            assert_eq!(f.duration_hns, 20_000_000); // 60 frames at 30 fps
        }
        assert_eq!(expect, data.len() as u64);
        assert_eq!(r.fragments[0].start_hns, 10_000_000);
        assert_eq!(r.fragments[1].start_hns, 30_000_000);
        assert_eq!(r.duration_hns(), 60_000_000);
        assert_eq!(&data[4..8], b"ftyp");
        assert_eq!((r.width, r.height, r.video_samples), (1920, 1080, 180));
        let p = r.into_probe_report();
        assert_eq!(p.complete_len, data.len() as u64);
        assert_eq!(p.fragments, 3);
    }

    #[test]
    fn default_durations_from_tfhd() {
        // Hand-built traf: tfhd with default duration 0x08, trun with only sizes.
        let mut tfhd = vec![0, 0, 0, 0x08];
        tfhd.extend_from_slice(&1u32.to_be_bytes());
        tfhd.extend_from_slice(&50u32.to_be_bytes());
        let tfhd = [&((tfhd.len() + 8) as u32).to_be_bytes()[..], b"tfhd", &tfhd].concat();
        let mut trun = vec![0, 0, 0x02, 0x00];
        trun.extend_from_slice(&4u32.to_be_bytes());
        for _ in 0..4 {
            trun.extend_from_slice(&7u32.to_be_bytes());
        }
        let trun = [&((trun.len() + 8) as u32).to_be_bytes()[..], b"trun", &trun].concat();
        let traf_body = [tfhd, trun].concat();
        let traf = [
            &((traf_body.len() + 8) as u32).to_be_bytes()[..],
            b"traf",
            &traf_body,
        ]
        .concat();
        let ti = TrackInfo {
            track_id: 1,
            timescale: 1000,
            is_video: true,
            default_sample_duration: 33,
            width: 0,
            height: 0,
        };
        let t = parse_moof(&traf, &ti).unwrap().unwrap();
        assert_eq!((t.base, t.duration, t.samples), (0, 200, 4));
    }

    #[test]
    fn large_size_boxes() {
        // A free box using the 64-bit size form between init and fragments.
        let mut data = init(90_000, 1280, 720);
        let mut free = 1u32.to_be_bytes().to_vec();
        free.extend_from_slice(b"free");
        free.extend_from_slice(&24u64.to_be_bytes());
        free.extend_from_slice(&[0u8; 8]);
        data.extend(free);
        let init_end = data.len() as u64;
        data.extend(fragment(
            1,
            &Fragment {
                base_decode_time: 0,
                samples: vec![(3000, 10); 3],
            },
        ));
        let r = scan(&mut Cursor::new(&data)).unwrap();
        assert_eq!(r.init_len, init_end);
        assert_eq!(r.fragments.len(), 1);
        assert_eq!(r.fragments[0].duration_hns, 1_000_000);
    }

    #[test]
    fn rejects_truncated_and_garbage() {
        let data = simple_segment(2, 30, 50, 0);
        for cut in [data.len() - 1, data.len() - 50, 20] {
            assert!(scan(&mut Cursor::new(&data[..cut])).is_err(), "cut {cut}");
        }
        let mut garbage = data.clone();
        garbage.extend_from_slice(&[1, 2, 3]);
        assert!(scan(&mut Cursor::new(&garbage)).is_err());
        // Init only.
        let init = init(90_000, 1, 1);
        assert!(matches!(
            scan(&mut Cursor::new(&init)),
            Err(ScanError::Malformed(m)) if m.contains("no fragments")
        ));
    }
}
