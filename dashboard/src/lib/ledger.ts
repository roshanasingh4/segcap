/**
 * The ledger in words: what each signal means, said plainly, with the
 * numbers the server gives as evidence. A signal is something the server
 * saw; none of these sentences says why it happened.
 */
import type { DeletionFound, LedgerSignal, SessionLedger } from "../api/types";
import { formatBytes } from "./format";

/** "2 h 05 min", "3 min 20 s", "45 s". Negative values keep their sign. */
export function formatSpan(seconds: number): string {
  if (!Number.isFinite(seconds)) return "0 s";
  const sign = seconds < 0 ? "-" : "";
  const s = Math.round(Math.abs(seconds));
  const hh = Math.floor(s / 3600);
  const mm = Math.floor((s % 3600) / 60);
  const ss = s % 60;
  if (hh > 0) return `${sign}${hh} h ${String(mm).padStart(2, "0")} min`;
  if (mm > 0) return `${sign}${mm} min ${String(ss).padStart(2, "0")} s`;
  return `${sign}${ss} s`;
}

/** Short name of a signal or rejection reason. */
const LABELS: Record<string, string> = {
  replayed: "Replayed content",
  clock_overlap: "Time claimed twice",
  wall_clock: "Ahead of the clock",
  before_enrollment: "Before enrollment",
  overlap: "Overlapping sessions",
  not_measured: "Input not measured",
  locked: "Screen locked",
  input_off: "No input record",
  blocked_app: "Application not allowed",
  injected: "Injected input",
  scripted: "Machine-regular input",
  idle: "Idle",
  pointer_only: "Pointer only",
  clock_anomalies: "Event times out of order",
};

export function signalLabel(kind: string): string {
  return LABELS[kind] ?? kind.replace(/_/g, " ").replace(/^./, (c) => c.toUpperCase());
}

const n = (v: unknown): number => (typeof v === "number" && Number.isFinite(v) ? v : 0);
const count = (v: number, one: string, many: string) => `${v} ${v === 1 ? one : many}`;

/** A lock or pause with no closing event ends at the next input: say so. */
function endedByInput(e: Record<string, unknown>): string {
  const k = n(e.stretches_ended_by_input);
  return k ? ` ${k === 1 ? "1 stretch has no closing event and ends" : `${k} stretches have no closing event and end`} at the next input.` : "";
}

/** What was seen, in one or two sentences, with the server's numbers. */
export function signalSentence(s: LedgerSignal): string {
  const e = s.evidence;
  const t = formatSpan(s.seconds);
  switch (s.kind) {
    case "replayed":
      return `${count(n(e.segments), "segment has", "segments have")} exactly the same bytes as video uploaded earlier. ${t} not accepted.`;
    case "clock_overlap":
      return `Segments of this session overlap on its own clock. ${t} was claimed twice and is counted once.`;
    case "wall_clock":
      return `${count(n(e.segments), "segment ends", "segments end")} later than the moment it was uploaded, by up to ${formatSpan(n(e.furthest_ahead_seconds))}. ${t} not accepted.`;
    case "overlap":
      return `Covers the same time of day as ${count(n(e.sessions), "earlier session", "earlier sessions")} of this device. ${t} not accepted.`;
    case "not_measured":
      return `The input record of ${count(n(e.segments), "segment", "segments")} could not be read. ${t} not accepted.`;
    case "before_enrollment":
      return `${count(n(e.segments), "segment starts", "segments start")} before this device was enrolled, by up to ${formatSpan(n(e.earliest_seconds_before))}. ${t} not accepted.`;
    case "locked":
      return `The workstation was locked for ${t}. Not accepted.${endedByInput(e)}`;
    case "input_off":
      return `Input was not logged for ${t} (paused, or hidden from the recorder by an elevated window). Not accepted.${endedByInput(e)}`;
    case "blocked_app": {
      const apps = Array.isArray(e.apps) ? e.apps.map((a) => (a && typeof a === "object" ? String((a as Record<string, unknown>).app ?? "") : "")).filter(Boolean) : [];
      const named = apps.length ? ` (${apps.join(", ")})` : "";
      return `An application that is not allowed was in the foreground for ${t}${named}. Not accepted.`;
    }
    case "injected":
      if (e.exempt === true) {
        return `${n(e.injected_events)} of ${n(e.of_events)} key, button and wheel events were flagged by Windows as sent by software, over ${t}. This device is exempt from the rule. Still accepted.`;
      }
      return `${n(e.injected_events)} of ${n(e.of_events)} key, button and wheel events were flagged by Windows as sent by software. ${t} not accepted.`;
    case "scripted":
      return `${n(e.press_gaps)} presses came at almost identical gaps of about ${n(e.mean_gap_ms)} ms. ${t} not accepted.`;
    case "idle":
      return `No input for longer than the ${formatSpan(n(e.allowed_seconds))} allowance, ${count(n(e.stretches), "time", "times")}; the longest stretch past it is ${formatSpan(n(e.longest_seconds))}. ${t} not accepted.`;
    case "pointer_only":
      return `The pointer moved for ${t} without a single key or button press. Still accepted; shown for a person to judge.`;
    case "clock_anomalies":
      return `${n(e.events_outside_their_segment)} input events are timed outside their segment, ${n(e.events_out_of_order)} out of order, ${n(e.unreadable_lines)} lines unreadable. Nothing rejected; shown for a person to judge.`;
    default:
      return s.rejects ? `${t} not accepted.` : "Shown for a person to judge; nothing rejected.";
  }
}

