//! HLS media playlist over a session's segments.
//!
//! Decisions (see also `docs/api.md`):
//! - Each segment file is a self-contained fMP4 with its own init section,
//!   addressed with `#EXT-X-MAP:URI=..,BYTERANGE="<init_len>@0"`, and each
//!   moof+mdat pair is one HLS media segment via `#EXT-X-BYTERANGE`.
//! - `#EXT-X-DISCONTINUITY` precedes every segment file after the first.
//!   Every file restarts its init section, and an encoder fallback or crash
//!   recovery can change codec parameters or break timestamp continuity at
//!   any file boundary. Marking every boundary is always correct; the cost
//!   is a decoder reset per file (every few minutes), which hls.js, Safari
//!   and ExoPlayer handle without a visible glitch.
//! - An EVENT playlist is append-only, so only the contiguous prefix of
//!   final segments (`verified` or `lost`) is listed.
//! - A lost segment becomes `#EXT-X-GAP` entries. A run of consecutive
//!   lost segments shares the hole between its nearest non-lost neighbours
//!   (previous end, or 0, to next start), split evenly. If no later
//!   neighbour's start is known yet, the listing stops before the gap while
//!   recording, so a gap never changes length once published; after the
//!   session ends, the session's segment target length is used instead.
//!   Long gaps are split into pieces no longer than the longest fragment so
//!   they do not inflate `#EXT-X-TARGETDURATION`.
//! - `#EXT-X-TARGETDURATION` is the ceiling of the longest `#EXTINF`.

use segcap_core::fmp4::FragmentInfo;
use segcap_core::model::{Hns, SegmentIndex, HNS_PER_SEC};
use std::fmt::Write;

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
    /// From the client's `SegmentInfo`, when known.
    pub start_hns: Option<Hns>,
    pub duration_hns: Option<Hns>,
    /// Verified segments only.
    pub init_len: Option<u64>,
    pub fragments: Vec<FragmentInfo>,
}

pub struct PlaylistInput<'a> {
    pub segments: &'a [PlaylistSegment],
    /// Session is `stopped` or `interrupted`.
    pub session_ended: bool,
    pub segment_target_hns: Hns,
}

/// Used for gap pieces and the target duration when no fragment exists yet.
const DEFAULT_FRAGMENT_HNS: Hns = 2 * HNS_PER_SEC;

enum Entry<'a> {
    Media {
        seg: &'a PlaylistSegment,
        init_len: u64,
    },
    Gap {
        index: SegmentIndex,
        duration: Hns,
    },
}

