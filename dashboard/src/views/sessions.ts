import type { SessionSummary } from "../api/types";
import { h, replace } from "../dom";
import { formatBytes, formatDateTime } from "../lib/format";
import { formatDuration } from "../lib/time";
import type { Cleanup, Ctx } from "../main";
import { failure, healthBar, healthText, loading, notice, poll, stateTag } from "./common";

interface Row {
  tr: HTMLTableRowElement;
  link: HTMLAnchorElement;
  cells: HTMLTableCellElement[];
  sig: string;
}

const rowSig = (s: SessionSummary) => JSON.stringify([s.device_name, s.state, s.started_at, s.verified_duration_hns, s.segment_counts, s.verified_bytes]);

export function mountSessions(root: HTMLElement, ctx: Ctx): Cleanup {
  const summary = h("p", { class: "page-sub" });
  const body = h("div", { class: "page-body" }, loading("sessions"));
  root.append(h("div", { class: "page-head" }, h("h1", { class: "title" }, "Sessions"), summary), body);

  let live = false;
  let loaded = false;
  let disposed = false;
  const rows = new Map<string, Row>();
  const tbody = h("tbody");
  const table = h(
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
    tbody,
  );

  /** Fills a row's cells. The device link element is kept, so focus on it survives updates. */
  const fill = (row: Row, s: SessionSummary) => {
    row.tr.className = `row row-${s.state}`;
    row.link.textContent = s.device_name;
    const [, started, dur, state, health, size] = row.cells;
    replace(started, formatDateTime(s.started_at));
    // Verified time and bytes: what can be watched now.
    replace(dur, formatDuration(s.verified_duration_hns));
    replace(state, stateTag(s.state));
    replace(health, healthBar(s.segment_counts), h("span", { class: "health-text" }, healthText(s.segment_counts)));
    replace(size, formatBytes(s.verified_bytes));
    row.sig = rowSig(s);
  };

  const create = (s: SessionSummary): Row => {
    const href = `#/s/${s.session_id}`;
    const link = h("a", { class: "row-link", href });
    const cells = [
      h("td", { class: "c-device" }, link),
      h("td", { class: "c-started num" }),
      h("td", { class: "c-duration num" }),
      h("td", { class: "c-state" }),
      h("td", { class: "c-health" }),
      h("td", { class: "c-size num" }),
    ];
    const tr = h("tr", null, cells);
    // Whole row is a click target; the device link stays the keyboard target.
    tr.addEventListener("click", (e) => {
      if ((e.target as HTMLElement).closest("a")) return;
      location.hash = href;
    });
    const row: Row = { tr, link, cells, sig: "" };
    fill(row, s);
    return row;
  };

  const render = (sessions: SessionSummary[]) => {
    const recording = sessions.filter((s) => s.state === "recording").length;
    live = recording > 0;
    summary.textContent = sessions.length
      ? `${sessions.length} sessions, ${recording ? `${recording} recording now. Updates every 3 seconds.` : "none recording."}`
      : "";
    if (!sessions.length) {
      rows.clear();
      tbody.replaceChildren();
      replace(
        body,
        notice(
          "No sessions yet",
          "Install the segcap recorder on a Windows machine, enroll it with this server's address and enrollment key, then press Record. The session appears here within a few seconds.",
        ),
      );
      return;
    }
    if (table.parentElement !== body) replace(body, table);
    const seen = new Set<string>();
    sessions.forEach((s, i) => {
      seen.add(s.session_id);
      let row = rows.get(s.session_id);
      if (!row) {
        row = create(s);
        rows.set(s.session_id, row);
      } else if (row.sig !== rowSig(s)) {
        fill(row, s);
      }
      // Move only rows that are out of place; moving a node would drop focus.
      if (tbody.children[i] !== row.tr) tbody.insertBefore(row.tr, tbody.children[i] ?? null);
    });
    for (const [id, row] of rows) {
      if (!seen.has(id)) {
        row.tr.remove();
        rows.delete(id);
      }
    }
  };

  const stop = poll(
    async () => {
      try {
        const sessions = await ctx.api.listSessions();
        if (disposed) return;
        sessions.sort((a, b) => b.started_at.localeCompare(a.started_at));
        loaded = true;
        render(sessions);
      } catch (err) {
        if (disposed) return;
        const el = failure(ctx, err, "sessions");
        if (el && !loaded) replace(body, el);
      }
    },
    () => (live ? 3000 : 15000),
  );
  return () => {
    disposed = true;
    stop();
  };
}
