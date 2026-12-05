import type { ClientEvent, Hns, SegmentCounts, SegmentRow, SegmentState, SessionState } from "../api/types";

export type CellTone = "cobalt" | "ink" | "faint" | "none";

/** How a segment cell is drawn. Every state differs in shape, not only color. */
export interface CellStyle {
  label: string;
  tone: CellTone;
  /** 0..1 portion of the cell height that is filled, from the bottom. */
  fill: number;
  outline: boolean;
  hatch: boolean;
  crossed: boolean;
}

export const CELL_STYLES: Record<SegmentState, CellStyle> = {
  verified: { label: "Verified", tone: "cobalt", fill: 1, outline: false, hatch: false, crossed: false },
  uploaded: { label: "Uploaded, verifying", tone: "cobalt", fill: 0.7, outline: true, hatch: false, crossed: false },
  pending: { label: "Uploading", tone: "cobalt", fill: 0.3, outline: true, hatch: false, crossed: false },
  failed: { label: "Failed verification, re-uploading", tone: "ink", fill: 0, outline: true, hatch: false, crossed: true },
  lost: { label: "Lost", tone: "none", fill: 0, outline: false, hatch: true, crossed: false },
  // A state this build does not recognise: an empty, faint outline that
  // claims nothing about upload or verification.
  unknown: { label: "Unknown", tone: "faint", fill: 0, outline: true, hatch: false, crossed: false },
};

/**
 * A verified segment whose video retention deleted. Not a state of its
 * own on the server (the row stays `verified`), but nothing can be played
 * there, so it is drawn differently: the cobalt outline of a cell that
 * was verified, around the hatch of time that cannot be shown.
 */
export const EXPIRED_STYLE: CellStyle = { label: "Verified, video deleted by retention", tone: "cobalt", fill: 0, outline: true, hatch: true, crossed: false };

/** Whether retention deleted this segment's video. */
export function videoExpired(seg: Pick<SegmentRow, "state" | "video_expired_at">): boolean {
  return seg.state === "verified" && typeof seg.video_expired_at === "string";
}

/** How to draw one segment. */
export function cellStyle(seg: Pick<SegmentRow, "state" | "video_expired_at">): CellStyle {
  return videoExpired(seg) ? EXPIRED_STYLE : CELL_STYLES[seg.state];
}

export const RECOVERED_LABEL = "Recovered after crash";

/** Full label for one segment, e.g. "Verified, recovered after crash". */
export function segmentLabel(seg: Pick<SegmentRow, "state" | "recovered" | "video_expired_at">): string {
  const base = cellStyle(seg).label;
  return seg.recovered ? `${base}, recovered after crash` : base;
}

/**
 * Per-state counts in the server's `segment_counts` shape, plus
 * unknown-state and recovered segments, and how many of the verified
 * ones have no video any more (they still count as verified).
 */
export function countSegments(segments: readonly SegmentRow[]): SegmentCounts & { unknown: number; recovered: number; expired: number } {
  const c = { total: 0, pending: 0, uploaded: 0, verified: 0, failed: 0, lost: 0, unknown: 0, recovered: 0, expired: 0 };
  for (const s of segments) {
    c.total++;
    c[s.state]++;
    if (s.recovered) c.recovered++;
    if (videoExpired(s)) c.expired++;
  }
  return c;
}

/**
 * What a segment's `events_status` means, in words. null for `ok` and for
 * segments that carry no status (not verified yet, lost, an older server).
 */
export function eventsStatusLabel(status: string | null | undefined): string | null {
  if (!status || status === "ok") return null;
  if (status === "missing") return "No input events";
  if (status === "paused") return "Input logging paused";
  if (status === "count_mismatch") return "Input events changed after recording";
  const n = /^(dropped|invalid):(\d+)$/.exec(status);
  if (n) return n[1] === "dropped" ? "Input events dropped by the recorder" : "Unreadable input event lines";
  return `Input events: ${status}`;
}

/**
 * Segments whose input events are not simply there, grouped by what is
 * wrong, with the segment indexes (ascending) for each.
 */
