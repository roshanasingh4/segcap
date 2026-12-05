//! HLS media playlist over a session's segments.
//!
//! The playlist is `#EXT-X-PLAYLIST-TYPE:EVENT`, so players may assume it
//! only ever grows. [`render`] guarantees that: for any sequence of segment
//! state changes the server allows, every later rendering starts with the
//! earlier one (ignoring `#EXT-X-ENDLIST`, which is only ever added). The
//! property test at the bottom checks this over random histories.
//!
//! One thing changes lines that were already published, and it is not a
//! state change: retention deleting a segment's file (`video_expired`,
//! see `lifecycle.rs`). The file's entries then become `#EXT-X-GAP`
//! entries, one for each of its fragments with the same durations, and
//! its `#EXT-X-MAP` goes. The number of media segments, their durations
//! and the number of discontinuities stay what they were, so media
//! sequence numbers, discontinuity sequence numbers and every position
//! on the timeline are the same before and after: a player that reloads
//! the playlist finds each segment it knew at the same place, some of
//! them now marked as gaps. Without this the playlist would keep
//! pointing at a file that answers 410.
//!
//! How that is achieved:
//! - The header is constant. `#EXT-X-TARGETDURATION` is
//!   [`TARGET_DURATION_SECS`], and the verifier rejects any fragment longer
//!   than that (`limit_exceeded`), so it never has to grow.
//! - Only the contiguous prefix of final segments (`verified` or `lost`)
//!   is listed, and final states never change.
//! - Media URIs are stable API paths, `segments/{index}/media` relative to
//!   the playlist, which redirect to a short-lived presigned URL. A
//!   presigned URL in the playlist would change on every request.
//! - All times come from the verifier's probe, never from the client.
//! - A lost segment becomes `#EXT-X-GAP` entries. A run of lost segments is
//!   published only once the next segment is verified (its probed start
//!   closes the hole) or the session has ended and the run is at the end.
//!   Each lost segment's gap duration is fixed at its first publication:
//!   [`Rendered::new_gaps`] lists the ones computed now, the caller stores
//!   them, and later renderings use the stored value. A gap is cut into
//!   [`GAP_PIECE_HNS`] pieces plus a remainder, a function of its own
//!   duration only.
//! - Gap lengths derive from client-influenced numbers (a lost segment's
//!   claimed duration, the distance between two probed starts), so they are
//!   bounded here whatever the database holds: one gap, and the hole shared
//!   by a run of lost segments, is at most [`MAX_GAP_HNS`], and all gaps of
//!   a playlist together at most [`MAX_TOTAL_GAP_HNS`]. Both limits are
//!   applied in playlist order to final values only, so they cannot change
//!   an entry that was already published. All time arithmetic saturates.
//! - `#EXT-X-ENDLIST` is written only once the session has ended, the
//!   client has reported its `segment_count`, and every one of those
//!   segments is listed. Without the count the server cannot know that no
//!   further segment will arrive, and an ended playlist must never grow.
//! - A leading gap (segment 0 lost) has no previous `#EXT-X-MAP` to belong
//!   to, so it is published only together with the first verified segment,
//!   whose map is declared before the gap.
//!
//! Layout: each segment file is a self-contained fMP4 with its own init
//! section, addressed with `#EXT-X-MAP:URI=..,BYTERANGE="<init_len>@0"`, and
//! each moof+mdat pair is one HLS media segment via `#EXT-X-BYTERANGE`.
//! `#EXT-X-DISCONTINUITY` precedes every segment file after the first:
//! every file restarts its init section, and an encoder fallback or crash
//! recovery can change codec parameters or break timestamp continuity at
//! any file boundary. `#EXT-X-INDEPENDENT-SEGMENTS` is not declared: a
//! fragment cut by the recorder's safety valve may not start on a keyframe.
//!
//! A hole in session time between two consecutive verified segments (the
//! recorder dropped video for a while and declared a `video_gap`; the next
//! segment starts at its own, later session time) needs nothing more: the
//! discontinuity tag lets the player continue with the later timestamps,
//! and no `#EXT-X-GAP` entry is written, because nothing is missing from
//! storage. Playback runs straight from the last frame before the hole to
//! the first after it; readers that want session time map each segment by
//! its own start (the segment list of the API carries it).

use segcap_core::fmp4::FragmentInfo;
use segcap_core::model::{Hns, SegmentIndex, HNS_PER_SEC};
use std::collections::BTreeMap;
use std::fmt::Write;

/// Constant `#EXT-X-TARGETDURATION`. See [`crate::verify::MAX_FRAGMENT_HNS`].
pub const TARGET_DURATION_SECS: i64 = 12;

/// Gaps are listed in pieces of this length plus a shorter remainder.
pub const GAP_PIECE_HNS: Hns = 10 * HNS_PER_SEC;

/// Longest gap listed for one lost segment, and for the hole shared by one
/// run of lost segments. Longer ones are cut to this.
pub const MAX_GAP_HNS: Hns = 3600 * HNS_PER_SEC;

/// Most gap time one playlist lists in total; later gaps get length zero.
/// Bounds the size of the playlist (at most 8640 full gap pieces plus one
/// remainder per lost segment) no matter how many holes a session has.
pub const MAX_TOTAL_GAP_HNS: Hns = 24 * MAX_GAP_HNS;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SegState {
    Pending,
    Uploaded,
    Verified,
    Failed,
    Lost,
}

impl SegState {
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "pending" => Self::Pending,
            "uploaded" => Self::Uploaded,
            "verified" => Self::Verified,
            "failed" => Self::Failed,
            "lost" => Self::Lost,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone)]
pub struct PlaylistSegment {
    pub index: SegmentIndex,
    pub state: SegState,
    /// Verified segments: probed init section length.
    pub init_len: Option<u64>,
    /// Verified segments: probed fragments, in file order.
    pub fragments: Vec<FragmentInfo>,
    /// Lost segments: gap duration fixed at first publication.
    pub gap_hns: Option<Hns>,
    /// Lost segments: the client's duration, if it sealed the segment
    /// before losing it. Only used for a trailing gap of an ended session.
    pub client_duration_hns: Option<Hns>,
    /// Verified segments: retention deleted the file. Its fragments are
    /// listed as gaps.
    pub video_expired: bool,
}

