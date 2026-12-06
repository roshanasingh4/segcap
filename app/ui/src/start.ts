import type { Status } from "./types";

export type ViewName = "recorder" | "settings" | "enroll" | "sessions";

/**
 * The view a new window opens on. A device that is not enrolled starts on
 * the enrollment page, unless a recording is under way (started from the
 * tray, resumed, or started earlier with "Record without a server"): the
 * window then shows that recording, so that it shows the current state
 * and its Stop key is at hand. Enrolled but waiting for a restart is not
 * a first run either.
 */
export function firstView(s: Pick<Status, "enrolled" | "restart_required" | "state">, requested: ViewName | null): ViewName {
  if (!s.enrolled && !s.restart_required && s.state === "idle") return "enroll";
  return requested ?? "recorder";
}

/**
 * Whether a status should take the window from the enrollment page to the
 * recorder. A window that opened on enrollment by itself (a device that is
 * not enrolled, nothing recording) follows a recording that starts while
 * it is open: from the tray, by the shortcut-free resume at launch, or
 * anything else that is not this page. A user who opened enrollment
 * (from Settings, or "Enroll again") stays on it.
 */
export function leaveEnrollment(view: ViewName, s: Pick<Status, "enrolled" | "state">, openedByUser: boolean): boolean {
  return view === "enroll" && !openedByUser && !s.enrolled && s.state !== "idle";
}