/** The largest rejection reasons of a session, as "Idle 12 min 00 s, Injected input 3 min 10 s". */
export function rejectionSummary(l: Pick<SessionLedger, "rejected_by_reason">, max = 2): string {
  const parts = Object.entries(l.rejected_by_reason)
    .filter(([, v]) => v > 0)
    .sort((a, b) => b[1] - a[1]);
  if (!parts.length) return "None";
  const shown = parts.slice(0, max).map(([k, v]) => `${signalLabel(k)} ${formatSpan(v)}`);
  if (parts.length > max) shown.push(`${parts.length - max} more`);
  return shown.join(", ");
}

/** A span to mark on the session timeline, in 100 ns units of session time. */
export interface LedgerMark {
  start: number;
  end: number;
  kind: string;
  rejects: boolean;
}

const HNS_PER_SEC = 10_000_000;

/** Every signal span as a timeline mark, in time order. */
export function ledgerMarks(signals: readonly LedgerSignal[]): LedgerMark[] {
  const out: LedgerMark[] = [];
  for (const s of signals) {
    for (const [a, b] of s.spans) {
      if (b > a) out.push({ start: Math.round(a * HNS_PER_SEC), end: Math.round(b * HNS_PER_SEC), kind: s.kind, rejects: s.rejects });
    }
  }
  return out.sort((x, y) => x.start - y.start || x.end - y.end);
}

/** What a deletion would remove, as sentences. */
export function deletionSummary(scope: "session" | "device", f: DeletionFound): string[] {
  const lines: string[] = [];
  if (scope === "device") lines.push(`${count(f.sessions, "session", "sessions")} and the device itself. Its token stops working.`);
  lines.push(`${count(f.segments, "segment", "segments")}: video and input files, ${formatBytes(f.stored_bytes)} stored.`);
  if (f.uploads_in_progress) lines.push(`${count(f.uploads_in_progress, "upload", "uploads")} in progress will be refused.`);
  lines.push("What is final is assessed one last time before it goes.");
  lines.push(`The ledger keeps its entries and totals (${formatSpan(f.ledger_payable_seconds)} accepted), marked as deleted.`);
  if (n(f.not_final_seconds) > 0) lines.push(`${formatSpan(n(f.not_final_seconds))} uploaded but not final yet is not assessed and will not be on the ledger.`);
  lines.push("This cannot be undone.");
  return lines;
}

/**
 * What the person has to type to confirm: the last 8 characters of the
 * id. Ids are time-ordered, so ids made close together share their
 * start; their ends differ.
 */
export function confirmWord(id: string): string {
  return id.slice(-8).toLowerCase();
}

export function confirmed(typed: string, id: string): boolean {
  const want = confirmWord(id);
  return want.length === 8 && typed.trim().toLowerCase() === want;
}

/** Whether the form can ask the server yet, and if not, what is missing. */
export function missingField(adminToken: string, actor: string, reason: string): string | null {
  if (!adminToken.trim()) return "Enter the admin token.";
  if (!actor.trim()) return "Enter your name. It is kept with the record of the deletion.";
  if (!reason.trim()) return "Enter a reason. It is kept with the record of the deletion.";
  return null;
}
