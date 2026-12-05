import type { Device, DeviceList } from "../api/types";
import { h, replace } from "../dom";
import { formatAgo, formatBytes, formatPercent } from "../lib/format";
import { lagDetail, lagText } from "../lib/watermark";
import type { Cleanup, Ctx } from "../main";
import { failure, lamp, loading, notice, poll } from "./common";

/** A device is offline when its last heartbeat is older than this. */
export const OFFLINE_AFTER_MS = 45_000;

export function isOnline(d: Device, now = Date.now()): boolean {
  const seen = d.last_heartbeat?.received_at ?? null;
  return !!seen && now - new Date(seen).getTime() <= OFFLINE_AFTER_MS;
}

/** When a device was last heard from, in ms; 0 when never. */
function lastSeenMs(d: Device): number {
  const seen = d.last_heartbeat?.received_at ?? d.last_seen_at;
  const t = seen ? new Date(seen).getTime() : 0;
  return Number.isFinite(t) ? t : 0;
}

/**
 * The order devices are shown in: most recently heard from first, then
 * those never heard from, newest enrollment first. The server pages the
 * list in enrollment order, which never changes while it is being read;
 * the order for reading it is made here.
 */
export function byLastSeen(devices: Device[]): Device[] {
  return [...devices].sort((a, b) => lastSeenMs(b) - lastSeenMs(a) || b.created_at.localeCompare(a.created_at) || b.device_id.localeCompare(a.device_id));
}

/**
 * Step meter, same scale as the recorder window: 24 cells of 1 % each, amber
 * from 18 %. A recorder should stay well inside it; higher values clip.
 */
export function meter(label: string, pct: number): HTMLElement {
  const cells = 24;
  const lit = Math.min(cells, Math.round(pct));
  const m = h("span", { class: "meter", role: "img", "aria-label": `${label} ${formatPercent(pct)}` });
  for (let i = 0; i < cells; i++) m.append(h("span", { class: i < lit ? (i >= 18 ? "on hot" : "on") : "" }));
  return h("span", { class: "meter-row" }, h("span", { class: "lbl" }, label), m, h("span", { class: "num" }, formatPercent(pct)));
}

/** Shown when the fleet has more devices than the client read. */
export function truncatedNote(shown: number): string {
  return `There are more devices than one view loads. The ${shown} enrolled most recently are shown and counted here.`;
}

