import { HNS_PER_SEC, type ClientEvent, type Hns, type SessionDetail, type SessionLedgerDetail, type Watermark } from "../api/types";
import { openDeleteDialog } from "../components/deleteDialog";
import { DemoPlayer, HlsPlayer, type Player } from "../components/player";
import { Timeline } from "../components/timeline";
import { h, replace } from "../dom";
import { formatAgo, formatBytes, formatDateTime, formatEventTime, formatPercent } from "../lib/format";
import { formatSpan, ledgerMarks, signalLabel, signalSentence } from "../lib/ledger";
import { CELL_STYLES, countSegments, eventLabel, eventSegment, eventsIssues, markers, segmentsEnd, videoExpired } from "../lib/segments";
import { buildMediaMap, formatClock, formatDuration, formatTimecode, liveElapsed, normalizeSegments, resolveSeek, type MediaMap } from "../lib/time";
import { processedLine, watermarkFromSegments, watermarkTime } from "../lib/watermark";
import type { Cleanup, Ctx } from "../main";
import { failure, loading, poll, stateTag } from "./common";

const SEC = HNS_PER_SEC;

const list = (v: unknown): number[] => (Array.isArray(v) ? v.filter((x): x is number => typeof x === "number") : []);
const plural = (n: number, one: string, many = `${one}s`) => `${n} ${n === 1 ? one : many}`;

function eventDetail(e: ClientEvent): string | null {
  const d = e.detail;
  const text = (k: string) => (typeof d[k] === "string" && d[k] ? (d[k] as string) : null);
  switch (e.kind) {
    case "crash_recovered": {
      const salvaged = list(d["salvaged"]);
      const lost = list(d["lost"]);
      const dropped = d["bytes_dropped"];
      const parts: string[] = [];
      if (salvaged.length) parts.push(`${plural(salvaged.length, "partial segment")} cut to the last complete fragment (${salvaged.join(", ")})`);
      if (lost.length) parts.push(`${plural(lost.length, "segment")} with nothing playable (${lost.join(", ")})`);
      if (typeof dropped === "number" && dropped > 0) parts.push(`${formatBytes(dropped)} of torn data dropped`);
      return parts.length ? parts.join("; ").replace(/^./, (c) => c.toUpperCase()) + "." : null;
    }
    case "segment_lost":
      return [typeof d["index"] === "number" ? `Segment ${d["index"]}.` : null, text("reason")].filter(Boolean).join(" ") || null;
    case "events_lost": {
      // The recorder gave up the segment's events file: it was gone from
      // its disk for the whole grace period, so the video went up alone.
      const count = d["sealed_count"];
      const size = d["sealed_size"];
      const held = typeof count === "number" ? `${plural(count, "event")}${typeof size === "number" ? ` (${formatBytes(size)})` : ""} recorded for it` : "The events recorded for it";
      return [
        typeof d["index"] === "number" ? `Segment ${d["index"]}.` : null,
        `The events file was gone from the recorder's disk. ${held} were not uploaded; the video was.`,
      ]
        .filter(Boolean)
        .join(" ");
    }
    case "events_found":
      return typeof d["index"] === "number" ? `Segment ${d["index"]}. Its events file was back in time and was uploaded.` : null;
    case "segment_recovered":
      return typeof d["index"] === "number" ? `Segment ${d["index"]}. Its file was back before the loss was recorded here; it is uploaded.` : null;
    default:
      return text("message") ?? text("reason") ?? text("error");
  }
}

function fact(label: string, value: string | Node, cls = ""): HTMLElement[] {
  return [h("dt", null, label), h("dd", { class: cls }, value)];
}

/** Cheap change detector for polled session detail. */
function sessionSignature(d: SessionDetail, w: Watermark): string {
  const counts: Record<string, number> = {};
  for (const s of d.segments) counts[s.state] = (counts[s.state] ?? 0) + 1;
  const mark = [w.final_through, w.complete, w.stale, w.blocked_on?.state ?? "", w.blocked_on?.since ?? ""].join(",");
  return [d.state, d.segments.length, d.events.length, d.events_total, JSON.stringify(counts), d.last_heartbeat?.received_at ?? "", mark].join("|");
}

/** The highest segment index the server knows of, or null without any. */
function lastIndex(d: SessionDetail, w: Watermark): number | null {
  if (w.segment_count !== null) return w.segment_count > 0 ? w.segment_count - 1 : null;
  return d.segments.length ? d.segments[d.segments.length - 1].index : null;
}

