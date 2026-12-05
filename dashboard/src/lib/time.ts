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
  /**
   * Present in the playlist as #EXT-X-GAP, nothing to show: a lost
   * segment, or a verified one whose video retention deleted.
   */
  gap: boolean;
  /** The gap is a verified segment whose video retention deleted. */
  expired?: true;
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
 * Sorts by index and gives lost segments their time span. A lost segment is a
 * tombstone without timing (docs/api.md): its span runs from the end of the
 * nearest earlier non-lost segment (0 if there is none) to the start of the
 * nearest later one. A run of several lost segments shares that gap evenly.
 * Lost segments with no later neighbour get `segmentTarget` each.
 */
export function normalizeSegments(segments: readonly SegmentRow[], segmentTarget: Hns): SegmentRow[] {
  const sorted = [...segments].sort((a, b) => a.index - b.index);
  const out: SegmentRow[] = [];
  let prevEnd = 0;
  let i = 0;
  while (i < sorted.length) {
    const seg = sorted[i];
    if (seg.state !== "lost") {
      out.push(seg);
      prevEnd = seg.start_hns + seg.duration_hns;
      i++;
      continue;
    }
    let j = i;
    while (j < sorted.length && sorted[j].state === "lost") j++;
    const run = sorted.slice(i, j);
    const next = sorted[j];
    const each = next ? Math.max(0, next.start_hns - prevEnd) / run.length : segmentTarget;
    run.forEach((r, k) => {
      const start = Math.round(prevEnd + k * each);
      const end = Math.round(prevEnd + (k + 1) * each);
      out.push({ ...r, start_hns: start, duration_hns: end - start });
    });
    prevEnd = Math.round(prevEnd + run.length * each);
    i = j;
  }
  return out;
}

/**
 * The server publishes an EVENT playlist, which is append-only. So the
 * playlist covers the longest prefix of segments (in index order) whose state
 * is final: verified segments as media, lost ones and verified ones whose
 * video retention deleted as #EXT-X-GAP (an expired segment keeps its place
 * and its length). A segment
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
    const expired = seg.state === "verified" && typeof seg.video_expired_at === "string";
    ranges.push({
      index: seg.index,
      sessionStart: seg.start_hns,
      mediaStart: media,
      duration: seg.duration_hns,
      gap: seg.state === "lost" || expired,
      ...(expired ? { expired: true as const } : {}),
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

export type SeekResult =
  | { kind: "ok"; t: Hns }
  /** Inside a lost segment; `t` is the start of the next playable range, if any. */
  | { kind: "lost"; index: number; t: Hns | null }
  /** Inside a segment whose video retention deleted; `t` as for `lost`. */
  | { kind: "expired"; index: number; t: Hns | null }
  /** Between segments where nothing was recorded (e.g. after a crash cut a segment short). */
  | { kind: "hole"; t: Hns | null }
  /** After the playable prefix: the playlist does not reach this time yet. */
  | { kind: "pending"; index: number | null };

/** Decides where a seek to session time `t` can land. */
export function resolveSeek(map: MediaMap, t: Hns): SeekResult {
  const next = (after: Hns) => map.ranges.find((r) => !r.gap && r.sessionStart >= after)?.sessionStart ?? null;
  if (t >= map.playableEnd) return { kind: "pending", index: map.firstPending };
  const r = findRange(map.ranges, t, "sessionStart");
  if (!r || t >= r.sessionStart + r.duration) return { kind: "hole", t: next(t) };
  if (r.gap) return { kind: r.expired ? "expired" : "lost", index: r.index, t: next(r.sessionStart + r.duration) };
  return { kind: "ok", t };
}

/**
 * Length of a live session: what the wall clock says has been recorded, but
 * at least the known segments and at most two segment targets past them (a
 * session stuck in "recording" must not grow forever). Without a usable
 * start time only the known segments count.
 */
export function liveElapsed(startedAt: string, nowMs: number, known: Hns, segmentTarget: Hns): Hns {
  const started = Date.parse(startedAt);
  if (!Number.isFinite(started)) return known;
  const wall = (nowMs - started) * 10_000;
  return Math.max(known, Math.min(wall, known + 2 * segmentTarget));
}