export function mountDevices(root: HTMLElement, ctx: Ctx): Cleanup {
  const sub = h("p", { class: "page-sub" });
  const cut = h("p", { class: "page-sub", hidden: true });
  const body = h("div", { class: "page-body" }, loading("devices"));
  root.append(h("div", { class: "page-head" }, h("h1", { class: "title" }, "Devices"), sub, cut), body);
  let loaded = false;
  let disposed = false;

  const render = (list: DeviceList) => {
    const now = Date.now();
    const devices = byLastSeen(list.devices);
    const online = devices.filter((d) => isOnline(d, now)).length;
    sub.textContent = devices.length ? `${online} of ${devices.length} online. Offline means no heartbeat for 45 seconds.` : "";
    // Same wording as a session with more segments than one view loads.
    cut.hidden = !list.truncated;
    cut.textContent = list.truncated ? truncatedNote(devices.length) : "";
    if (!devices.length) {
      replace(
        body,
        notice(
          "No devices enrolled",
          "Open the segcap recorder on a Windows machine, go to Settings, and enroll it with this server's address and the enrollment key (SEGCAP_ENROLL_KEY). It shows up here after its first heartbeat.",
        ),
      );
      return;
    }
    const rows = devices.map((d) => {
      const hb = d.last_heartbeat;
      const on = isOnline(d, now);
      const behind = lagDetail(d.watermark, now);
      const parked = hb?.parked ?? [];
      const refused = hb?.refused ?? [];
      const eventsLost = hb?.events_lost ?? [];
      const kept = hb?.lost_files_kept ?? [];
      const waiting = hb?.waiting_for_files ?? 0;
      return h(
        "tr",
        { class: on ? "row" : "row row-offline" },
        h("td", { class: "c-device" }, h("span", { class: "device-name" }, d.name), h("span", { class: "muted small" }, d.os_version)),
        h("td", { class: "c-status" }, h("span", { class: on && hb?.session_id ? "state state-recording" : "state" }, lamp(on ? (hb?.session_id ? "rec" : "online") : "offline"), on ? (hb?.session_id ? "Recording" : "Online") : "Offline")),
        h("td", { class: "c-hb num" }, hb?.received_at ? formatAgo(hb.received_at, now) : d.last_seen_at ? formatAgo(d.last_seen_at, now) : "Never"),
        h(
          "td",
          { class: "c-backlog num" },
          hb ? (hb.backlog_segments ? `${hb.backlog_segments} segments, ${formatBytes(hb.backlog_bytes)}` : "Empty") : "Unknown",
          parked.length
            ? h("span", { class: "muted small", title: parked.map((p) => `${p.session_id}: ${p.reason}`).join("\n") }, `${parked.length} ${parked.length === 1 ? "session" : "sessions"} parked: ${parked[0].reason}`)
            : null,
          refused.length
            ? h(
                "span",
                { class: "muted small", title: refused.map((r) => `${r.session_id} segment ${r.index}: ${r.reason}`).join("\n") },
                `${refused.length} ${refused.length === 1 ? "segment" : "segments"} refused: ${refused[0].reason}`,
              )
            : null,
          waiting ? h("span", { class: "muted small" }, `${waiting} ${waiting === 1 ? "segment waits" : "segments wait"} for a missing file`) : null,
          eventsLost.length
            ? h(
                "span",
                {
                  class: "muted small",
                  title: eventsLost.map((e) => `${e.session_id} segment ${e.index}: ${e.sealed_count} events lost${e.file_returned ? "; an events file is back on the device and kept" : ""}`).join("\n"),
                },
                `${eventsLost.length} ${eventsLost.length === 1 ? "segment" : "segments"} uploaded without input events`,
              )
            : null,
          kept.length
            ? h(
                "span",
                { class: "muted small", title: kept.map((k) => `${k.session_id} segment ${k.index}`).join("\n") },
                `${kept.length} lost ${kept.length === 1 ? "segment has its file" : "segments have their files"} back on the device, kept`,
              )
            : null,
        ),
        h("td", { class: "c-lag num" }, lagText(d.watermark), behind ? h("span", { class: "muted small" }, behind) : null),
        h("td", { class: "c-overhead" }, hb ? [meter("CPU", hb.cpu_percent), meter("GPU", hb.gpu_percent), on ? null : h("span", { class: "muted small" }, "Last reported")] : "Unknown"),
        h("td", { class: "c-encoder" }, hb?.encoder ?? "Unknown"),
        h("td", { class: "c-version num" }, hb?.app_version ?? "Unknown"),
      );
    });
    replace(
      body,
      h(
        "table",
        { class: "table devices" },
        h("caption", { class: "visually-hidden" }, "Enrolled devices"),
        h(
          "thead",
          null,
          h(
            "tr",
            null,
            ...["Device", "Status", "Last heartbeat", "Upload backlog", "Processing lag", "Overhead", "Encoder", "App version"].map((t, i) =>
              h("th", { scope: "col", class: ["c-device", "c-status", "c-hb", "c-backlog", "c-lag", "c-overhead", "c-encoder", "c-version"][i] }, t),
            ),
          ),
        ),
        h("tbody", null, rows),
      ),
    );
  };

  const stop = poll(
    async () => {
      try {
        const list = await ctx.api.listDevices();
        if (disposed) return;
        loaded = true;
        render(list);
      } catch (err) {
        if (disposed) return;
        const el = failure(ctx, err, "devices");
        if (el && !loaded) replace(body, el);
      }
    },
    () => 5000,
  );
  return () => {
    disposed = true;
    stop();
  };
}
