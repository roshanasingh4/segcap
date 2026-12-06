import type { Status } from "./types";

/**
 * The line under the timecode while the recording waits to restart.
 * A hold by the disk has its own sentence from the engine, which says
 * how much is free and what makes room.
 */
export function resumingLine(s: Pick<Status, "resuming" | "storage">): string {
  if (s.storage.blocked && s.storage.message) return `${s.storage.message} Press Stop to leave it stopped.`;
  return `${s.resuming ?? "Restarting the recording"}. Everything recorded so far is saved; a new session starts on its own. Press Stop to leave it stopped.`;
}

/**
 * What to say about uploads that wait for a reason the user can act on,
 * or null. Enrolling again comes first: nothing else moves until then.
 */
export function uploadsNote(s: Pick<Status, "enrolled" | "uploads">): { text: string; enroll: boolean } | null {
  const u = s.uploads;
  if (u.needs_enrollment) return { text: u.message ?? "This device needs to be enrolled again.", enroll: true };
  if (!s.enrolled) return null;
  if (u.waiting && u.message) return { text: u.message, enroll: false };
  if (u.refused_sessions) {
    const n = u.refused_sessions;
    return { text: `The server refuses ${n === 1 ? "1 session" : `${n} sessions`} for this device, for example recordings made under an earlier enrollment. Their segments stay on this PC.`, enroll: false };
  }
  return null;
}

/**
 * Said while uploads run slower than the user's own limit because the
 * connection is metered, or null. The user's own limit is their choice
 * and is not repeated back to them.
 */
export function meteredCapNote(s: Pick<Status, "enrolled" | "uploads">): string | null {
  const u = s.uploads;
  if (!s.enrolled || u.waiting || !u.metered || !u.limit_bytes_per_sec) return null;
  return `Metered connection: uploads are limited to ${mbitText((u.limit_bytes_per_sec * 8) / 1000)} Mbit/s.`;
}

/** kbit/s as the Mbit/s figure shown in a field: 1500 is "1.5". */
export function mbitText(kbps: number): string {
  return String(Math.round(kbps) / 1000);
}

/**
 * The Mbit/s a user typed, in kbit/s, or null when it is not a number
 * of at most three decimals (the engine counts in whole kbit/s).
 */
export function mbitToKbps(text: string): number | null {
  const t = text.trim().replace(",", ".");
  if (!/^\d+(\.\d{1,3})?$/.test(t)) return null;
  return Math.round(Number(t) * 1000);
}

/** Said when the recorder window itself can end up in the recording, or null. */
export function selfCaptureNote(s: Pick<Status, "self_capture">): string | null {
  switch (s.self_capture) {
    case "visible":
      return "This window appears in recordings while it is open: this version of Windows cannot leave it out. Close it to keep it out; recording continues in the tray.";
    case "failed":
      return "This window appears in recordings while it is open: Windows did not accept leaving it out. Close it to keep it out; recording continues in the tray.";
    default:
      return null;
  }
}