/// Render the playlist. `url_for(index)` returns the (presigned) URL of a
/// segment file; it is called once per listed verified segment.
pub fn render(
    input: &PlaylistInput<'_>,
    mut url_for: impl FnMut(SegmentIndex) -> String,
) -> String {
    let mut segs: Vec<&PlaylistSegment> = input.segments.iter().collect();
    segs.sort_by_key(|s| s.index);

    let mut entries = Vec::new();
    let mut prev_end: Hns = 0;
    let mut complete = true;
    let contiguous = |pos: usize| segs.get(pos).copied().filter(|s| s.index as usize == pos);
    let start_of = |s: &PlaylistSegment| s.fragments.first().map(|f| f.start_hns).or(s.start_hns);
    let mut pos = 0;
    'walk: while pos < segs.len() {
        let Some(seg) = contiguous(pos) else {
            complete = false; // a missing index is not final
            break;
        };
        match seg.state {
            SegState::Verified => {
                let (Some(init_len), false) = (seg.init_len, seg.fragments.is_empty()) else {
                    complete = false;
                    break;
                };
                let start = start_of(seg).unwrap_or(prev_end);
                let dur: Hns = seg.fragments.iter().map(|f| f.duration_hns).sum();
                prev_end = start + dur;
                entries.push(Entry::Media { seg, init_len });
                pos += 1;
            }
            SegState::Lost => {
                // A run of consecutive tombstones shares the hole between
                // its nearest non-lost neighbours, split evenly.
                let mut run_end = pos;
                while contiguous(run_end + 1).is_some_and(|s| s.state == SegState::Lost) {
                    run_end += 1;
                }
                let run = (run_end - pos + 1) as Hns;
                let next_start = contiguous(run_end + 1).and_then(start_of);
                let durations: Vec<Hns> = match next_start {
                    Some(next) if next > prev_end => {
                        let total = next - prev_end;
                        (0..run)
                            .map(|i| total / run + Hns::from(i < total % run))
                            .collect()
                    }
                    _ if input.session_ended => {
                        vec![input.segment_target_hns.max(1); run as usize]
                    }
                    // While recording, wait for the later neighbour so a
                    // published gap never changes length.
                    _ => {
                        complete = false;
                        break 'walk;
                    }
                };
                for (i, d) in durations.into_iter().enumerate() {
                    prev_end += d;
                    entries.push(Entry::Gap {
                        index: segs[pos + i].index,
                        duration: d,
                    });
                }
                pos = run_end + 1;
            }
            SegState::Pending | SegState::Uploaded | SegState::Failed => {
                complete = false;
                break;
            }
        }
    }

    let max_fragment = entries
        .iter()
        .filter_map(|e| match e {
            Entry::Media { seg, .. } => seg.fragments.iter().map(|f| f.duration_hns).max(),
            Entry::Gap { .. } => None,
        })
        .max()
        .unwrap_or(DEFAULT_FRAGMENT_HNS);

    // Build the body first so the target duration covers every EXTINF.
    let mut body = String::new();
    let mut longest: Hns = 0;
    for (i, e) in entries.iter().enumerate() {
        if i > 0 {
            body.push_str("#EXT-X-DISCONTINUITY\n");
        }
        match e {
            Entry::Media { seg, init_len } => {
                let url = url_for(seg.index);
                let _ = writeln!(body, "#EXT-X-MAP:URI=\"{url}\",BYTERANGE=\"{init_len}@0\"");
                for f in &seg.fragments {
                    longest = longest.max(f.duration_hns);
                    let _ = writeln!(body, "#EXTINF:{},", secs(f.duration_hns));
                    let _ = writeln!(body, "#EXT-X-BYTERANGE:{}@{}", f.len, f.offset);
                    let _ = writeln!(body, "{url}");
                }
            }
            Entry::Gap { index, duration } => {
                let pieces = (duration + max_fragment - 1) / max_fragment;
                let mut left = *duration;
                for p in 0..pieces {
                    let d = left / (pieces - p);
                    left -= d;
                    longest = longest.max(d);
                    body.push_str("#EXT-X-GAP\n");
                    let _ = writeln!(body, "#EXTINF:{},", secs(d));
                    let _ = writeln!(body, "gap-{index:06}-{p}.mp4");
                }
            }
        }
    }

    let target = if longest > 0 { longest } else { max_fragment };
    let target_secs = (target + HNS_PER_SEC - 1) / HNS_PER_SEC;
    let mut out = String::with_capacity(body.len() + 256);
    out.push_str("#EXTM3U\n#EXT-X-VERSION:7\n");
    let _ = writeln!(out, "#EXT-X-TARGETDURATION:{}", target_secs.max(1));
    out.push_str("#EXT-X-MEDIA-SEQUENCE:0\n");
    out.push_str("#EXT-X-PLAYLIST-TYPE:EVENT\n");
    out.push_str("#EXT-X-INDEPENDENT-SEGMENTS\n");
    out.push_str(&body);
    if input.session_ended && complete {
        out.push_str("#EXT-X-ENDLIST\n");
    }
    out
}

fn secs(hns: Hns) -> String {
    format!("{}.{:06}", hns / HNS_PER_SEC, (hns % HNS_PER_SEC) / 10)
}