export function eventsIssues(segments: readonly SegmentRow[]): { label: string; indexes: number[] }[] {
  const by = new Map<string, number[]>();
  for (const s of segments) {
    const label = eventsStatusLabel(s.events_status);
    if (!label) continue;
    const list = by.get(label);
    if (list) list.push(s.index);
    else by.set(label, [s.index]);
  }
  return [...by].map(([label, indexes]) => ({ label, indexes: indexes.sort((a, b) => a - b) }));
}

export const SESSION_STATE_LABEL: Record<SessionState, string> = {
  recording: "Recording",
  stopped: "Stopped",
  interrupted: "Interrupted",
};

/** End of the last known segment on the session clock. */
export function segmentsEnd(segments: readonly SegmentRow[]): Hns {
  let end = 0;
  for (const s of segments) end = Math.max(end, s.start_hns + s.duration_hns);
  return end;
}

export interface Marker {
  t: Hns;
  kind: "crash" | "event";
  label: string;
}

/**
 * Where to draw markers. A crash shows up as the end of a recovered segment
 * (crash recovery cut the file at its last complete fragment). Lost segments
 * need no marker: they are drawn as a gap. Client events carry no session
 * time, so they are placed by the segment they name, if any:
 * `crash_recovered` at the end of the last salvaged segment (unless a
 * recovered segment already marks the crash), others with `index` or
 * `segment_index` at the start of that segment. The rest appear only in the
 * side panel.
 */
export function markers(segments: readonly SegmentRow[], events: readonly ClientEvent[]): Marker[] {
  const out: Marker[] = [];
  const sorted = [...segments].sort((a, b) => a.index - b.index);
  const byIndex = new Map(sorted.map((s) => [s.index, s]));
  let anyRecovered = false;
  for (const s of sorted) {
    if (!s.recovered) continue;
    anyRecovered = true;
    out.push({ t: s.start_hns + s.duration_hns, kind: "crash", label: `Crash. Segment ${s.index} was cut to its last complete fragment` });
  }
  for (const e of events) {
    const at = eventSegment(e);
    if (at === null || e.kind === "segment_lost") continue;
    if (e.kind === "crash_recovered") {
      if (anyRecovered) continue;
      const s = byIndex.get(at);
      if (s) out.push({ t: s.start_hns + s.duration_hns, kind: "crash", label: `Crash. Recovered up to segment ${s.index}` });
      continue;
    }
    const s = byIndex.get(at);
    if (s) out.push({ t: s.start_hns, kind: "event", label: `${eventLabel(e)} (segment ${s.index})` });
  }
  out.sort((a, b) => a.t - b.t);
  // Collapse crash markers closer than three seconds.
  const merged: Marker[] = [];
  for (const m of out) {
    const prev = merged[merged.length - 1];
    if (prev && prev.kind === "crash" && m.kind === "crash" && m.t - prev.t < 30_000_000) continue;
    merged.push(m);
  }
  return merged;
}

const indices = (v: unknown): number[] => (Array.isArray(v) ? v.filter((x): x is number => typeof x === "number") : []);

/** The segment an event is about, or null when it names none. */
export function eventSegment(e: Pick<ClientEvent, "kind" | "detail">): number | null {
  const d = e.detail;
  if (e.kind === "crash_recovered") {
    const salvaged = indices(d["salvaged"]);
    if (salvaged.length) return Math.max(...salvaged);
    const lost = indices(d["lost"]);
    return lost.length ? Math.min(...lost) : null;
  }
  for (const k of ["index", "segment_index"]) {
    if (typeof d[k] === "number") return d[k] as number;
  }
  return null;
}

const EVENT_LABELS: Record<string, string> = {
  crash_recovered: "Recovered after crash",
  segment_lost: "Segment lost",
  events_lost: "Input events lost",
  events_found: "Input events found again",
  segment_recovered: "Lost segment found again",
  lost_file_kept: "File of a lost segment kept on the device",
  prune_unconfirmed: "Local files kept",
  recorder_error: "Recorder error",
  gpu_converter_fallback: "Fell back from GPU color conversion",
};

export function eventLabel(e: Pick<ClientEvent, "kind">): string {
  return EVENT_LABELS[e.kind] ?? e.kind.replace(/_/g, " ").replace(/^\w/, (c) => c.toUpperCase());
}
