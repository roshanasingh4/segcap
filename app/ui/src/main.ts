import "@fontsource-variable/archivo/wdth.css";
import "@fontsource-variable/martian-mono/wdth.css";
import "../../../design/tokens.css";
import "./styles.css";

import { connect, type Backend } from "./backend";
import { h, replace, svg } from "./dom";
import { bytes } from "./format";
import { firstView, leaveEnrollment, type ViewName } from "./start";
import type { BacklogAtRisk, CommandError, Status } from "./types";
import { enrollView } from "./views/enroll";
import { recorderView } from "./views/recorder";
import { sessionsView } from "./views/sessions";
import { settingsView } from "./views/settings";

export type { ViewName };

export interface View {
  el: HTMLElement;
  /** Element to focus after navigating here. */
  focus?: HTMLElement;
  update?(s: Status): void;
  destroy?(): void;
}

export interface App {
  backend: Backend;
  status: Status;
  go(view: ViewName): void;
  /** Shows a command failure in the message bar. */
  fail(err: unknown): void;
  say(message: string): void;
  refresh(): Promise<void>;
}

const MARK = `<svg class="mark" viewBox="0 0 64 64" aria-hidden="true" focusable="false"><rect class="mark-ground" width="64" height="64" rx="14" fill="#1b2129"/><rect x="9" y="26" width="10" height="20" fill="#7fa2f7"/><rect x="21" y="26" width="10" height="20" fill="#7fa2f7"/><path d="M33 26h10v20H33z" fill="none" stroke="#7fa2f7" stroke-width="2" stroke-dasharray="3 3" opacity=".7"/><rect x="45" y="26" width="10" height="20" fill="#7fa2f7"/><circle cx="50" cy="15" r="5" fill="#ff5a4e"/></svg>`;

export function errorMessage(err: unknown): string {
  if (err && typeof err === "object" && "message" in err) return String((err as CommandError).message);
  return String(err);
}

/** What a refused command would leave behind, when it asks the user to confirm. */
export function backlogAtRisk(err: unknown): BacklogAtRisk | null {
  const e = err as CommandError | null;
  return e && typeof e === "object" && e.code === "needs_confirmation" && e.backlog ? e.backlog : null;
}

/**
 * The confirmation step before segments are left behind: what stays where,
 * what follows, and two buttons. Nothing is sent until the user confirms.
 */
export function abandonConfirmation(b: BacklogAtRisk, consequence: string, confirmLabel: string, onConfirm: () => void, onCancel: () => void): { el: HTMLElement; focus: HTMLElement } {
  const n = b.pending_segments;
  const size = bytes(b.pending_bytes);
  const stays = n === 1 ? `This 1 segment (${size}) will stay in ${b.folder} and will not be uploaded.` : `These ${n} segments (${size}) will stay in ${b.folder} and will not be uploaded.`;
  const cancel = h("button", { class: "key quiet", type: "button", onclick: onCancel }, "Cancel");
  const el = h(
    "section",
    { class: "banner", role: "alert", "aria-label": "Confirm leaving segments behind" },
    h("p", null, stays),
    h("p", null, `${n === 1 ? "It was" : "They were"} recorded for ${b.old_server}. Nothing is deleted. ${consequence}`),
    h("div", { class: "banner-actions" }, h("button", { class: "key quiet", type: "button", onclick: onConfirm }, confirmLabel), cancel),
  );
  return { el, focus: cancel };
}