export function mountSession(root: HTMLElement, ctx: Ctx, id: string, params: URLSearchParams): Cleanup {
  const head = h("div", { class: "page-head" }, h("a", { class: "back", href: "#/" }, "Sessions"), loading("session"));
  root.append(head);

  let player: Player | null = null;
  let timeline: Timeline | null = null;
  let detail: SessionDetail | null = null;
  let map: MediaMap = { ranges: [], playableEnd: 0, firstPending: null };
  let started = false;
  let stopPoll: () => void = () => {};
  let disposed = false;
  let signature = "";
  const startAt = Number(params.get("t"));

  const status = h("p", { class: "transport-status", role: "status", "aria-live": "polite" });
  const playBtn = h("button", { class: "key primary play", type: "button" }, "Play");
  const backBtn = h("button", { class: "key", type: "button", "aria-label": "Back 5 seconds" }, "Back 5 s");
  const fwdBtn = h("button", { class: "key", type: "button", "aria-label": "Forward 5 seconds" }, "Forward 5 s");
  const liveBtn = h("button", { class: "key live", type: "button", hidden: true }, "Go to live edge");
  const muteBtn = h("button", { class: "key quiet", type: "button", hidden: true }, "Mute");
  const fullBtn = h("button", { class: "key quiet", type: "button" }, "Full screen");
  const facts = h("aside", { class: "facts", "aria-label": "Session facts" });
  const ledgerPanel = h("section", { class: "ledger-panel", "aria-label": "Ledger" });
  let ledger: SessionLedgerDetail | null = null;
  const titleEl = h("h1", { class: "title" });
  const metaEl = h("div", { class: "session-meta" });

  const seek = (t: Hns) => {
    if (!player) return;
    const r = resolveSeek(map, t);
    const from = (x: Hns | null) => (x !== null ? ` Playing from ${formatClock(x)}.` : "");
    let target: Hns | null = null;
    let message = "";
    switch (r.kind) {
      case "ok":
        target = r.t;
        break;
      case "lost":
        target = r.t;
        message = `Lost segment ${r.index}: nothing playable survived.${from(r.t)}`;
        break;
      case "expired":
        target = r.t;
        message = `The video of segment ${r.index} was deleted when its retention period ended.${from(r.t)}`;
        break;
      case "hole":
        target = r.t;
        message = `Nothing was recorded at ${formatClock(t)}.${from(r.t)}`;
        break;
      case "pending":
        message =
          r.index !== null
            ? `${formatClock(t)} is not playable yet. Segment ${r.index} is not final, so the playlist stops at ${formatClock(map.playableEnd)}.`
            : `${formatClock(t)} has not been uploaded yet.`;
        break;
    }
    if (!fatalShown) status.textContent = message;
    if (target !== null && player.seek(target)) timeline?.setPlayhead(target);
    else timeline?.setPlayhead(player.time());
  };

  let fatalShown = false;
  // Permanent: once shown, no later status write replaces it. `reload` is
  // false when reloading cannot help (the browser cannot play at all).
  const fatal = (message: string, reload = true) => {
    if (fatalShown) return;
    fatalShown = true;
    status.setAttribute("role", "alert");
    if (reload) replace(status, message, " ", h("button", { class: "key", type: "button", onclick: () => location.reload() }, "Reload"));
    else replace(status, message);
  };

  const syncButtons = () => {
    if (!player) return;
    playBtn.textContent = player.playing() ? "Pause" : "Play";
    muteBtn.textContent = player.muted() ? "Unmute" : "Mute";
  };

  const build = (d: SessionDetail) => {
    const fps = d.meta.fps;
    timeline = new Timeline({
      loadEvents: (index) => ctx.api.segmentEvents(id, index),
      onSeek: seek,
      onEventsLoaded: () => (player instanceof DemoPlayer ? player.paint() : undefined),
    });
    const url = ctx.api.playlistUrl(d);
    player = url
      ? new HlsPlayer({
          url,
          token: () => ctx.api.token(),
          audio: d.meta.audio,
          onError: (m) => {
            if (!fatalShown) status.textContent = m;
          },
          onFatal: (m) => fatal(m),
          onUnsupported: (m) => fatal(m, false),
        })
      : new DemoPlayer(fps, (t) => timeline!.appAt(t));
    let atEnd = false;
    player.onTick(() => {
      const t = player!.time();
      timeline?.setPlayhead(t);
      syncButtons();
      // Say so when playback runs out, instead of silently stopping.
      const end = !player!.playing() && map.playableEnd > 0 && t >= map.playableEnd - SEC / 4;
      if (end && !atEnd && !fatalShown) {
        status.textContent =
          detail?.state === "recording"
            ? "That is the newest verified moment. More becomes playable as segments are verified."
            : "That is the end of the recording.";
      }
      atEnd = end;
    });
    muteBtn.hidden = !player.hasAudio;

    playBtn.addEventListener("click", () => (player!.playing() ? player!.pause() : player!.play()));
    backBtn.addEventListener("click", () => seek(Math.max(0, player!.time() - 5 * SEC)));
    fwdBtn.addEventListener("click", () => seek(player!.time() + 5 * SEC));
    liveBtn.addEventListener("click", () => {
      seek(Math.max(0, map.playableEnd - 2 * SEC));
      player!.play();
    });
    muteBtn.addEventListener("click", () => {
      player!.setMuted(!player!.muted());
      syncButtons();
    });
    fullBtn.addEventListener("click", () => {
      if (document.fullscreenElement) void document.exitFullscreen();
      else void player!.surface.requestFullscreen?.();
    });

    replace(
      head,
      h("a", { class: "back", href: "#/" }, "Sessions"),
      h("div", { class: "head-row" }, titleEl, metaEl),
    );
    root.append(
      h(
        "div",
        { class: "session-grid" },
        h(
          "div",
          { class: "stage" },
          player.el,
          h("div", { class: "transport", role: "group", "aria-label": "Playback" }, playBtn, backBtn, fwdBtn, liveBtn, h("span", { class: "spacer" }), muteBtn, fullBtn),
          status,
        ),
        facts,
        timeline.el,
        ledgerPanel,
      ),
    );
  };

  const update = (d: SessionDetail, w: Watermark) => {
    detail = d;
    const target = d.meta.segment_target_hns;
    const segments = normalizeSegments(d.segments, target);
    map = buildMediaMap(segments);
    const live = d.state === "recording";
    const known = segmentsEnd(segments);
    // A live session's tail is what the wall clock says has been recorded, but
    // never more than two segments past the last known one: a session stuck
    // in "recording" (recorder gone) must not grow forever.
    const elapsed = live ? liveElapsed(d.meta.started_at, Date.now(), known, target) : known;

    titleEl.textContent = d.meta.device_name;
    replace(
      metaEl,
      stateTag(d.state),
      h("span", null, `Started ${formatDateTime(d.meta.started_at)}`),
      h("span", null, formatDuration(elapsed)),
      h("span", null, d.meta.os_version),
      h("span", { class: "tc id", title: "Session id" }, d.meta.session_id),
    );
    liveBtn.hidden = !live;

    player!.setMap(map, live);
    timeline!.setData({
      segments,
      markers: markers(segments, d.events),
      end: elapsed,
      liveTailFrom: live ? known : null,
      playableEnd: map.playableEnd,
      processed: { t: watermarkTime(w, segments), label: processedLine(w, lastIndex(d, w)) },
      fps: d.meta.fps,
      segmentTarget: d.meta.segment_target_hns,
      ledger: ledger ? ledgerMarks(ledger.signals) : [],
    });
    renderLedger(d);

    if (!started) {
      started = true;
      const t = Number.isFinite(startAt) && startAt > 0 ? startAt * SEC : live ? Math.max(0, map.playableEnd - 20 * SEC) : 0;
      seek(Math.min(t, map.playableEnd));
    }
    renderFacts(d, segments, w);
  };

  const renderLedger = (d: SessionDetail) => {
    const l = ledger;
    const remove = ctx.api.demo
      ? null
      : h(
          "button",
          {
            class: "key quiet",
            type: "button",
            onclick: () => openDeleteDialog(ctx.api, { scope: "session", id: d.meta.session_id, name: `on ${d.meta.device_name}, started ${formatDateTime(d.meta.started_at)}` }),
          },
          "Delete session",
        );
    if (!l) {
      replace(
        ledgerPanel,
        h("h2", null, "Ledger"),
        h("p", { class: "muted" }, "Not assessed yet. A session enters the ledger once its first segments are verified, usually within two minutes."),
        remove ? h("div", { class: "ledger-actions" }, remove) : null,
      );
      return;
    }
    const reasons = Object.entries(l.rejected_by_reason).sort((a, b) => b[1] - a[1]);
    const span = (a: number, b: number) =>
      h("button", { class: "key quiet span-key tc", type: "button", onclick: () => seek(Math.round(a * SEC)), "aria-label": `Go to ${formatClock(a * SEC)}` }, `${formatClock(a * SEC)} to ${formatClock(b * SEC)}`);
    const MAX_SPANS = 6;
    replace(
      ledgerPanel,
      h("h2", null, "Ledger"),
      h(
        "dl",
        { class: "ledger-sums" },
        fact("Accepted", formatSpan(l.payable_seconds), "num"),
        l.adjusted_seconds ? fact("Of which adjusted by hand", formatSpan(l.adjusted_seconds), "num") : null,
        fact("Not accepted", reasons.length ? reasons.map(([k, v]) => `${signalLabel(k)} ${formatSpan(v)}`).join(", ") : "Nothing", "num"),
        fact("Pending", l.pending_seconds > 0 ? `${formatSpan(l.pending_seconds)} uploaded, not final yet` : "Nothing", "num"),
        l.assessed_at ? fact("Assessed", formatAgo(l.assessed_at)) : null,
      ),
      l.signals.length
        ? h(
            "ul",
            { class: "signals" },
            l.signals.map((g) =>
              h(
                "li",
                { class: "signal" },
                h("span", { class: `sw ${g.rejects ? "sw-rejected" : "sw-evidence"}`, "aria-hidden": "true" }),
                h(
                  "div",
                  null,
                  h("h3", { class: "signal-name" }, signalLabel(g.kind), g.rejects ? null : h("span", { class: "muted" }, " (evidence only)")),
                  h("p", null, signalSentence(g)),
                  g.spans.length
                    ? h("p", { class: "signal-spans" }, g.spans.slice(0, MAX_SPANS).map(([a, b]) => span(a, b)), g.spans.length > MAX_SPANS || g.spans_truncated ? h("span", { class: "muted small" }, "and more, marked on the timeline") : null)
                    : null,
                ),
              ),
            ),
          )
        : h("p", { class: "muted" }, l.deleted_at ? "This session's data was deleted; its totals are kept." : "No signals. Every assessed second was accepted."),
      l.entry_list.length
        ? h(
            "ol",
            { class: "entries", "aria-label": "Ledger entries, newest first" },
            l.entry_list.slice(0, 5).map((e) =>
              h(
                "li",
                null,
                h("span", { class: "num muted" }, formatDateTime(e.created_at)),
                " ",
                e.kind === "adjustment" ? "Adjusted by hand" : e.kind === "deletion" ? "Data deleted" : "Assessed",
                e.kind === "deletion" ? "" : `: ${e.accepted_delta_seconds >= 0 ? "+" : ""}${formatSpan(e.accepted_delta_seconds)}`,
                e.actor ? h("span", { class: "muted" }, ` by ${e.actor}${e.reason ? `, "${e.reason}"` : ""}`) : null,
              ),
            ),
          )
        : null,
      h("p", { class: "muted small" }, "A signal is a measurement with its numbers, for a person to weigh. It does not say why something happened."),
      remove ? h("div", { class: "ledger-actions" }, remove) : null,
    );
  };

  const renderFacts = (d: SessionDetail, segments: ReturnType<typeof normalizeSegments>, w: Watermark) => {
    const m = d.meta;
    const c = countSegments(segments);
    // A video retention deleted is not stored any more.
    const size = segments.reduce((a, s) => a + (videoExpired(s) ? 0 : s.size_bytes), 0);
    const swatch = (k: string) => h("span", { class: `sw sw-${k}`, "aria-hidden": "true" });
    const countRow = (k: string, label: string, n: number) => (n ? [h("dt", null, swatch(k), label), h("dd", { class: "num" }, String(n))] : []);
    const hb = d.last_heartbeat;
    const evs = [...d.events].sort((a, b) => a.client_event_id - b.client_event_id);
    const started = Date.parse(m.started_at);

    replace(
      facts,
      h(
        "section",
        null,
        h("h2", null, "Capture"),
        h(
          "dl",
          null,
          fact("Encoder", h("span", null, m.encoder_name, " ", h("span", { class: `badge ${m.hardware_encoder ? "badge-hw" : "badge-sw"}` }, m.hardware_encoder ? "Hardware" : "Software"))),
          fact("Frame", `${m.width} x ${m.height}, ${m.fps} fps, ${m.video_codec === "h264" ? "H.264" : m.video_codec === "hevc" ? "HEVC" : "AV1"}`, "num"),
          fact("Tracks", ["Video", m.audio ? "system audio" : null, m.input_events ? "input events" : null].filter(Boolean).join(", ")),
          fact("Segment length", `${m.segment_target_hns / SEC} s`, "num"),
        ),
      ),
      h(
        "section",
        null,
        h("h2", null, "Segments"),
        h("p", { class: "processed" }, `${processedLine(w, lastIndex(d, w))}.`),
        w.stale ? h("p", { class: "processed muted" }, "Nothing has been heard from the recorder for a while. The session stays open until it reports again.") : null,
        d.segments_truncated ? h("p", { class: "processed muted" }, `This session has more segments than one view loads. The first ${segments.length} are shown and counted here.`) : null,
        h(
          "dl",
          null,
          countRow("verified", CELL_STYLES.verified.label, c.verified),
          countRow("uploaded", "Verifying", c.uploaded),
          countRow("pending", "Uploading", c.pending),
          countRow("failed", "Failed, re-uploading", c.failed),
          countRow("lost", "Lost", c.lost),
          countRow("expired", "Video deleted by retention", c.expired),
          countRow("unknown", CELL_STYLES.unknown.label, c.unknown),
          countRow("recovered", "Recovered", c.recovered),
          // Segments whose input events are not simply there, by cause.
          // The reason for a missing file is in the client events below.
          eventsIssues(segments).flatMap((i) => fact(i.label, `${plural(i.indexes.length, "segment")} (${i.indexes.slice(0, 8).join(", ")}${i.indexes.length > 8 ? ", ..." : ""})`, "num")),
          fact("Stored", formatBytes(size), "num"),
          fact("Playable to", formatTimecode(map.playableEnd, m.fps), "tc"),
        ),
      ),
      hb && d.state === "recording"
        ? h(
            "section",
            null,
            h("h2", null, "Recorder"),
            h(
              "dl",
              null,
              fact("Heartbeat", hb.received_at ? formatAgo(hb.received_at) : "Unknown"),
              fact("Backlog", hb.backlog_segments ? `${hb.backlog_segments} segments, ${formatBytes(hb.backlog_bytes)}` : "Empty"),
              fact("Overhead", `CPU ${formatPercent(hb.cpu_percent)}, GPU ${formatPercent(hb.gpu_percent)}`, "num"),
            ),
          )
        : null,
      h(
        "section",
        null,
        h("h2", null, "Client events"),
        evs.length
          ? h(
              "ol",
              { class: "events" },
              evs.map((e) => {
                const detailText = eventDetail(e);
                const seg = eventSegment(e);
                return h(
                  "li",
                  { class: `event event-${e.kind.toLowerCase().replace(/[^a-z0-9_-]/g, "")}` },
                  // Local time the server received the event; events carry no
                  // session time.
                  h("span", { class: "event-time num", title: "Time the server received it" }, e.created_at ? formatEventTime(Date.parse(e.created_at), started) : "Unknown"),
                  h("span", { class: "event-label" }, eventLabel(e)),
                  detailText ? h("span", { class: "event-detail" }, detailText) : null,
                  seg !== null && !detailText
                    ? h("span", { class: "event-detail" }, `Segment ${seg}.`)
                    : null,
                );
              }),
            )
          : h("p", { class: "muted" }, "The recorder has not reported any events for this session."),
        d.events_total > evs.length ? h("p", { class: "muted" }, `Showing the newest ${evs.length} of ${d.events_total} events.`) : null,
      ),
    );
  };

  stopPoll = poll(
    async () => {
      try {
        // The watermark is an extra: if it cannot be had (an older server,
        // a hiccup), it is worked out from the segment list instead.
        // The ledger is an extra too: without it the panel says so.
        const [d, served, l] = await Promise.all([ctx.api.getSession(id), ctx.api.getWatermark(id).catch(() => null), ctx.api.getSessionLedger(id).catch(() => null)]);
        if (disposed) return;
        ledger = l;
        const w = served ?? watermarkFromSegments(d, d.segments, d.state === "recording" ? null : (d.segment_count ?? null));
        if (!timeline) build(d);
        // Skip the redraw when nothing changed, except to advance a live tail.
        const sig = `${sessionSignature(d, w)}|${l?.assessed_at ?? ""}|${l?.entry_list.length ?? 0}|${l?.payable_seconds ?? ""}`;
        if (sig === signature && d.state !== "recording") return;
        signature = sig;
        update(d, w);
      } catch (err) {
        if (disposed) return;
        const el = failure(ctx, err, "session");
        if (el && !detail) replace(head, h("a", { class: "back", href: "#/" }, "Sessions"), el);
      }
    },
    () => (detail?.state === "recording" ? 5000 : 60_000),
  );

  const onKey = (e: KeyboardEvent) => {
    if (!player || (e.target as HTMLElement).closest("input, textarea, [role=slider], button")) return;
    if (e.key === " " || e.key === "k") {
      e.preventDefault();
      if (player.playing()) player.pause();
      else player.play();
    }
  };
  document.addEventListener("keydown", onKey);

  return () => {
    disposed = true;
    stopPoll();
    document.removeEventListener("keydown", onKey);
    player?.destroy();
    timeline?.destroy();
  };
}
