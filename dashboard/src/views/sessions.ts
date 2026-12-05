import type { SessionSummary } from "../api/types";
import { h, replace } from "../dom";
import { formatBytes, formatDateTime } from "../lib/format";
import { formatDuration } from "../lib/time";
import type { Cleanup, Ctx } from "../main";
import { failure, healthBar, healthText, loading, notice, poll, stateTag } from "./common";

export function mountSessions(root: HTMLElement, ctx: Ctx): Cleanup {
  const summary = h("p", { class: "page-sub" });
  const body = h("div", { class: "page-body" }, loading("sessions"));
  root.append(h("div", { class: "page-head" }, h("h1", { class: "title" }, "Sessions"), summary), body);

  let live = false;
  let loaded = false;

  const render = (sessions: SessionSummary[]) => {
    const recording = sessions.filter((s) => s.state === "recording").length;
    live = recording > 0;
    summary.textContent = sessions.length
      ? `${sessions.length} sessions, ${recording ? `${recording} recording now` : "none recording"}. ${live ? "Updates every 3 seconds." : ""}`
      : "";
    if (!sessions.length) {
      replace(
        body,
        notice(
          "No sessions yet",
          "Install the segcap recorder on a Windows machine, enroll it with this server's address and enrollment key, then press Record. The session appears here within a few seconds.",
        ),
      );
      return;
    }
    const rows = sessions.map((s) => {
      const href = `#/s/${s.session_id}`;
      const tr = h(
        "tr",
        { class: `row row-${s.state}` },
        h("td", { class: "c-device" }, h("a", { class: "row-link", href }, s.device_name)),
        h("td", { class: "c-started num" }, formatDateTime(s.started_at)),
        h("td", { class: "c-duration num" }, formatDuration(s.duration_hns)),
        h("td", { class: "c-state" }, stateTag(s.state)),
        h("td", { class: "c-health" }, healthBar(s.counts, s.segment_count), h("span", { class: "health-text" }, healthText(s.counts))),
        h("td", { class: "c-size num" }, formatBytes(s.size_bytes)),
      );
      // Whole row is a click target; the device link stays the keyboard target.
      tr.addEventListener("click", (e) => {
        if ((e.target as HTMLElement).closest("a")) return;
        location.hash = href;
      });
      return tr;
    });
    replace(
      body,
      h(
        "table",
        { class: "table sessions" },
        h("caption", { class: "visually-hidden" }, "Sessions, newest first"),
        h(
          "thead",
          null,
          h(
            "tr",
            null,
            h("th", { scope: "col", class: "c-device" }, "Device"),
            h("th", { scope: "col", class: "c-started" }, "Started"),
            h("th", { scope: "col", class: "c-duration" }, "Duration"),
            h("th", { scope: "col", class: "c-state" }, "State"),
            h("th", { scope: "col", class: "c-health" }, "Segments"),
            h("th", { scope: "col", class: "c-size" }, "Size"),
          ),
        ),
        h("tbody", null, rows),
      ),
    );
  };

  const stop = poll(
    async () => {
      try {
        const sessions = await ctx.api.listSessions();
        sessions.sort((a, b) => b.started_at.localeCompare(a.started_at));
        loaded = true;
        render(sessions);
      } catch (err) {
        const el = failure(ctx, err, "sessions");
        if (el && !loaded) replace(body, el);
      }
    },
    () => (live ? 3000 : 15000),
  );
  return stop;
}
