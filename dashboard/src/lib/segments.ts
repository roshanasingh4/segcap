import type { ClientEvent, Hns, SegmentCounts, SegmentRow, SegmentState, SessionState } from "../api/types";

export type CellTone = "cobalt" | "ink" | "none";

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
};

export const RECOVERED_LABEL = "Recovered after crash";

/** Full label for one segment, e.g. "Verified, recovered after crash". */
export function segmentLabel(seg: Pick<SegmentRow, "state" | "recovered">): string {
  const base = CELL_STYLES[seg.state].label;
  return seg.recovered ? `${base}, recovered after crash` : base;
}

/** Health counts as shown in the sessions list. `pending` counts as uploading. */
export function countSegments(segments: readonly SegmentRow[]): SegmentCounts {
  const c: SegmentCounts = { verified: 0, uploaded: 0, uploading: 0, failed: 0, lost: 0, recovered: 0 };
  for (const s of segments) {
    if (s.state === "pending") c.uploading++;
    else c[s.state]++;
    if (s.recovered) c.recovered++;
  }
  return c;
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
 * need no marker: they are drawn as a gap. Client events that carry `t_hns`
 * are added as event markers.
 */
export function markers(segments: readonly SegmentRow[], events: readonly ClientEvent[]): Marker[] {
  const out: Marker[] = [];
  const sorted = [...segments].sort((a, b) => a.index - b.index);
  for (const s of sorted) {
    if (s.recovered) out.push({ t: s.start_hns + s.duration_hns, kind: "crash", label: `Crash. Segment ${s.index} was cut to its last complete fragment` });
  }
  for (const e of events) {
    const t = e.detail["t_hns"];
    if (typeof t === "number") out.push({ t, kind: "event", label: eventLabel(e) });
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

const EVENT_LABELS: Record<string, string> = {
  crash_recovered: "Recovered after crash",
  encoder_fallback: "Switched to software encoder",
  segment_lost: "Segment lost",
  logging_paused: "Input logging paused",
  logging_resumed: "Input logging resumed",
  recording_started: "Recording started",
  recording_stopped: "Recording stopped",
};

export function eventLabel(e: Pick<ClientEvent, "kind">): string {
  return EVENT_LABELS[e.kind] ?? e.kind.replace(/_/g, " ").replace(/^\w/, (c) => c.toUpperCase());
}
