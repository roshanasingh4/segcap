import type { BlockedOn, DeviceWatermark, Hns, SegmentRow, SessionState, Watermark } from "../api/types";
import { HNS_PER_SEC } from "../api/types";

const pad = (n: number) => String(n).padStart(2, "0");

/** Session time as HH:MM:SS, hours always shown. */
export function formatHms(h: Hns): string {
  const total = Math.max(0, Math.floor(h / HNS_PER_SEC));
  return `${pad(Math.floor(total / 3600))}:${pad(Math.floor(total / 60) % 60)}:${pad(total % 60)}`;
}

/** "40 s", "3 min", "2 h 05 min": how long something has been waiting. */
export function formatWait(seconds: number): string {
  const s = Math.max(0, Math.round(seconds));
  if (s < 60) return `${s} s`;
  if (s < 3600) return `${Math.floor(s / 60)} min`;
  return `${Math.floor(s / 3600)} h ${pad(Math.floor(s / 60) % 60)} min`;
}

const FAIL_CODES: Record<string, string> = {
  checksum_mismatch: "checksum mismatch",
  size_mismatch: "size mismatch",
  malformed: "malformed file",
  limit_exceeded: "over a size limit",
};

/** Why the watermark waits on a segment: "uploaded 40 s ago". */
export function blockedReason(b: BlockedOn, now: number): string {
  const since = b.since ? Date.parse(b.since) : NaN;
  const ago = Number.isNaN(since) ? "" : ` ${formatWait((now - since) / 1000)} ago`;
  switch (b.state) {
    case "uploaded":
      return `uploaded${ago}`;
    case "pending":
      return `upload started${ago}`;
    case "failed": {
      const why = b.error_code ? `, ${FAIL_CODES[b.error_code] ?? b.error_code}` : "";
      return `failed verification${ago}${why}`;
    }
    case "absent":
      return "not uploaded yet";
    default:
      return b.state;
  }
}

/**
 * One line that says how far the server has processed a session:
 * "Processed through 01:23:40, segment 1255 of 1260, waiting on 1256
 * (uploaded 40 s ago)". Segments are named by index; `lastIndex` is the
 * highest index the server knows of (the declared count once the session
 * has ended).
 */
export function processedLine(w: Watermark, lastIndex: number | null, now = Date.now()): string {
  const parts: string[] = [];
  if (w.final_through <= 0) {
    parts.push("Nothing processed yet");
  } else {
    parts.push(`Processed through ${formatHms(w.watermark_hns)}`);
    if (w.complete) {
      parts.push(w.final_through === 1 ? "the only segment" : `all ${w.final_through} segments`);
    } else {
      const of = lastIndex !== null && lastIndex >= w.final_through - 1 ? ` of ${lastIndex}` : "";
      parts.push(`segment ${w.final_through - 1}${of}`);
    }
  }
  if (w.lost_in_prefix > 0) parts.push(`${w.lost_in_prefix} lost`);
  if (!w.complete && w.blocked_on) {
    const b = w.blocked_on;
    parts.push(`waiting on ${w.final_through <= 0 ? "segment " : ""}${b.index} (${blockedReason(b, now)})`);
  }
  return parts.join(", ");
}

/** Devices table: how far processing trails the recorder. */
export function lagText(w: DeviceWatermark | null): string {
  if (!w) return "Unknown";
  if (w.lag_seconds === null) return w.sessions_behind > 0 ? "Unknown" : "None";
  if (w.lag_seconds < 1) return "None";
  return formatWait(w.lag_seconds);
}

/** Second line under the lag: what it is waiting on, if anything. */
export function lagDetail(w: DeviceWatermark | null, now = Date.now()): string | null {
  if (!w || w.sessions_behind <= 0) return null;
  const parts: string[] = [];
  if (w.blocked_on) parts.push(`Waiting on segment ${w.blocked_on.index} (${blockedReason(w.blocked_on, now)})`);
  if (w.sessions_behind > 1) parts.push(`${w.sessions_behind} sessions behind`);
  return parts.length ? parts.join(". ") + "." : null;
}

/**
 * The watermark as it follows from a session's segment list: the same rule
 * the server applies (the first index that is not verified or lost stops
 * it). Used for sample data, and when the server is too old to report its
 * own.
 */
export function watermarkFromSegments(
  session: { session_id: string; state: SessionState; stale?: boolean },
  segments: readonly Pick<SegmentRow, "index" | "state" | "start_hns" | "duration_hns" | "uploaded_at">[],
  segmentCount: number | null = null,
): Watermark {
  const byIndex = new Map(segments.map((s) => [s.index, s]));
  let through = 0;
  let lost = 0;
  let hns = 0;
  for (;;) {
    const s = byIndex.get(through);
    if (!s || (s.state !== "verified" && s.state !== "lost")) break;
    if (s.state === "lost") lost++;
    else hns = s.start_hns + s.duration_hns;
    through++;
  }
  const ended = session.state !== "recording";
  const complete = ended && segmentCount !== null && through >= segmentCount;
  const at = byIndex.get(through);
  const blocked: BlockedOn | null = complete
    ? null
    : at
      ? { index: through, state: at.state, since: at.uploaded_at ?? null, error_code: null }
      : { index: through, state: "absent", since: null, error_code: null };
  return {
    session_id: session.session_id,
    state: session.state,
    segment_count: segmentCount,
    final_through: through,
    lost_in_prefix: lost,
    watermark_hns: hns,
    advanced_at: null,
    complete,
    stale: session.stale === true,
    blocked_on: blocked,
  };
}

/**
 * Where the watermark sits on the session clock: the end of the last
 * final segment, lost ones included (their spans are derived by
 * `normalizeSegments`). Everything left of it is settled.
 */
export function watermarkTime(w: Watermark, segments: readonly Pick<SegmentRow, "index" | "start_hns" | "duration_hns">[]): Hns {
  if (w.final_through <= 0) return 0;
  const last = segments.find((s) => s.index === w.final_through - 1);
  return last ? Math.max(w.watermark_hns, last.start_hns + last.duration_hns) : w.watermark_hns;
}
