import { ApiFailure } from "../api/client";
import type { SegmentCounts, SessionState } from "../api/types";
import { h, type Child } from "../dom";
import type { Ctx } from "../main";
import { SESSION_STATE_LABEL } from "../lib/segments";

export function lamp(kind: "rec" | "int" | "stop" | "online" | "offline", label?: string): HTMLElement {
  return h("span", { class: `lamp lamp-${kind}`, "aria-hidden": label ? undefined : "true" });
}

export function stateTag(state: SessionState): HTMLElement {
  const kind = state === "recording" ? "rec" : state === "interrupted" ? "int" : "stop";
  return h("span", { class: `state state-${state}` }, lamp(kind), SESSION_STATE_LABEL[state]);
}

/** Direction-style notice for loading, empty and error states. */
export function notice(title: string, body: Child, action?: HTMLElement): HTMLElement {
  return h("div", { class: "notice", role: "status" }, h("h2", { class: "notice-title" }, title), h("p", null, body), action ?? null);
}

export function loading(what: string): HTMLElement {
  return h("div", { class: "loading", role: "status", "aria-live": "polite" }, h("span", { class: "loading-bar", "aria-hidden": "true" }), `Loading ${what}`);
}

/** Turns an API failure into a direction. Returns null when it was handled (401). */
export function failure(ctx: Ctx, err: unknown, what: string): HTMLElement | null {
  if (err instanceof ApiFailure) {
    if (err.unauthorized) {
      ctx.unauthorized();
      return null;
    }
    if (err.code === "forbidden") {
      return notice(`Cannot read ${what}`, "This token cannot use the read routes. Device tokens are write-only; enter the viewer token (SEGCAP_VIEWER_TOKEN) instead.");
    }
    if (err.offline) {
      return notice(`Cannot reach the server`, `${err.message} Check that segcap-server is running and reachable from this browser, then reload the page.`);
    }
    if (err.status === 404) {
      return notice(`No ${what} with this id`, "It may have been deleted, or the link is incomplete. Go back to the sessions list and open it from there.", h("a", { class: "key", href: "#/" }, "Back to sessions"));
    }
    return notice(`Loading ${what} failed`, `The server answered: ${err.message}. Reload to try again; if it keeps failing, check the server log.`);
  }
  return notice(`Loading ${what} failed`, `${(err as Error)?.message ?? String(err)} Reload to try again.`);
}

/** Proportional health bar in the timeline's state language. */
export function healthBar(c: SegmentCounts, total: number): HTMLElement {
  const bar = h("span", { class: "health", "aria-hidden": "true" });
  if (total <= 0) return bar;
  const parts: [string, number][] = [
    ["verified", c.verified],
    ["uploaded", c.uploaded],
    ["pending", c.uploading],
    ["failed", c.failed],
    ["lost", c.lost],
  ];
  for (const [k, n] of parts) {
    if (n > 0) bar.append(h("span", { class: `health-${k}`, style: { flexGrow: String(n) } }));
  }
  return bar;
}

/** "142 verified, 3 uploading, 1 lost, 1 recovered". Zeros are left out, except verified. */
export function healthText(c: SegmentCounts): string {
  const parts = [`${c.verified} verified`];
  if (c.uploaded) parts.push(`${c.uploaded} verifying`);
  if (c.uploading) parts.push(`${c.uploading} uploading`);
  if (c.failed) parts.push(`${c.failed} failed`);
  if (c.lost) parts.push(`${c.lost} lost`);
  if (c.recovered) parts.push(`${c.recovered} recovered`);
  return parts.join(", ");
}

/** setTimeout-based poller that stops on cleanup and skips while the tab is hidden. */
export function poll(fn: () => Promise<void>, intervalMs: () => number): () => void {
  let stopped = false;
  let timer: number | undefined;
  let running = false;
  const tick = async () => {
    if (stopped || running) return;
    running = true;
    window.clearTimeout(timer);
    if (!document.hidden) {
      try {
        await fn();
      } catch {
        /* the view renders its own error */
      }
    }
    running = false;
    if (!stopped) timer = window.setTimeout(tick, intervalMs());
  };
  void tick();
  // Coming back to the tab refreshes at once instead of waiting a full interval.
  const onVisible = () => {
    if (document.hidden || stopped) return;
    window.clearTimeout(timer);
    void tick();
  };
  document.addEventListener("visibilitychange", onVisible);
  return () => {
    stopped = true;
    window.clearTimeout(timer);
    document.removeEventListener("visibilitychange", onVisible);
  };
}
