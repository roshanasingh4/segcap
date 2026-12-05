//! HLS media playlist over a session's segments.
//!
//! The playlist is `#EXT-X-PLAYLIST-TYPE:EVENT`, so players may assume it
//! only ever grows. [`render`] guarantees that: for any sequence of segment
//! state changes the server allows, every later rendering starts with the
//! earlier one (ignoring `#EXT-X-ENDLIST`, which is only ever added). The
//! property test at the bottom checks this over random histories.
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

use segcap_core::fmp4::FragmentInfo;
use segcap_core::model::{Hns, SegmentIndex, HNS_PER_SEC};
use std::collections::BTreeMap;
use std::fmt::Write;

/// Constant `#EXT-X-TARGETDURATION`. See [`crate::verify::MAX_FRAGMENT_HNS`].
pub const TARGET_DURATION_SECS: i64 = 12;

/// Gaps are listed in pieces of this length plus a shorter remainder.
pub const GAP_PIECE_HNS: Hns = 10 * HNS_PER_SEC;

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
}

pub struct PlaylistInput<'a> {
    pub segments: &'a [PlaylistSegment],
    /// Session is `stopped` or `interrupted`.
    pub ended: bool,
    /// Segments the session produced, as reported with its final state.
    /// Without it, an ended session is taken to have exactly the segments
    /// the server knows about.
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
    Gap { index: SegmentIndex, duration: Hns },
}

fn first_start(s: &PlaylistSegment) -> Option<Hns> {
    s.fragments.first().map(|f| f.start_hns)
}

fn end_of(s: &PlaylistSegment) -> Option<Hns> {
    s.fragments.last().map(|f| f.start_hns + f.duration_hns)
}

fn is_listable(s: &PlaylistSegment) -> bool {
    s.state == SegState::Verified && s.init_len.is_some() && !s.fragments.is_empty()
}

