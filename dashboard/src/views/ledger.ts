import type { DeviceLedger, LedgerList, SessionLedger } from "../api/types";
import { openDeleteDialog } from "../components/deleteDialog";
import { h, replace } from "../dom";
import { formatDateTime } from "../lib/format";
import { formatSpan, rejectionSummary, signalLabel } from "../lib/ledger";
import type { Cleanup, Ctx } from "../main";
import { failure, loading, notice, poll } from "./common";

/** Sums of the rows shown, for the line under the title. */
export function ledgerTotals(rows: readonly Pick<DeviceLedger, "payable_seconds" | "rejected_seconds" | "pending_seconds">[]): string {
  const sum = (k: "payable_seconds" | "rejected_seconds" | "pending_seconds") => rows.reduce((a, r) => a + r[k], 0);
  return `${formatSpan(sum("payable_seconds"))} accepted, ${formatSpan(sum("rejected_seconds"))} not accepted, ${formatSpan(sum("pending_seconds"))} pending.`;
}

function cutNote(what: string, shown: number): string {
  return `There are more ${what} than one view loads. The first ${shown} are shown and counted here.`;
}

function signalTags(s: SessionLedger): HTMLElement | string {
  if (s.deleted_at) return h("span", { class: "muted" }, "Deleted");
  if (!s.signals.length) return h("span", { class: "muted" }, "None");
  return h(
    "span",
    { class: "sig-tags" },
    s.signals.map((g) => h("span", { class: g.rejects ? "sig-tag sig-rejects" : "sig-tag" }, h("span", { class: `sw ${g.rejects ? "sw-rejected" : "sw-evidence"}`, "aria-hidden": "true" }), signalLabel(g.kind))),
  );
}

export function mountLedger(root: HTMLElement, ctx: Ctx, params: URLSearchParams): Cleanup {
  const deviceId = params.get("device") ?? undefined;
  const sub = h("p", { class: "page-sub" });
  const body = h("div", { class: "page-body" }, loading("ledger"));
  const head = h("div", { class: "page-head" }, deviceId ? h("a", { class: "back", href: "#/ledger" }, "Ledger") : null, h("h1", { class: "title" }, "Ledger"), sub);
  root.append(head, body);
  let loaded = false;
  let disposed = false;

  const render = (devices: LedgerList<DeviceLedger>, sessions: LedgerList<SessionLedger>) => {
    const names = new Map(devices.items.map((d) => [d.device_id, d.name]));
    const shown = deviceId ? devices.items.filter((d) => d.device_id === deviceId) : devices.items;
    if (!devices.items.length && !sessions.items.length) {
      sub.textContent = "";
      replace(
        body,
        notice("Nothing in the ledger yet", "A session enters the ledger once its first segments are verified and assessed, usually within two minutes. If sessions are listed under Sessions and nothing shows here after that, check that SEGCAP_LEDGER_WORKER is not off on the server."),
      );
      return;
    }
    sub.textContent = `${ledgerTotals(shown)} Accepted time is what the rules accept plus manual adjustments.`;
    const th = (labels: string[]) => h("thead", null, h("tr", null, labels.map((t) => h("th", { scope: "col" }, t))));
    const deviceTable = h(
      "table",
      { class: "table ledger-devices" },
      h("caption", { class: "visually-hidden" }, "Ledger by device"),
      th(["Device", "Sessions", "Accepted", "Not accepted", "Pending", "Sessions with rejections", ""]),
      h(
        "tbody",
        null,
        shown.map((d) =>
          h(
            "tr",
            { class: "row" },
            h("td", null, h("a", { href: `#/ledger?device=${d.device_id}` }, d.name ?? "Deleted device"), h("span", { class: "muted small tc" }, d.device_id.slice(0, 8))),
            h("td", { class: "num", "data-label": "Sessions" }, String(d.sessions)),
            h("td", { class: "num", "data-label": "Accepted" }, formatSpan(d.payable_seconds)),
            h("td", { class: "num", "data-label": "Not accepted" }, formatSpan(d.rejected_seconds)),
            h("td", { class: "num", "data-label": "Pending" }, formatSpan(d.pending_seconds)),
            h("td", { class: "num", "data-label": "Sessions with rejections" }, String(d.sessions_with_rejections)),
            h(
              "td",
              null,
              d.name !== null && !ctx.api.demo
                ? h("button", { class: "key quiet", type: "button", onclick: () => openDeleteDialog(ctx.api, { scope: "device", id: d.device_id, name: d.name ?? "" }) }, "Delete device data")
                : null,
            ),
          ),
        ),
      ),
    );
    const sessionTable = h(
      "table",
      { class: "table ledger-sessions" },
      h("caption", { class: "visually-hidden" }, "Ledger by session, newest first"),
      th(["Session", "Device", "Accepted", "Not accepted", "Pending", "Signals"]),
      h(
        "tbody",
        null,
        sessions.items.map((s) =>
          h(
            "tr",
            { class: "row" },
            h("td", null, s.deleted_at ? formatDateTime(s.started_at) : h("a", { href: `#/s/${s.session_id}` }, formatDateTime(s.started_at)), h("span", { class: "muted small tc" }, s.session_id.slice(0, 8))),
            h("td", { "data-label": "Device" }, names.get(s.device_id) ?? "Deleted device"),
            h("td", { class: "num", "data-label": "Accepted" }, formatSpan(s.payable_seconds), s.adjusted_seconds ? h("span", { class: "muted small" }, `${formatSpan(s.adjusted_seconds)} adjusted by hand`) : null),
            h("td", { class: "num", "data-label": "Not accepted" }, formatSpan(s.rejected_seconds), s.rejected_seconds > 0 ? h("span", { class: "muted small" }, rejectionSummary(s)) : null),
            h("td", { class: "num", "data-label": "Pending" }, formatSpan(s.pending_seconds)),
            h("td", { "data-label": "Signals" }, signalTags(s)),
          ),
        ),
      ),
    );
    replace(
      body,
      devices.truncated ? h("p", { class: "page-sub" }, cutNote("devices", devices.items.length)) : null,
      shown.length ? deviceTable : null,
      h("h2", { class: "section-title" }, deviceId ? "Sessions of this device" : "Sessions"),
      sessions.truncated ? h("p", { class: "page-sub" }, cutNote("sessions", sessions.items.length)) : null,
      sessions.items.length ? sessionTable : h("p", { class: "muted" }, "No sessions in the ledger for this device."),
      h("p", { class: "muted small ledger-foot" }, "A signal is something the server measured, with its numbers. It is evidence for a person to weigh, not proof of intent. Open a session to see where on its timeline each signal falls."),
    );
  };

  const stop = poll(
    async () => {
      try {
        const [devices, sessions] = await Promise.all([ctx.api.listLedgerDevices(), ctx.api.listLedgerSessions(deviceId)]);
        if (disposed) return;
        loaded = true;
        render(devices, sessions);
      } catch (err) {
        if (disposed) return;
        const el = failure(ctx, err, "ledger");
        if (el && !loaded) replace(body, el);
      }
    },
    () => 30_000,
  );
  return () => {
    disposed = true;
    stop();
  };
}
