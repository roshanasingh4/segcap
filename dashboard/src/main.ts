import "@fontsource-variable/archivo/wdth.css";
import "@fontsource-variable/martian-mono/wdth.css";
import "../../design/tokens.css";
import "./styles/app.css";

import { authStore, HttpApi, type Api } from "./api/client";
import { DemoApi } from "./api/demo";
import { h, replace, svg } from "./dom";
import { MARK_SVG } from "./mark";
import { mountAuth } from "./views/auth";
import { mountDevices } from "./views/devices";
import { mountLedger } from "./views/ledger";
import { mountSession } from "./views/session";
import { mountSessions } from "./views/sessions";

export interface Ctx {
  api: Api;
  /** Call when the server rejects the token. */
  unauthorized(): void;
}

export type Cleanup = () => void;

const demo = new URLSearchParams(location.search).get("demo") === "1";
const api: Api = demo ? new DemoApi() : new HttpApi();

const root = document.getElementById("app")!;
const main = h("main", { id: "main", tabindex: "-1" });

function navLink(href: string, label: string) {
  return h("a", { class: "nav-link", href }, label);
}

const nav = h("nav", { class: "nav", "aria-label": "Primary" }, navLink("#/", "Sessions"), navLink("#/devices", "Devices"), navLink("#/ledger", "Ledger"));

const status = h("div", { class: "shell-status" });
if (demo) {
  status.append(h("p", { class: "sample-note" }, "Sample data. Nothing here is a real recording."));
} else {
  status.append(
    h(
      "button",
      {
        class: "key quiet",
        type: "button",
        onclick: () => {
          lastBase = authStore.get()?.base ?? null;
          authStore.clear();
          route();
        },
      },
      "Change token",
    ),
  );
}

root.append(
  h("a", { class: "skip", href: "#main" }, "Skip to content"),
  h("header", { class: "shell" }, h("a", { class: "brand", href: "#/", "aria-label": "segcap, sessions" }, svg(MARK_SVG), h("span", null, "segcap")), nav, status),
  main,
);

let cleanup: Cleanup | null = null;
let authError: string | null = null;
let lastBase: string | null = null;

const ctx: Ctx = {
  api,
  unauthorized() {
    lastBase = authStore.get()?.base ?? null;
    authStore.clear();
    authError = "The server rejected this token. Check SEGCAP_VIEWER_TOKEN on the server and enter it again.";
    route();
  },
};

function route(): void {
  cleanup?.();
  cleanup = null;
  replace(main);
  const [hash, query = ""] = (location.hash.replace(/^#/, "") || "/").split("?");

  for (const a of nav.querySelectorAll<HTMLAnchorElement>("a")) {
    const target = a.getAttribute("href")!.slice(1);
    const active = target === "/" ? hash === "/" || hash.startsWith("/s/") : hash.startsWith(target);
    if (active) a.setAttribute("aria-current", "page");
    else a.removeAttribute("aria-current");
  }

  if (!api.demo && !authStore.get()) {
    nav.hidden = true;
    status.hidden = true;
    cleanup = mountAuth(main, authError, lastBase, () => {
      authError = null;
      route();
    });
    return;
  }
  nav.hidden = false;
  status.hidden = false;

  const session = hash.match(/^\/s\/([0-9a-fA-F-]{8,})$/);
  if (session) cleanup = mountSession(main, ctx, session[1], new URLSearchParams(query));
  else if (hash.startsWith("/devices")) cleanup = mountDevices(main, ctx);
  else if (hash.startsWith("/ledger")) cleanup = mountLedger(main, ctx, new URLSearchParams(query));
  else cleanup = mountSessions(main, ctx);
}

window.addEventListener("hashchange", () => {
  route();
  main.focus({ preventScroll: true });
  window.scrollTo(0, 0);
});
route();