/// Render the playlist. `media_uri(index)` is the URI of a segment file;
/// it must not change between calls for the same index.
pub fn render(input: &PlaylistInput<'_>, media_uri: impl Fn(SegmentIndex) -> String) -> Rendered {
    let by_index: BTreeMap<SegmentIndex, &PlaylistSegment> =
        input.segments.iter().map(|s| (s.index, s)).collect();
    let final_count: Option<u32> = input.ended.then(|| {
        input.segment_count.unwrap_or_else(|| {
            by_index
                .keys()
                .next_back()
                .map_or(0, |&i| i.saturating_add(1))
        })
    });

    let mut entries: Vec<Entry<'_>> = Vec::new();
    let mut new_gaps = Vec::new();
    let mut prev_end: Hns = 0;
    let mut complete = false;
    let mut pos: SegmentIndex = 0;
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
                entries.push(Entry::Media(seg));
                prev_end = end_of(seg).unwrap_or(prev_end);
                pos += 1;
            }
            SegState::Lost => {
                let mut run = vec![seg];
                while let Some(&s) = by_index
                    .get(&(pos + run.len() as u32))
                    .filter(|s| s.state == SegState::Lost)
                {
                    run.push(s);
                }
                let after = pos + run.len() as u32;
                let next = by_index.get(&after).copied().filter(|s| is_listable(s));
                let durations = if let Some(next) = next {
                    // The hole between our neighbours, shared by the run.
                    let hole = first_start(next).unwrap_or(prev_end) - prev_end;
                    share_hole(&run, hole.max(0))
                } else if final_count == Some(after) {
                    run.iter()
                        .map(|s| {
                            s.gap_hns.unwrap_or_else(|| {
                                s.client_duration_hns
                                    .filter(|d| *d > 0)
                                    .unwrap_or(input.segment_target_hns)
                                    .max(0)
                            })
                        })
                        .collect()
                } else {
                    break; // wait for the neighbour, so the gap is final
                };
                for (s, &d) in run.iter().zip(&durations) {
                    if s.gap_hns.is_none() {
                        new_gaps.push((s.index, d));
                    }
                    entries.push(Entry::Gap {
                        index: s.index,
                        duration: d,
                    });
                    prev_end += d;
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

    // The file whose map is in effect, if any.
    let mut map_of: Option<SegmentIndex> = None;
    for (i, e) in entries.iter().enumerate() {
        match e {
            Entry::Media(seg) => {
                let uri = media_uri(seg.index);
                if map_of != Some(seg.index) {
                    if map_of.is_some() {
                        out.push_str("#EXT-X-DISCONTINUITY\n");
                    }
                    write_map(&mut out, &uri, seg);
                    map_of = Some(seg.index);
                }
                for f in &seg.fragments {
                    let _ = writeln!(out, "#EXTINF:{},", secs(f.duration_hns));
                    let _ = writeln!(out, "#EXT-X-BYTERANGE:{}@{}", f.len, f.offset);
                    let _ = writeln!(out, "{uri}");
                }
            }
            Entry::Gap { index, duration } => {
                if map_of.is_none() {
                    // A leading gap borrows the map of the first file
                    // after it; it is only rendered once that file exists.
                    if let Some(Entry::Media(next)) =
                        entries[i..].iter().find(|e| matches!(e, Entry::Media(_)))
                    {
                        write_map(&mut out, &media_uri(next.index), next);
                        map_of = Some(next.index);
                    }
                }
                for (p, d) in gap_pieces(*duration).into_iter().enumerate() {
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
    let stored: Hns = run.iter().filter_map(|s| s.gap_hns).sum();
    let open = run.iter().filter(|s| s.gap_hns.is_none()).count() as Hns;
    let rest = (hole - stored).max(0);
    let mut k = 0;
    run.iter()
        .map(|s| {
            s.gap_hns.unwrap_or_else(|| {
                let d = rest / open + Hns::from(k < rest % open);
                k += 1;
                d
            })
        })
        .collect()
}

/// [`GAP_PIECE_HNS`] pieces, then the remainder. Empty for zero.
pub fn gap_pieces(duration: Hns) -> Vec<Hns> {
    let mut v = vec![GAP_PIECE_HNS; (duration.max(0) / GAP_PIECE_HNS) as usize];
    let rem = duration.max(0) % GAP_PIECE_HNS;
    if rem > 0 {
        v.push(rem);
    }
    v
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
        }
    }

    fn uri(i: u32) -> String {
        format!("segments/{i}/media")
    }

    fn input(segments: &[PlaylistSegment], ended: bool) -> PlaylistInput<'_> {
        PlaylistInput {
            segments,
            ended,
            segment_count: None,
            segment_target_hns: 4 * S,
        }
    }

    const HEADER: &str = "#EXTM3U
#EXT-X-VERSION:7
#EXT-X-TARGETDURATION:12
#EXT-X-MEDIA-SEQUENCE:0
#EXT-X-PLAYLIST-TYPE:EVENT
";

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
        assert_eq!(gap_pieces(0), Vec::<Hns>::new());
        assert_eq!(gap_pieces(GAP_PIECE_HNS), vec![GAP_PIECE_HNS]);
        assert_eq!(gap_pieces(25 * S), vec![10 * S, 10 * S, 5 * S]);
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
    fn step(rng: &mut StdRng, segs: &mut [Model], ended: &mut bool) -> bool {
        let open: Vec<usize> = (0..segs.len())
            .filter(|&i| !matches!(segs[i].seg.state, SegState::Verified | SegState::Lost))
            .collect();
        if open.is_empty() && *ended {
            return false;
        }
        if !*ended && (open.is_empty() || rng.random_ratio(1, 20)) {
            *ended = true;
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
            let mut prev = String::new();
            let mut steps = 0;
            loop {
                let view: Vec<PlaylistSegment> = segs.iter().map(|m| m.seg.clone()).collect();
                let r = render(
                    &PlaylistInput {
                        segments: &view,
                        ended,
                        segment_count: ended.then_some(n),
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
                        ended,
                        segment_count: ended.then_some(n),
                        segment_target_hns: 4 * S,
                    },
                    uri,
                );
                assert_eq!(again.text, r.text, "seed {seed}: not stable");
                assert!(again.new_gaps.is_empty());
                prev = r.text;
                steps += 1;
                if !step(&mut rng, &mut segs, &mut ended) {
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