#[cfg(test)]
mod tests {
    use super::*;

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
            start_hns: Some(start),
            duration_hns: Some(40_000_000),
            init_len: Some(700),
            fragments: vec![
                frag(700, 1000, start, 20_000_000),
                frag(1700, 1200, start + 20_000_000, 20_000_000),
            ],
        }
    }

    fn other(index: u32, state: SegState, start: Option<Hns>) -> PlaylistSegment {
        PlaylistSegment {
            index,
            state,
            start_hns: start,
            duration_hns: start.map(|_| 40_000_000),
            init_len: None,
            fragments: vec![],
        }
    }

    fn url(i: u32) -> String {
        format!("https://s3.test/seg_{i:06}.mp4?sig=x&exp=1")
    }

    #[test]
    fn golden_finished_with_gap() {
        let segs = vec![
            verified(0, 0),
            PlaylistSegment {
                duration_hns: None,
                ..other(1, SegState::Lost, None)
            },
            verified(2, 100_000_000),
        ];
        let out = render(
            &PlaylistInput {
                segments: &segs,
                session_ended: true,
                segment_target_hns: 40_000_000,
            },
            url,
        );
        let expected = "\
#EXTM3U
#EXT-X-VERSION:7
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:0
#EXT-X-PLAYLIST-TYPE:EVENT
#EXT-X-INDEPENDENT-SEGMENTS
#EXT-X-MAP:URI=\"https://s3.test/seg_000000.mp4?sig=x&exp=1\",BYTERANGE=\"700@0\"
#EXTINF:2.000000,
#EXT-X-BYTERANGE:1000@700
https://s3.test/seg_000000.mp4?sig=x&exp=1
#EXTINF:2.000000,
#EXT-X-BYTERANGE:1200@1700
https://s3.test/seg_000000.mp4?sig=x&exp=1
#EXT-X-DISCONTINUITY
#EXT-X-GAP
#EXTINF:2.000000,
gap-000001-0.mp4
#EXT-X-GAP
#EXTINF:2.000000,
gap-000001-1.mp4
#EXT-X-GAP
#EXTINF:2.000000,
gap-000001-2.mp4
#EXT-X-DISCONTINUITY
#EXT-X-MAP:URI=\"https://s3.test/seg_000002.mp4?sig=x&exp=1\",BYTERANGE=\"700@0\"
#EXTINF:2.000000,
#EXT-X-BYTERANGE:1000@700
https://s3.test/seg_000002.mp4?sig=x&exp=1
#EXTINF:2.000000,
#EXT-X-BYTERANGE:1200@1700
https://s3.test/seg_000002.mp4?sig=x&exp=1
#EXT-X-ENDLIST
";
        assert_eq!(out, expected);
    }

    #[test]
    fn consecutive_gaps_split_the_hole() {
        let lost = |i| PlaylistSegment {
            duration_hns: None,
            ..other(i, SegState::Lost, None)
        };
        // Segment 0 ends at 4 s, segment 3 starts at 10 s: 6 s for two gaps.
        let segs = vec![verified(0, 0), lost(1), lost(2), verified(3, 100_000_000)];
        let out = render(
            &PlaylistInput {
                segments: &segs,
                session_ended: false,
                segment_target_hns: 40_000_000,
            },
            url,
        );
        // 3 s each, split into 1.5 s pieces (longest fragment is 2 s).
        assert_eq!(out.matches("#EXTINF:1.500000,").count(), 4, "{out}");
        assert!(out.contains("gap-000002-1.mp4"));
        assert!(out.contains("seg_000003"));
        assert_eq!(out.matches("#EXT-X-DISCONTINUITY").count(), 3);

        // A leading gap starts at 0.
        let segs = vec![lost(0), verified(1, 30_000_000)];
        let out = render(
            &PlaylistInput {
                segments: &segs,
                session_ended: false,
                segment_target_hns: 40_000_000,
            },
            url,
        );
        assert_eq!(out.matches("#EXTINF:1.500000,").count(), 2, "{out}");
    }

    #[test]
    fn stops_at_first_non_final_segment() {
        let segs = vec![
            verified(0, 0),
            other(1, SegState::Uploaded, Some(40_000_000)),
            verified(2, 80_000_000),
        ];
        let out = render(
            &PlaylistInput {
                segments: &segs,
                session_ended: true,
                segment_target_hns: 40_000_000,
            },
            url,
        );
        assert!(out.contains("seg_000000"));
        assert!(!out.contains("seg_000002"));
        assert!(!out.contains("#EXT-X-ENDLIST"));
        assert!(!out.contains("#EXT-X-DISCONTINUITY"));
    }

    #[test]
    fn missing_index_blocks_listing() {
        let segs = vec![verified(0, 0), verified(2, 80_000_000)];
        let out = render(
            &PlaylistInput {
                segments: &segs,
                session_ended: true,
                segment_target_hns: 40_000_000,
            },
            url,
        );
        assert!(!out.contains("seg_000002"));
        assert!(!out.contains("ENDLIST"));
    }

    #[test]
    fn trailing_gap_waits_while_recording() {
        let segs = vec![verified(0, 0), other(1, SegState::Lost, None)];
        let mk = |ended| {
            render(
                &PlaylistInput {
                    segments: &segs,
                    session_ended: ended,
                    segment_target_hns: 30_000_000,
                },
                url,
            )
        };
        let live = mk(false);
        assert!(!live.contains("#EXT-X-GAP"));
        let done = mk(true);
        assert_eq!(done.matches("#EXT-X-GAP").count(), 2);
        assert!(done.contains("#EXTINF:1.500000,"));
        assert!(done.ends_with("#EXT-X-ENDLIST\n"));
    }

    #[test]
    fn empty_and_failed() {
        let out = render(
            &PlaylistInput {
                segments: &[],
                session_ended: false,
                segment_target_hns: 1,
            },
            url,
        );
        assert!(out.contains("#EXT-X-TARGETDURATION:2\n"));
        assert!(!out.contains("ENDLIST"));
        // Ended with nothing uploaded: an empty, finished playlist.
        let out = render(
            &PlaylistInput {
                segments: &[],
                session_ended: true,
                segment_target_hns: 1,
            },
            url,
        );
        assert!(out.ends_with("#EXT-X-ENDLIST\n"));
        let segs = [other(0, SegState::Failed, Some(0))];
        let out = render(
            &PlaylistInput {
                segments: &segs,
                session_ended: true,
                segment_target_hns: 1,
            },
            url,
        );
        assert!(!out.contains("ENDLIST"));
    }

    #[test]
    fn target_duration_rounds_up() {
        let mut s = verified(0, 0);
        s.fragments[1].duration_hns = 20_000_001;
        let out = render(
            &PlaylistInput {
                segments: &[s],
                session_ended: false,
                segment_target_hns: 1,
            },
            url,
        );
        assert!(out.contains("#EXT-X-TARGETDURATION:3\n"));
        assert!(out.contains("#EXTINF:2.000000,"));
    }
}
