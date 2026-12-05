import { HNS_PER_SEC, type Hns, type SegmentRow, type SegmentState } from "../api/types";

export const hnsToSec = (h: Hns): number => h / HNS_PER_SEC;
export const secToHns = (s: number): Hns => Math.round(s * HNS_PER_SEC);

const pad = (n: number, w = 2) => String(n).padStart(w, "0");

/** SMPTE-style non-drop timecode, HH:MM:SS:FF. */
export function formatTimecode(h: Hns, fps: number): string {
  const safeFps = Math.max(1, Math.round(fps));
  const totalFrames = Math.max(0, Math.floor((h * safeFps) / HNS_PER_SEC));
  const ff = totalFrames % safeFps;
  const totalSec = Math.floor(totalFrames / safeFps);
  const ss = totalSec % 60;
  const mm = Math.floor(totalSec / 60) % 60;
  const hh = Math.floor(totalSec / 3600);
  return `${pad(hh)}:${pad(mm)}:${pad(ss)}:${pad(ff)}`;
}

/** Ruler and list clock: M:SS under an hour, H:MM:SS above. */
export function formatClock(h: Hns): string {
  const total = Math.max(0, Math.floor(h / HNS_PER_SEC));
  const s = total % 60;
  const m = Math.floor(total / 60) % 60;
  const hr = Math.floor(total / 3600);
  return hr > 0 ? `${hr}:${pad(m)}:${pad(s)}` : `${m}:${pad(s)}`;
}

/** Human duration: "1 h 12 min", "4 min 10 s", "38 s". */
export function formatDuration(h: Hns): string {
  const total = Math.max(0, Math.round(h / HNS_PER_SEC));
  const s = total % 60;
  const m = Math.floor(total / 60) % 60;
  const hr = Math.floor(total / 3600);
  if (hr > 0) return `${hr} h ${pad(m)} min`;
  if (m > 0) return `${m} min ${pad(s)} s`;
  return `${s} s`;
}

/* ------------------------------------------------------------------ */
/* Playlist time mapping                                               */
/* ------------------------------------------------------------------ */

/**
 * One entry of the HLS media timeline. `media` is the time in the video
 * element; `session` is the time on the session clock.
 */
export interface MediaRange {
  index: number;
  sessionStart: Hns;
  mediaStart: Hns;
  duration: Hns;
  /** Lost: present in the playlist as #EXT-X-GAP, nothing to show. */
  gap: boolean;
}

export interface MediaMap {
  ranges: MediaRange[];
  /** Session time where the playable prefix ends. */
  playableEnd: Hns;
  /** First segment index that is not in the playlist yet, or null if all are. */
  firstPending: number | null;
}

const FINAL: ReadonlySet<SegmentState> = new Set(["verified", "lost"]);

/**
 * Sorts by index and gives lost segments their time span. A lost segment is
 * a tombstone; its span is the gap between its neighbours (docs/api.md). A
 * trailing lost segment with no successor keeps its own span if it has one,
 * otherwise it starts where the previous segment ended and has zero length.
 */
export function normalizeSegments(segments: readonly SegmentRow[]): SegmentRow[] {
  const sorted = [...segments].sort((a, b) => a.index - b.index);
  return sorted.map((seg, i) => {
    if (seg.state !== "lost") return seg;
    const prev = sorted[i - 1];
    const next = sorted.slice(i + 1).find((s) => s.state !== "lost");
    const start = prev ? prev.start_hns + prev.duration_hns : seg.start_hns;
    if (next) return { ...seg, start_hns: start, duration_hns: Math.max(0, next.start_hns - start) };
    if (seg.duration_hns > 0) return seg;
    return { ...seg, start_hns: start, duration_hns: 0 };
  });
}

/**
 * The server publishes an EVENT playlist, which is append-only. So the
 * playlist covers the longest prefix of segments (in index order) whose state
 * is final: verified segments as media, lost ones as #EXT-X-GAP. A segment
 * that is pending, uploaded or failed stops the prefix even if later ones are
 * verified. Pass normalized segments (see `normalizeSegments`).
 */
export function buildMediaMap(segments: readonly SegmentRow[]): MediaMap {
  const sorted = [...segments].sort((a, b) => a.index - b.index);
  const ranges: MediaRange[] = [];
  let media = 0;
  let firstPending: number | null = null;
  let expected = sorted.length ? sorted[0].index : 0;
  for (const seg of sorted) {
    if (seg.index !== expected || !FINAL.has(seg.state)) {
      firstPending = seg.index !== expected ? expected : seg.index;
      break;
    }
    ranges.push({
      index: seg.index,
      sessionStart: seg.start_hns,
      mediaStart: media,
      duration: seg.duration_hns,
      gap: seg.state === "lost",
    });
    media += seg.duration_hns;
    expected = seg.index + 1;
  }
  const last = ranges[ranges.length - 1];
  return {
    ranges,
    playableEnd: last ? last.sessionStart + last.duration : 0,
    firstPending,
  };
}

function findRange(ranges: readonly MediaRange[], t: Hns, key: "mediaStart" | "sessionStart"): MediaRange | null {
  let lo = 0;
  let hi = ranges.length - 1;
  let found: MediaRange | null = null;
  while (lo <= hi) {
    const mid = (lo + hi) >> 1;
    if (ranges[mid][key] <= t) {
      found = ranges[mid];
      lo = mid + 1;
    } else {
      hi = mid - 1;
    }
  }
  return found;
}

/** Video element time to session time. Clamps into the mapped range. */
export function mediaToSession(map: MediaMap, mediaHns: Hns): Hns {
  if (!map.ranges.length) return 0;
  const r = findRange(map.ranges, mediaHns, "mediaStart") ?? map.ranges[0];
  const offset = Math.min(Math.max(mediaHns - r.mediaStart, 0), r.duration);
  return r.sessionStart + offset;
}

/**
 * Session time to video element time, or null when that moment is not in
 * the playlist yet (not final) or before the first segment.
 */
export function sessionToMedia(map: MediaMap, sessionHns: Hns): Hns | null {
  const r = findRange(map.ranges, sessionHns, "sessionStart");
  if (!r || sessionHns > r.sessionStart + r.duration) return null;
  return r.mediaStart + (sessionHns - r.sessionStart);
}

/** Segment that contains a session time, by binary search on start_hns. */
export function segmentAt(segments: readonly SegmentRow[], t: Hns): SegmentRow | null {
  let lo = 0;
  let hi = segments.length - 1;
  let found: SegmentRow | null = null;
  while (lo <= hi) {
    const mid = (lo + hi) >> 1;
    if (segments[mid].start_hns <= t) {
      found = segments[mid];
      lo = mid + 1;
    } else {
      hi = mid - 1;
    }
  }
  if (found && t < found.start_hns + found.duration_hns) return found;
  return null;
}