async function boot() {
  const backend = await connect();
  const root = document.getElementById("app")!;
  const tally = h("div", { class: "tally", "aria-hidden": "true" });
  const device = h("span", { class: "device" });
  const navBtn = h("button", { class: "key quiet", type: "button" });
  const body = h("main", { class: "body", tabindex: "-1" });
  // Permanent while the simulated engine runs, so a demo build is never
  // mistaken for one that records.
  const simBar = h("p", { class: "sim-bar", hidden: true }, "Simulated recorder. Nothing is captured or uploaded.");
  const barText = h("span", { class: "message-text" });
  const barClose = h("button", { class: "message-close", type: "button", hidden: true }, "Dismiss");
  const bar = h("div", { class: "message", role: "status", "aria-live": "polite" }, barText, barClose);
  root.append(
    tally,
    h("header", { class: "top" }, h("span", { class: "brand" }, svg(MARK), "segcap"), device, navBtn),
    simBar,
    body,
    bar,
  );

  let view: View | null = null;
  let current: ViewName = "recorder";
  // Whether the page on show was opened by the user. False only for the
  // first view chosen when the window loads; every later navigation comes
  // from the user.
  let openedByUser = true;
  let barTimer = 0;
  // The first view does not steal focus; later navigations move it.
  let navigated = false;

  const app: App = {
    backend,
    status: await backend.invoke("get_status"),
    go(name) {
      view?.destroy?.();
      current = name;
      openedByUser = true;
      view = name === "settings" ? settingsView(app) : name === "enroll" ? enrollView(app) : name === "sessions" ? sessionsView(app) : recorderView(app);
      replace(body, view.el);
      view.update?.(app.status);
      navBtn.textContent = name === "recorder" ? "Settings" : "Back";
      // The simulated recorder insists on enrollment; the real one also
      // records without a server, so the first-run page can be left.
      navBtn.hidden = name === "enroll" && !app.status.enrolled && app.status.simulated;
      if (navigated) (view.focus ?? body).focus({ preventScroll: true });
      navigated = true;
      paint();
    },
    // Errors stay until dismissed; confirmations fade after six seconds.
    fail(err) {
      show(errorMessage(err), true);
    },
    say(message) {
      show(message, false);
    },
    async refresh() {
      follow(await backend.invoke("get_status"));
    },
  };
  bar.hidden = true;

  function show(message: string, error: boolean) {
    clearTimeout(barTimer);
    bar.classList.toggle("message-error", error);
    barText.textContent = error ? `Error: ${message}` : message;
    barClose.hidden = !error;
    bar.hidden = false;
    if (!error) barTimer = window.setTimeout(() => (bar.hidden = true), 6000);
  }
  barClose.addEventListener("click", () => {
    bar.hidden = true;
    (view?.focus ?? body).focus({ preventScroll: true });
  });

  const paint = () => {
    const s = app.status;
    document.documentElement.dataset.state = s.state;
    tally.hidden = s.state !== "recording";
    simBar.hidden = !s.simulated;
    device.textContent = s.device_name;
    view?.update?.(s);
  };

  navBtn.addEventListener("click", () => app.go(current === "recorder" ? "settings" : "recorder"));

  // A new status. A window that is on the enrollment page only because it
  // opened there shows a recording that starts meanwhile (from the tray, or
  // resumed at launch after the page loaded).
  function follow(s: Status) {
    app.status = s;
    if (leaveEnrollment(current, s, openedByUser)) app.go("recorder");
    else paint();
  }

  await backend.listen("status", (s) => follow(s));
  await backend.listen("recovery_report", () => void app.refresh());
  await backend.listen("error", (e) => app.fail(e));
  await backend.listen("segment_sealed", () => void app.refresh());
  // Said once per version, wherever the user is; the rest lives in Settings.
  let announced = "";
  await backend.listen("update", (u) => {
    if (u.phase !== "ready" || !u.available || u.available.version === announced) return;
    announced = u.available.version;
    if (current !== "settings") app.say(`Version ${announced} is ready to install. Open Settings to install it.`);
  });

  // The window only exists while it is open; the recorder runs without
  // it. What went wrong meanwhile is shown now (the bar holds one message:
  // the newest). The call also has the current status sent as a `status`
  // event, now that this page listens: one sent between the first read
  // above and the listener would otherwise be missed.
  try {
    for (const e of await backend.invoke("take_missed_errors")) app.fail(e);
  } catch (e) {
    app.fail(e);
  }

  const q = new URLSearchParams(location.search);
  const start = q.get("view") as ViewName | null;
  app.go(firstView(app.status, start));
  openedByUser = false;
  // The status may have changed while the first view was built.
  follow(app.status);
}

void boot();