pub struct PlaylistInput<'a> {
    pub segments: &'a [PlaylistSegment],
    /// Index the playlist starts at: 0, or the first segment of a later
    /// page (which must be verified, so the page opens with its own map).
    pub first_index: SegmentIndex,
    /// Session is `stopped` or `interrupted`.
    pub ended: bool,
    /// Segments the session produced, as reported with its final state.
    /// Until it is known the playlist stays open (no `#EXT-X-ENDLIST`, no
    /// trailing gap): more segments may still be registered.
    pub segment_count: Option<u32>,
    /// Fallback gap length for a trailing lost segment with no duration.
    pub segment_target_hns: Hns,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rendered {
    pub text: String,
    /// Gap durations computed for the first time: (index, gap_hns). The
    /// caller must store them so later renderings repeat them exactly.
    pub new_gaps: Vec<(SegmentIndex, Hns)>,
}

enum Entry<'a> {
    Media(&'a PlaylistSegment),
    /// A verified segment whose file retention deleted.
    Expired(&'a PlaylistSegment),
    Gap {
        index: SegmentIndex,
        duration: Hns,
    },
}

fn first_start(s: &PlaylistSegment) -> Option<Hns> {
    s.fragments.first().map(|f| f.start_hns)
}

fn end_of(s: &PlaylistSegment) -> Option<Hns> {
    s.fragments
        .last()
        .map(|f| f.start_hns.saturating_add(f.duration_hns))
}

/// A lost segment's stored gap, bounded like a freshly computed one.
fn stored_gap(s: &PlaylistSegment) -> Option<Hns> {
    s.gap_hns.map(|g| g.clamp(0, MAX_GAP_HNS))
}

fn is_listable(s: &PlaylistSegment) -> bool {
    s.state == SegState::Verified && s.init_len.is_some() && !s.fragments.is_empty()
}

/// Render the playlist. `media_uri(index)` is the URI of a segment file;
/// it must not change between calls for the same index.
pub fn render(input: &PlaylistInput<'_>, media_uri: impl Fn(SegmentIndex) -> String) -> Rendered {
    let by_index: BTreeMap<SegmentIndex, &PlaylistSegment> =
        input.segments.iter().map(|s| (s.index, s)).collect();
    // Known only once the session ended and the client reported its count.
    let final_count: Option<u32> = input.segment_count.filter(|_| input.ended);

    let mut entries: Vec<Entry<'_>> = Vec::new();
    let mut new_gaps = Vec::new();
    let mut prev_end: Hns = 0;
    let mut gap_budget: Hns = MAX_TOTAL_GAP_HNS;
    let mut complete = false;
    let mut pos: SegmentIndex = input.first_index;
    loop {
        if final_count == Some(pos) {
            complete = true;
            break;
        }
        let Some(&seg) = by_index.get(&pos) else {
            break;
        };
        match seg.state {
            SegState::Verified if is_listable(seg) => {
                // The same place on the timeline either way.
                entries.push(if seg.video_expired {
                    Entry::Expired(seg)
                } else {
                    Entry::Media(seg)
                });
                prev_end = end_of(seg).unwrap_or(prev_end);
                let Some(next_pos) = pos.checked_add(1) else {
                    break;
                };
                pos = next_pos;
            }
            SegState::Lost => {
                let mut run = vec![seg];
                let mut after = pos.checked_add(1);
                while let Some(&s) = after
                    .and_then(|a| by_index.get(&a))
                    .filter(|s| s.state == SegState::Lost)
                {
                    run.push(s);
                    after = after.and_then(|a| a.checked_add(1));
                }
                let Some(after) = after else {
                    break; // the index space is exhausted; nothing can follow
                };
                // Its probed start closes the hole whether or not its
                // file still exists.
                let next = by_index.get(&after).copied().filter(|s| is_listable(s));
                let durations: Vec<Hns> = if let Some(next) = next {
                    // The hole between our neighbours, shared by the run.
                    let hole = first_start(next)
                        .unwrap_or(prev_end)
                        .saturating_sub(prev_end);
                    share_hole(&run, hole.clamp(0, MAX_GAP_HNS))
                } else if final_count == Some(after) {
                    run.iter()
                        .map(|s| {
                            stored_gap(s).unwrap_or_else(|| {
                                s.client_duration_hns
                                    .filter(|d| *d > 0)
                                    .unwrap_or(input.segment_target_hns)
                            })
                        })
                        .collect()
                } else {
                    break; // wait for the neighbour, so the gap is final
                };
                for (s, &d) in run.iter().zip(&durations) {
                    // In playlist order, so an earlier gap never changes.
                    let d = d.clamp(0, MAX_GAP_HNS).min(gap_budget);
                    gap_budget -= d;
                    if s.gap_hns.is_none() {
                        new_gaps.push((s.index, d));
                    }
                    entries.push(Entry::Gap {
                        index: s.index,
                        duration: d,
                    });
                    prev_end = prev_end.saturating_add(d);
                }
                pos = after;
            }
            _ => break,
        }
    }

    let mut out = String::new();
    out.push_str("#EXTM3U\n#EXT-X-VERSION:7\n");
    let _ = writeln!(out, "#EXT-X-TARGETDURATION:{TARGET_DURATION_SECS}");
    out.push_str("#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-PLAYLIST-TYPE:EVENT\n");

    // A leading gap borrows the map of the first file after it. Found
    // once: in a session that lost every segment there is none, and
    // looking again for each gap would be quadratic.
    let first_media: Option<&PlaylistSegment> = entries.iter().find_map(|e| match e {
        Entry::Media(seg) => Some(*seg),
        Entry::Expired(_) | Entry::Gap { .. } => None,
    });
    // The file whose map is in effect, if any.
    let mut map_of: Option<SegmentIndex> = None;
    // Segment files listed so far, expired ones included. A discontinuity
    // precedes every file but the first, whether or not the file still
    // exists: expiry must not change how many there are.
    let mut files = 0usize;
    for e in &entries {
        match e {
            Entry::Media(seg) => {
                let uri = media_uri(seg.index);
                if files > 0 {
                    out.push_str("#EXT-X-DISCONTINUITY\n");
                }
                files += 1;
                // Already in effect if a leading gap borrowed it.
                if map_of != Some(seg.index) {
                    write_map(&mut out, &uri, seg);
                    map_of = Some(seg.index);
                }
                for f in &seg.fragments {
                    let _ = writeln!(out, "#EXTINF:{},", secs(f.duration_hns.max(0)));
                    let _ = writeln!(out, "#EXT-X-BYTERANGE:{}@{}", f.len, f.offset);
                    let _ = writeln!(out, "{uri}");
                }
            }
            Entry::Expired(seg) => {
                if files > 0 {
                    out.push_str("#EXT-X-DISCONTINUITY\n");
                }
                files += 1;
                // Its own map is gone with the file. Like a leading gap,
                // leading expired entries borrow the map of the first
                // file that is still there.
                if map_of.is_none() {
                    if let Some(next) = first_media {
                        write_map(&mut out, &media_uri(next.index), next);
                        map_of = Some(next.index);
                    }
                }
                let index = seg.index;
                for (p, f) in seg.fragments.iter().enumerate() {
                    out.push_str("#EXT-X-GAP\n");
                    let _ = writeln!(out, "#EXTINF:{},", secs(f.duration_hns.max(0)));
                    let _ = writeln!(out, "expired-{index:06}-{p}.mp4");
                }
            }
            Entry::Gap { index, duration } => {
                if map_of.is_none() {
                    // No map yet means no media entry came before this
                    // gap, so the first media entry of all is the first
                    // one after it.
                    if let Some(next) = first_media {
                        write_map(&mut out, &media_uri(next.index), next);
                        map_of = Some(next.index);
                    }
                }
                for (p, d) in gap_pieces(*duration).enumerate() {
                    out.push_str("#EXT-X-GAP\n");
                    let _ = writeln!(out, "#EXTINF:{},", secs(d));
                    let _ = writeln!(out, "gap-{index:06}-{p}.mp4");
                }
            }
        }
    }
    if complete {
        out.push_str("#EXT-X-ENDLIST\n");
    }
    Rendered {
        text: out,
        new_gaps,
    }
}

fn write_map(out: &mut String, uri: &str, seg: &PlaylistSegment) {
    let init_len = seg.init_len.unwrap_or(0);
    let _ = writeln!(out, "#EXT-X-MAP:URI=\"{uri}\",BYTERANGE=\"{init_len}@0\"");
}

/// Durations for a run of lost segments sharing `hole`. Stored durations
/// are kept; the rest of the hole is split evenly among the others.
fn share_hole(run: &[&PlaylistSegment], hole: Hns) -> Vec<Hns> {
    let stored = run
        .iter()
        .filter_map(|s| stored_gap(s))
        .fold(0, Hns::saturating_add);
    // At least 1: only divided by when some segment has no stored gap.
    let open = (run.iter().filter(|s| s.gap_hns.is_none()).count() as Hns).max(1);
    let rest = hole.saturating_sub(stored).max(0);
    let mut k = 0;
    run.iter()
        .map(|s| {
            stored_gap(s).unwrap_or_else(|| {
                let d = rest / open + Hns::from(k < rest % open);
                k += 1;
                d
            })
        })
        .collect()
}

/// [`GAP_PIECE_HNS`] pieces, then the remainder. Empty for zero or less.
/// Lazy and clamped to [`MAX_GAP_HNS`]: at most 360 items, nothing
/// allocated, whatever the argument.
pub fn gap_pieces(duration: Hns) -> impl Iterator<Item = Hns> {
    let d = duration.clamp(0, MAX_GAP_HNS);
    let rem = d % GAP_PIECE_HNS;
    std::iter::repeat_n(GAP_PIECE_HNS, (d / GAP_PIECE_HNS) as usize).chain((rem > 0).then_some(rem))
}

fn secs(hns: Hns) -> String {
    format!("{}.{:06}", hns / HNS_PER_SEC, (hns % HNS_PER_SEC) / 10)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::rngs::StdRng;
    use rand::{Rng, SeedableRng};

    const S: Hns = HNS_PER_SEC;

    fn frag(offset: u64, len: u64, start: Hns, dur: Hns) -> FragmentInfo {
        FragmentInfo {
            offset,
            len,
            start_hns: start,
            duration_hns: dur,
        }
    }

    fn verified(index: u32, start: Hns) -> PlaylistSegment {
        PlaylistSegment {
            index,
            state: SegState::Verified,
            init_len: Some(700),
            fragments: vec![
                frag(700, 1000, start, 2 * S),
                frag(1700, 1200, start + 2 * S, 2 * S),
            ],
            gap_hns: None,
            client_duration_hns: None,
            video_expired: false,
        }
    }

    fn other(index: u32, state: SegState) -> PlaylistSegment {
        PlaylistSegment {
            index,
            state,
            init_len: None,
            fragments: vec![],
            gap_hns: None,
            client_duration_hns: None,
            video_expired: false,
        }
    }

    fn uri(i: u32) -> String {
        format!("segments/{i}/media")
    }

    fn input(segments: &[PlaylistSegment], ended: bool) -> PlaylistInput<'_> {
        PlaylistInput {
            segments,
            first_index: 0,
            ended,
            // What a client reports with the final state.
            segment_count: ended.then_some(segments.len() as u32),
            segment_target_hns: 4 * S,
        }
    }

    const HEADER: &str = "#EXTM3U
#EXT-X-VERSION:7
#EXT-X-TARGETDURATION:12
#EXT-X-MEDIA-SEQUENCE:0
#EXT-X-PLAYLIST-TYPE:EVENT
";

    /// A recording with a 40 s hole in its video, made with the recorder's
    /// own segmenter: (init length, fragments) of each segment after the
    /// verifier's checks passed on the real files.
    fn verified_gapped_recording() -> Vec<(u64, Vec<FragmentInfo>)> {
        use segcap_core::journal::{Journal, JOURNAL_FILE_NAME};
        use segcap_core::media::{EncodedSample, TrackKind, VideoTrackConfig};
        use segcap_core::model::{SessionId, SessionMeta, VideoCodec};
        use segcap_core::segmenter::{Segmenter, SegmenterConfig};

        let dir = tempfile::tempdir().unwrap();
        let journal = Journal::open(&dir.path().join(JOURNAL_FILE_NAME)).unwrap();
        let id = SessionId::new();
        let session_dir = dir.path().join("sessions").join(id.to_string());
        let meta = SessionMeta {
            session_id: id,
            started_at: "2026-01-01T00:00:00Z".into(),
            device_name: "t".into(),
            os_version: "t".into(),
            width: 64,
            height: 64,
            fps: 30,
            video_codec: VideoCodec::H264,
            encoder_name: "t".into(),
            hardware_encoder: false,
            audio: false,
            input_events: true,
            segment_target_hns: 4 * S,
        };
        journal.create_session(&meta, &session_dir).unwrap();
        let cfg = SegmenterConfig {
            session_id: id,
            dir: session_dir,
            segment_target: 4 * S,
            video: VideoTrackConfig {
                width: 64,
                height: 64,
                fps: 30,
                sps: vec![0x67, 0x42, 0xc0, 0x1e, 0xda],
                pps: vec![0x68, 0xce, 0x3c, 0x80],
            },
            audio: None,
        };
        let mut seg = Segmenter::new(cfg, journal.clone()).unwrap();
        let frame = S / 30;
        // 6 s of video, 40 s of nothing, 6 s of video.
        for n in (0..180).chain(1380..1560) {
            // One length-prefixed non-IDR slice NAL.
            let mut data = 46u32.to_be_bytes().to_vec();
            data.push(0x41);
            data.resize(50, 1);
            seg.push(EncodedSample {
                track: TrackKind::Video,
                pts: n * frame,
                dts: n * frame,
                duration: frame,
                keyframe: n % 30 == 0,
                data,
            })
            .unwrap();
        }
        seg.finish().unwrap();
        journal
            .segments(id)
            .unwrap()
            .iter()
            .map(|row| {
                let info = row.info.as_ref().unwrap();
                let report = segcap_core::fmp4::probe(&row.path).unwrap();
                let checked = crate::verify::check_report(&report, info)
                    .unwrap_or_else(|f| panic!("segment {}: {f:?}", row.index));
                (checked.init_len, checked.fragment_ranges)
            })
            .collect()
    }

    #[test]
    fn a_recorded_video_gap_verifies_and_plays_across_the_hole() {
        // The recorder's own limit is the server's.
        assert_eq!(
            crate::verify::MAX_FRAGMENT_HNS,
            segcap_core::segmenter::MAX_FRAGMENT_HNS
        );
        let recorded = verified_gapped_recording();
        // 0 to 4 s, 4 to 6 s, then 46 to 50 s and 50 to 52 s.
        assert_eq!(recorded.len(), 4);
        let segs: Vec<PlaylistSegment> = recorded
            .into_iter()
            .enumerate()
            .map(|(i, (init_len, fragments))| PlaylistSegment {
                index: i as u32,
                state: SegState::Verified,
                init_len: Some(init_len),
                fragments,
                gap_hns: None,
                client_duration_hns: None,
                video_expired: false,
            })
            .collect();
        let before = end_of(&segs[1]).unwrap();
        let after = first_start(&segs[2]).unwrap();
        // Frame numbers 180 and 1380 at 30 fps: 6 s and 46 s.
        assert!((before - 180 * (S / 30)).abs() <= 112, "{before}");
        assert!((after - 1380 * (S / 30)).abs() <= 112, "{after}");
        let r = render(&input(&segs, true), uri);
        // Every file is listed, each after the first behind a discontinuity
        // (which is what carries the player over the hole); nothing is
        // reported missing and no entry is longer than the target duration.
        assert_eq!(r.text.matches("#EXT-X-MAP").count(), 4);
        assert_eq!(r.text.matches("#EXT-X-DISCONTINUITY").count(), 3);
        assert!(!r.text.contains("#EXT-X-GAP"), "{}", r.text);
        assert!(r.new_gaps.is_empty());
        assert!(r.text.ends_with("#EXT-X-ENDLIST\n"));
        let mut listed = 0.0;
        for line in r.text.lines() {
            if let Some(d) = line.strip_prefix("#EXTINF:") {
                let d: f64 = d.trim_end_matches(',').parse().unwrap();
                assert!(d > 0.0 && d <= TARGET_DURATION_SECS as f64, "{line}");
                listed += d;
            }
        }
        // 12 s of media: the 40 s hole takes no playback time.
        assert!((listed - 12.0).abs() < 0.01, "{listed}");
    }

    #[test]
    fn golden_finished_with_gap() {
        // 0 covers 0..4 s, 2 starts at 25 s: a 21 s gap for segment 1.
        let segs = vec![
            verified(0, 0),
            other(1, SegState::Lost),
            verified(2, 25 * S),
        ];
        let r = render(&input(&segs, true), uri);
        let expected = format!(
            "{HEADER}\
#EXT-X-MAP:URI=\"segments/0/media\",BYTERANGE=\"700@0\"
#EXTINF:2.000000,
#EXT-X-BYTERANGE:1000@700
segments/0/media
#EXTINF:2.000000,
#EXT-X-BYTERANGE:1200@1700
segments/0/media
#EXT-X-GAP
#EXTINF:10.000000,
gap-000001-0.mp4
#EXT-X-GAP
#EXTINF:10.000000,
gap-000001-1.mp4
#EXT-X-GAP
#EXTINF:1.000000,
gap-000001-2.mp4
#EXT-X-DISCONTINUITY
#EXT-X-MAP:URI=\"segments/2/media\",BYTERANGE=\"700@0\"
#EXTINF:2.000000,
#EXT-X-BYTERANGE:1000@700
segments/2/media
#EXTINF:2.000000,
#EXT-X-BYTERANGE:1200@1700
segments/2/media
#EXT-X-ENDLIST
"
        );
        assert_eq!(r.text, expected);
        assert_eq!(r.new_gaps, vec![(1, 21 * S)]);
    }

    #[test]
    fn leading_gap_declares_the_next_map_first() {
        let segs = vec![other(0, SegState::Lost), other(1, SegState::Uploaded)];
        let r = render(&input(&segs, false), uri);
        assert_eq!(r.text, HEADER, "nothing until segment 1 is verified");
        assert!(r.new_gaps.is_empty());

        let segs = vec![other(0, SegState::Lost), verified(1, 3 * S)];
        let r = render(&input(&segs, false), uri);
        let expected = format!(
            "{HEADER}\
#EXT-X-MAP:URI=\"segments/1/media\",BYTERANGE=\"700@0\"
#EXT-X-GAP
#EXTINF:3.000000,
gap-000000-0.mp4
#EXTINF:2.000000,
#EXT-X-BYTERANGE:1000@700
segments/1/media
#EXTINF:2.000000,
#EXT-X-BYTERANGE:1200@1700
segments/1/media
"
        );
        assert_eq!(r.text, expected);
        assert_eq!(r.new_gaps, vec![(0, 3 * S)]);
    }

    #[test]
    fn consecutive_gaps_share_the_hole_and_keep_stored_values() {
        let mut segs = vec![
            verified(0, 0),
            other(1, SegState::Lost),
            other(2, SegState::Lost),
            verified(3, 10 * S + 1),
        ];
        let r = render(&input(&segs, false), uri);
        // 6 s + 1 HNS between 4 s and 10 s: split evenly, remainder first.
        assert_eq!(r.new_gaps, vec![(1, 3 * S + 1), (2, 3 * S)]);
        assert_eq!(r.text.matches("#EXT-X-DISCONTINUITY").count(), 1);

        // Stored values win over a recomputation.
        segs[1].gap_hns = Some(S);
        segs[2].gap_hns = Some(S);
        let r = render(&input(&segs, false), uri);
        assert!(r.new_gaps.is_empty());
        assert_eq!(r.text.matches("#EXTINF:1.000000,").count(), 2);
    }

    #[test]
    fn trailing_gap_waits_for_the_end_of_the_session() {
        let mut lost = other(1, SegState::Lost);
        lost.client_duration_hns = Some(5 * S);
        let segs = vec![verified(0, 0), lost, other(2, SegState::Lost)];
        let live = render(&input(&segs, false), uri);
        assert!(!live.text.contains("#EXT-X-GAP"));

        let done = render(&input(&segs, true), uri);
        // Client duration for 1, the session's target for 2.
        assert_eq!(done.new_gaps, vec![(1, 5 * S), (2, 4 * S)]);
        assert!(done.text.ends_with("gap-000002-0.mp4\n#EXT-X-ENDLIST\n"));
    }

    #[test]
    fn segment_count_holds_back_the_end() {
        let segs = vec![verified(0, 0)];
        let mut inp = input(&segs, true);
        inp.segment_count = Some(2);
        let r = render(&inp, uri);
        assert!(!r.text.contains("ENDLIST"), "segment 1 has not arrived yet");
        inp.segment_count = Some(1);
        assert!(render(&inp, uri).text.ends_with("#EXT-X-ENDLIST\n"));
    }

    #[test]
    fn stops_at_first_non_final_segment() {
        let segs = vec![
            verified(0, 0),
            other(1, SegState::Failed),
            verified(2, 8 * S),
        ];
        let r = render(&input(&segs, true), uri);
        assert!(r.text.contains("segments/0/media"));
        assert!(!r.text.contains("segments/2/media"));
        assert!(!r.text.contains("ENDLIST"));

        let segs = vec![verified(0, 0), verified(2, 8 * S)];
        let r = render(&input(&segs, false), uri);
        assert!(!r.text.contains("segments/2/media"), "index 1 is missing");
    }

    #[test]
    fn empty_sessions() {
        assert_eq!(render(&input(&[], false), uri).text, HEADER);
        let ended = render(&input(&[], true), uri).text;
        assert_eq!(ended, format!("{HEADER}#EXT-X-ENDLIST\n"));
    }

    #[test]
    fn gap_piece_lengths() {
        let pieces = |d| gap_pieces(d).collect::<Vec<Hns>>();
        assert_eq!(pieces(0), Vec::<Hns>::new());
        assert_eq!(pieces(-5), Vec::<Hns>::new());
        assert_eq!(pieces(Hns::MIN), Vec::<Hns>::new());
        assert_eq!(pieces(GAP_PIECE_HNS), vec![GAP_PIECE_HNS]);
        assert_eq!(pieces(25 * S), vec![10 * S, 10 * S, 5 * S]);
        // Clamped, and lazy: this would otherwise be 9e11 pieces.
        assert_eq!(gap_pieces(Hns::MAX).count(), 360);
        assert_eq!(gap_pieces(Hns::MAX).sum::<Hns>(), MAX_GAP_HNS);
    }

    #[test]
    fn no_endlist_without_segment_count() {
        let mut lost = other(1, SegState::Lost);
        lost.client_duration_hns = Some(5 * S);
        let segs = vec![verified(0, 0), lost];
        let mut inp = input(&segs, true);
        inp.segment_count = None;
        let r = render(&inp, uri);
        assert!(!r.text.contains("ENDLIST"), "{}", r.text);
        // The trailing gap waits too: segment 2 may still be registered.
        assert!(!r.text.contains("#EXT-X-GAP"), "{}", r.text);
        assert!(r.new_gaps.is_empty());
        assert!(r.text.contains("segments/0/media"));

        // An empty ended session is not complete either until it says so.
        let mut inp = input(&[], true);
        inp.segment_count = None;
        assert_eq!(render(&inp, uri).text, HEADER);

        // A count is ignored while the session is still recording.
        let mut inp = input(&segs, false);
        inp.segment_count = Some(2);
        assert!(!render(&inp, uri).text.contains("ENDLIST"));
    }

    /// Renders, checks the output is small and came back quickly, and
    /// returns it.
    fn render_bounded(inp: &PlaylistInput<'_>) -> Rendered {
        let t = std::time::Instant::now();
        let r = render(inp, uri);
        assert!(t.elapsed() < std::time::Duration::from_secs(2));
        assert!(r.text.len() < 1 << 20, "{} bytes", r.text.len());
        for (_, d) in &r.new_gaps {
            assert!((0..=MAX_GAP_HNS).contains(d), "{d}");
        }
        r
    }

    #[test]
    fn huge_lost_duration_is_clamped() {
        // The attack: info with an absurd duration, then a tombstone, then
        // stop. Also with absurd stored values and targets.
        for (client, stored, target) in [
            (Some(Hns::MAX), None, 4 * S),
            (Some(9_000_000_000_000_000_000), None, 4 * S),
            (None, Some(Hns::MAX), 4 * S),
            (None, None, Hns::MAX),
            (Some(Hns::MIN), Some(Hns::MIN), Hns::MIN),
        ] {
            let mut lost = other(1, SegState::Lost);
            lost.client_duration_hns = client;
            lost.gap_hns = stored;
            let segs = vec![verified(0, 0), lost];
            let mut inp = input(&segs, true);
            inp.segment_target_hns = target;
            let r = render_bounded(&inp);
            assert!(r.text.ends_with("#EXT-X-ENDLIST\n"));
            assert!(r.text.matches("#EXT-X-GAP").count() <= 360);
        }
        let mut lost = other(1, SegState::Lost);
        lost.client_duration_hns = Some(Hns::MAX);
        let segs = vec![verified(0, 0), lost];
        let r = render_bounded(&input(&segs, true));
        assert_eq!(r.new_gaps, vec![(1, MAX_GAP_HNS)]);
        assert_eq!(r.text.matches("#EXT-X-GAP").count(), 360);
    }

    /// The lines of `text` that are media segment URIs, with the gap flag
    /// and duration of each.
    fn media_lines(text: &str) -> Vec<(bool, String)> {
        let lines: Vec<&str> = text.lines().collect();
        let mut out = Vec::new();
        let mut gap = false;
        let mut inf = String::new();
        for l in lines {
            if l == "#EXT-X-GAP" {
                gap = true;
            } else if let Some(d) = l.strip_prefix("#EXTINF:") {
                inf = d.to_owned();
            } else if !l.starts_with('#') {
                out.push((gap, std::mem::take(&mut inf)));
                gap = false;
            }
        }
        out
    }

    #[test]
    fn an_expired_file_is_listed_as_gaps_in_place() {
        let segs = vec![verified(0, 0), verified(1, 4 * S), verified(2, 8 * S)];
        let before = render(&input(&segs, false), uri);
        let mut expired = segs.clone();
        expired[1].video_expired = true;
        let after = render(&input(&expired, false), uri);
        assert_eq!(
            after.text,
            "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:12\n\
             #EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-PLAYLIST-TYPE:EVENT\n\
             #EXT-X-MAP:URI=\"segments/0/media\",BYTERANGE=\"700@0\"\n\
             #EXTINF:2.0000000,\n#EXT-X-BYTERANGE:1000@700\nsegments/0/media\n\
             #EXTINF:2.0000000,\n#EXT-X-BYTERANGE:1200@1700\nsegments/0/media\n\
             #EXT-X-DISCONTINUITY\n\
             #EXT-X-GAP\n#EXTINF:2.0000000,\nexpired-000001-0.mp4\n\
             #EXT-X-GAP\n#EXTINF:2.0000000,\nexpired-000001-1.mp4\n\
             #EXT-X-DISCONTINUITY\n\
             #EXT-X-MAP:URI=\"segments/2/media\",BYTERANGE=\"700@0\"\n\
             #EXTINF:2.0000000,\n#EXT-X-BYTERANGE:1000@700\nsegments/2/media\n\
             #EXTINF:2.0000000,\n#EXT-X-BYTERANGE:1200@1700\nsegments/2/media\n"
        );
        // Nothing points at the deleted file any more.
        assert!(!after.text.contains("segments/1/media"));
        // Same segments at the same places, same number of discontinuities.
        let (b, a) = (media_lines(&before.text), media_lines(&after.text));
        assert_eq!(b.len(), a.len());
        for (i, (b, a)) in b.iter().zip(&a).enumerate() {
            assert_eq!(b.1, a.1, "duration of media segment {i}");
            assert_eq!(a.0, (2..4).contains(&i), "gap flag of media segment {i}");
        }
        let discs = |t: &str| t.matches("#EXT-X-DISCONTINUITY").count();
        assert_eq!(discs(&before.text), discs(&after.text));
        assert!(after.new_gaps.is_empty());
    }

    #[test]
    fn expiry_keeps_counts_wherever_it_falls() {
        // Every subset of four files expired, with a lost segment among
        // them and after a leading gap.
        let base = vec![
            other(0, SegState::Lost),
            verified(1, 4 * S),
            verified(2, 8 * S),
            other(3, SegState::Lost),
            verified(4, 20 * S),
            verified(5, 24 * S),
        ];
        let live = render(&input(&base, false), uri);
        let files = [1usize, 2, 4, 5];
        for mask in 1u32..16 {
            let mut segs = base.clone();
            for (bit, &i) in files.iter().enumerate() {
                segs[i].video_expired = mask & (1 << bit) != 0;
            }
            let r = render(&input(&segs, false), uri);
            let (b, a) = (media_lines(&live.text), media_lines(&r.text));
            assert_eq!(b.len(), a.len(), "mask {mask}");
            assert!(
                b.iter().zip(&a).all(|(b, a)| b.1 == a.1),
                "durations, mask {mask}"
            );
            assert_eq!(
                live.text.matches("#EXT-X-DISCONTINUITY").count(),
                r.text.matches("#EXT-X-DISCONTINUITY").count(),
                "mask {mask}"
            );
            // Lost segments keep the gap they were given.
            assert_eq!(live.new_gaps, r.new_gaps, "mask {mask}");
            for (bit, &i) in files.iter().enumerate() {
                let expired = mask & (1 << bit) != 0;
                assert_eq!(
                    r.text.contains(&format!("segments/{i}/media")),
                    !expired,
                    "file {i}, mask {mask}"
                );
            }
            // A map is declared before the first entry that needs one,
            // and never for a deleted file.
            if mask != 15 {
                let first_uri = r.text.lines().position(|l| !l.starts_with('#')).unwrap();
                let first_map = r.text.lines().position(|l| l.starts_with("#EXT-X-MAP"));
                assert!(first_map.is_some_and(|m| m < first_uri), "mask {mask}");
            } else {
                assert!(!r.text.contains("#EXT-X-MAP"));
            }
        }
    }

    /// A verified segment whose fragments start (and end past) i64::MAX.
    fn far(index: u32) -> PlaylistSegment {
        let mut seg = verified(index, 0);
        for f in &mut seg.fragments {
            f.start_hns = Hns::MAX;
        }
        seg
    }

    #[test]
    fn huge_starts_and_holes_are_clamped() {
        // A lost run followed by a segment that starts at the end of time.
        let segs = vec![
            verified(0, 0),
            other(1, SegState::Lost),
            other(2, SegState::Lost),
            verified(3, Hns::MAX - 4 * S),
            other(4, SegState::Lost),
            // Its fragments end past i64::MAX.
            far(5),
            other(6, SegState::Lost),
        ];
        let r = render_bounded(&input(&segs, true));
        // The first hole is cut to an hour and shared, the second is empty,
        // the trailing one is the session target.
        assert_eq!(
            r.new_gaps,
            vec![
                (1, MAX_GAP_HNS / 2),
                (2, MAX_GAP_HNS / 2),
                (4, 0),
                (6, 4 * S)
            ]
        );
        assert!(r.text.ends_with("#EXT-X-ENDLIST\n"));

        // Timeline running backwards from the far future, stored gaps that
        // exceed the hole, a leading gap before a far-future start.
        let mut a = other(0, SegState::Lost);
        a.gap_hns = Some(Hns::MAX);
        let mut b = other(1, SegState::Lost);
        b.gap_hns = Some(Hns::MAX);
        let segs = vec![
            a,
            b,
            other(2, SegState::Lost),
            far(3),
            other(4, SegState::Lost),
            verified(5, 0),
            other(u32::MAX, SegState::Lost),
        ];
        let r = render_bounded(&input(&segs, false));
        assert_eq!(r.new_gaps, vec![(2, 0), (4, 0)]);
        assert!(r.text.contains("segments/5/media"));
    }

    #[test]
    fn index_space_edge_does_not_overflow() {
        let segs = vec![other(u32::MAX, SegState::Lost)];
        let mut inp = input(&segs, true);
        inp.segment_count = Some(u32::MAX);
        assert_eq!(render_bounded(&inp).text, HEADER);
    }

    #[test]
    fn total_gap_time_is_bounded() {
        // Alternating lost and verified segments, each hole over an hour:
        // only MAX_TOTAL_GAP_HNS of gaps is listed, the rest have length 0.
        let n = 200u32;
        let mut segs = Vec::new();
        let mut t = 0;
        for i in 0..n {
            segs.push(other(2 * i, SegState::Lost));
            t += 2 * MAX_GAP_HNS;
            segs.push(verified(2 * i + 1, t));
        }
        let r = render_bounded(&input(&segs, true));
        let total: Hns = r.new_gaps.iter().map(|g| g.1).sum();
        assert_eq!(total, MAX_TOTAL_GAP_HNS);
        assert_eq!(r.new_gaps.len(), n as usize);
        assert_eq!(r.text.matches("#EXT-X-GAP").count(), 24 * 360);
        assert!(r.text.ends_with("#EXT-X-ENDLIST\n"));

        // Stored and re-rendered: identical.
        for (i, d) in &r.new_gaps {
            segs[*i as usize].gap_hns = Some(*d);
        }
        let again = render_bounded(&input(&segs, true));
        assert_eq!(again.text, r.text);
        assert!(again.new_gaps.is_empty());
    }

    #[test]
    fn all_lost_session_renders_in_linear_time() {
        // 100 000 tombstones and no media: every gap used to rescan the
        // rest of the list for a map to borrow.
        let segs: Vec<PlaylistSegment> = (0..100_000).map(|i| other(i, SegState::Lost)).collect();
        let r = render_bounded(&input(&segs, true));
        assert_eq!(r.new_gaps.len(), 100_000);
        assert!(!r.text.contains("#EXT-X-MAP"));
        assert!(r.text.ends_with("#EXT-X-ENDLIST\n"));
    }

    #[test]
    fn a_later_page_starts_at_its_first_index() {
        let segs = vec![
            verified(0, 0),
            verified(1, 4 * S),
            other(2, SegState::Lost),
            verified(3, 12 * S),
        ];
        let whole = render(&input(&segs, true), uri);
        let mut page = input(&segs[1..], true);
        page.first_index = 1;
        page.segment_count = Some(4);
        let r = render(&page, uri);
        assert!(r
            .text
            .starts_with(&format!("{HEADER}#EXT-X-MAP:URI=\"segments/1/media\"")));
        assert!(!r.text.contains("segments/0/media"));
        assert!(r.text.ends_with("#EXT-X-ENDLIST\n"));
        // The page lists exactly what the whole playlist lists from there,
        // with the same gap between 1 and 3.
        let tail = whole.text.split_once("#EXT-X-DISCONTINUITY\n").unwrap().1;
        assert_eq!(r.text.strip_prefix(HEADER).unwrap(), tail);
        assert_eq!(r.new_gaps, vec![(2, 4 * S)]);

        // A first page cut short (as the handler does at its fragment cap)
        // is a prefix of the whole playlist and never ends.
        let mut cut = input(&segs[..1], true);
        cut.segment_count = Some(4);
        let r = render(&cut, uri);
        assert!(whole.text.starts_with(&r.text));
        assert!(!r.text.contains("ENDLIST"));
    }

    // ---- property test: append-only over random histories ----

    /// Server-side segment as the model sees it.
    #[derive(Clone)]
    struct Model {
        seg: PlaylistSegment,
        /// True media timeline of the segment's fragments, if it gets
        /// verified.
        fragments: Vec<FragmentInfo>,
    }

    fn random_fragments(rng: &mut StdRng, start: Hns) -> Vec<FragmentInfo> {
        let n = rng.random_range(1..=4);
        let mut t = start;
        let mut off = 500;
        (0..n)
            .map(|_| {
                let d = rng.random_range(1..=crate::verify::MAX_FRAGMENT_HNS);
                let len = rng.random_range(1..5000);
                let f = frag(off, len, t, d);
                t += d;
                off += len;
                f
            })
            .collect()
    }

    /// Apply one random transition the server allows. Returns false if
    /// nothing could change any more.
    ///
    /// `counted`: the client has reported the session's segment count. That
    /// happens with the final state or, if segments were still being sealed
    /// then, some time after it.
    fn step(rng: &mut StdRng, segs: &mut [Model], ended: &mut bool, counted: &mut bool) -> bool {
        let open: Vec<usize> = (0..segs.len())
            .filter(|&i| !matches!(segs[i].seg.state, SegState::Verified | SegState::Lost))
            .collect();
        if open.is_empty() && *ended && *counted {
            return false;
        }
        if !*ended && (open.is_empty() || rng.random_ratio(1, 20)) {
            *ended = true;
            *counted = rng.random_ratio(1, 2);
            return true;
        }
        if *ended && !*counted && (open.is_empty() || rng.random_ratio(1, 4)) {
            *counted = true;
            return true;
        }
        let i = open[rng.random_range(0..open.len())];
        let s = &mut segs[i].seg;
        // A tombstone may arrive at any time before the bytes do.
        let tombstone = rng.random_ratio(1, 5);
        s.state = match s.state {
            SegState::Pending | SegState::Failed if tombstone => SegState::Lost,
            SegState::Pending => SegState::Uploaded,
            SegState::Failed => SegState::Pending,
            SegState::Uploaded if rng.random_ratio(1, 4) => SegState::Failed,
            SegState::Uploaded => SegState::Verified,
            SegState::Verified | SegState::Lost => unreachable!(),
        };
        if s.state == SegState::Verified {
            s.fragments = segs[i].fragments.clone();
            s.init_len = Some(500);
        }
        true
    }

    #[test]
    fn renderings_only_ever_grow() {
        for seed in 0..400u64 {
            let mut rng = StdRng::seed_from_u64(seed);
            let n = rng.random_range(1..=10u32);
            // Timeline with random holes and occasional overlaps.
            let mut t: Hns = rng.random_range(0..3 * S);
            let mut segs: Vec<Model> = (0..n)
                .map(|i| {
                    let fragments = random_fragments(&mut rng, t);
                    t = fragments.last().map_or(t, |f| f.start_hns + f.duration_hns)
                        + rng.random_range(-S..5 * S);
                    t = t.max(0);
                    let mut seg = other(i, SegState::Pending);
                    if rng.random_ratio(1, 2) {
                        seg.client_duration_hns = Some(rng.random_range(1..60 * S));
                    }
                    Model { seg, fragments }
                })
                .collect();
            // Some segments are tombstoned before they ever start.
            for m in segs.iter_mut() {
                if rng.random_ratio(1, 6) {
                    m.seg.state = SegState::Lost;
                }
            }
            let mut ended = false;
            let mut counted = false;
            let mut prev = String::new();
            let mut steps = 0;
            loop {
                let view: Vec<PlaylistSegment> = segs.iter().map(|m| m.seg.clone()).collect();
                let r = render(
                    &PlaylistInput {
                        segments: &view,
                        first_index: 0,
                        ended,
                        segment_count: counted.then_some(n),
                        segment_target_hns: 4 * S,
                    },
                    uri,
                );
                // The handler stores new gaps; model that.
                for (i, d) in &r.new_gaps {
                    segs[*i as usize].seg.gap_hns = Some(*d);
                }
                let base = prev.strip_suffix("#EXT-X-ENDLIST\n").unwrap_or(&prev);
                assert!(
                    r.text.starts_with(base),
                    "seed {seed} step {steps}: not append-only\n--- before\n{prev}--- after\n{}",
                    r.text
                );
                if prev.ends_with("#EXT-X-ENDLIST\n") {
                    assert_eq!(r.text, prev, "seed {seed}: changed after ENDLIST");
                }
                if !counted {
                    assert!(
                        !r.text.contains("#EXT-X-ENDLIST"),
                        "seed {seed} step {steps}: ended without a segment count"
                    );
                }
                for line in r.text.lines() {
                    if let Some(v) = line.strip_prefix("#EXTINF:") {
                        let secs: f64 = v.trim_end_matches(',').parse().unwrap();
                        assert!(
                            secs.round() as i64 <= TARGET_DURATION_SECS,
                            "seed {seed}: EXTINF {secs} over target"
                        );
                    }
                }
                // Rendering again with the stored gaps is byte-identical.
                let view: Vec<PlaylistSegment> = segs.iter().map(|m| m.seg.clone()).collect();
                let again = render(
                    &PlaylistInput {
                        segments: &view,
                        first_index: 0,
                        ended,
                        segment_count: counted.then_some(n),
                        segment_target_hns: 4 * S,
                    },
                    uri,
                );
                assert_eq!(again.text, r.text, "seed {seed}: not stable");
                assert!(again.new_gaps.is_empty());
                prev = r.text;
                steps += 1;
                if !step(&mut rng, &mut segs, &mut ended, &mut counted) {
                    break;
                }
            }
            assert!(
                prev.ends_with("#EXT-X-ENDLIST\n"),
                "seed {seed}: never ended"
            );
        }
    }
}
