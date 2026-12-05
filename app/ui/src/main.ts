import "@fontsource-variable/archivo/wdth.css";
import "@fontsource-variable/martian-mono/wdth.css";
import "../../../design/tokens.css";
import "./styles.css";

import { connect, type Backend } from "./backend";
import { h, replace, svg } from "./dom";
import type { CommandError, Status } from "./types";
import { enrollView } from "./views/enroll";
import { recorderView } from "./views/recorder";
import { sessionsView } from "./views/sessions";
import { settingsView } from "./views/settings";

export type ViewName = "recorder" | "settings" | "enroll" | "sessions";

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

async function boot() {
  const backend = await connect();
  const root = document.getElementById("app")!;
  const tally = h("div", { class: "tally", "aria-hidden": "true" });
  const device = h("span", { class: "device" });
  const navBtn = h("button", { class: "key quiet", type: "button" });
  const body = h("main", { class: "body" });
  const bar = h("div", { class: "message", role: "status", "aria-live": "polite" });
  root.append(
    tally,
    h("header", { class: "top" }, h("span", { class: "brand" }, svg(MARK), "segcap"), device, navBtn),
    body,
    bar,
  );
  if (backend.preview) root.append(h("p", { class: "preview-note" }, "Browser preview with a simulated recorder."));

  let view: View | null = null;
  let current: ViewName = "recorder";
  let barTimer = 0;
  // The first view does not steal focus; later navigations move it.
  let navigated = false;

  const app: App = {
    backend,
    status: await backend.invoke("get_status"),
    go(name) {
      view?.destroy?.();
      current = name;
      view = name === "settings" ? settingsView(app) : name === "enroll" ? enrollView(app) : name === "sessions" ? sessionsView(app) : recorderView(app);
      replace(body, view.el);
      view.update?.(app.status);
      navBtn.textContent = name === "recorder" ? "Settings" : "Back";
      navBtn.hidden = name === "enroll" && !app.status.enrolled;
      if (navigated) (view.focus ?? body).focus({ preventScroll: true });
      navigated = true;
      paint();
    },
    fail(err) {
      app.say(errorMessage(err));
      bar.classList.add("message-error");
    },
    say(message) {
      bar.classList.remove("message-error");
      bar.textContent = message;
      bar.hidden = false;
      clearTimeout(barTimer);
      barTimer = window.setTimeout(() => (bar.hidden = true), 6000);
    },
    async refresh() {
      app.status = await backend.invoke("get_status");
      paint();
    },
  };
  bar.hidden = true;

  const paint = () => {
    const s = app.status;
    document.documentElement.dataset.state = s.state;
    tally.hidden = s.state !== "recording";
    device.textContent = s.device_name;
    view?.update?.(s);
  };

  navBtn.addEventListener("click", () => app.go(current === "recorder" ? "settings" : "recorder"));

  await backend.listen("status", (s) => {
    app.status = s;
    paint();
  });
  await backend.listen("recovery_report", () => void app.refresh());
  await backend.listen("error", (e) => app.fail(e));
  await backend.listen("segment_sealed", () => void app.refresh());

  const q = new URLSearchParams(location.search);
  const start = q.get("view") as ViewName | null;
  app.go(!app.status.enrolled ? "enroll" : start ?? "recorder");
}

void boot();
