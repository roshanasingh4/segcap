import type { RecorderState } from "./types";

/** What the primary button asks the backend for. */
export type TransportCommand = "start_recording" | "stop_recording";

/**
 * The command the primary button sends in a state, or null for none.
 *
 * A stop wins wherever there is a recording to end. That includes
 * "stopping": the recorder may have ended on its own (sleep, a lost
 * display) and be saving what it has before it restarts, and a stop sent
 * then is remembered, so nothing restarts. A start is only ever sent from
 * "idle"; in "starting" one is already under way.
 */
export function transportCommand(state: RecorderState): TransportCommand | null {
  switch (state) {
    case "idle":
      return "start_recording";
    case "starting":
      return null;
    case "recording":
    case "resuming":
    case "stopping":
      return "stop_recording";
  }
}

/** The backend's answer when a command does not fit the state any more. */
export function isBusy(error: unknown): boolean {
  return typeof error === "object" && error !== null && (error as { code?: unknown }).code === "busy";
}

/**
 * What to say after the primary button's command went through. `before` is
 * the state the button was pressed in, `after` the state the backend
 * answered with.
 */
export function transportNotice(before: RecorderState, after: RecorderState, enrolled: boolean): string {
  if (before === "idle" || before === "starting") return "Recording started.";
  // Still being saved: the stop is noted, the recording is not over yet.
  if (after === "stopping") return "Saving the last segment. The recording will not restart.";
  if (before === "resuming") return "The recording will not restart. Press Record to start a new one.";
  return enrolled ? "Recording stopped. Remaining segments keep uploading in the background." : "Recording stopped. Not connected to a server: the segments stay on this PC.";
}
