import { HNS_PER_SEC, type ClientEvent, type Hns, type SessionDetail } from "../api/types";
import { DemoPlayer, HlsPlayer, type Player } from "../components/player";
import { Timeline } from "../components/timeline";
import { h, replace } from "../dom";
import { formatAgo, formatBytes, formatDateTime, formatPercent, formatTime } from "../lib/format";
import { CELL_STYLES, countSegments, eventLabel, markers, segmentsEnd } from "../lib/segments";
import { buildMediaMap, formatClock, formatDuration, formatTimecode, normalizeSegments, type MediaMap } from "../lib/time";
import type { Cleanup, Ctx } from "../main";
import { failure, loading, poll, stateTag } from "./common";

const SEC = HNS_PER_SEC;

export function pausedSpans(events: readonly ClientEvent[], end: Hns): { start: Hns; end: Hns }[] {
  const out: { start: Hns; end: Hns }[] = [];
  let open: Hns | null = null;
  const timed = events
    .map((e) => ({ kind: e.kind, t: e.detail["t_hns"] }))
    .filter((e): e is { kind: string; t: number } => typeof e.t === "number")
    .sort((a, b) => a.t - b.t);
  for (const e of timed) {
    if (e.kind === "logging_paused" && open === null) open = e.t;
    if (e.kind === "logging_resumed" && open !== null) {
      out.push({ start: open, end: e.t });
      open = null;
    }
  }
  if (open !== null) out.push({ start: open, end });
  return out;
}

function eventDetail(e: ClientEvent): string | null {
  const d = e.detail;
  switch (e.kind) {
    case "crash_recovered": {
      const kept = d["kept_segments"];
      const rep = d["repaired_segments"];
      const parts: string[] = [];
      if (typeof kept === "number") parts.push(`kept ${kept} segments`);
      if (typeof rep === "number" && rep > 0) parts.push(`repaired ${rep} partial ${rep === 1 ? "segment" : "segments"}`);
      return parts.length ? parts.join(", ").replace(/^./, (c) => c.toUpperCase()) + "." : null;
    }
    case "segment_lost":
      return [typeof d["index"] === "number" ? `Segment ${d["index"]}.` : null, typeof d["reason"] === "string" ? d["reason"] : null].filter(Boolean).join(" ") || null;
    case "encoder_fallback":
      return typeof d["from"] === "string" ? `From ${d["from"]}.` : null;
    default:
      return null;
  }
}

function fact(label: string, value: string | Node, cls = ""): HTMLElement[] {
  return [h("dt", null, label), h("dd", { class: cls }, value)];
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
  const startAt = Number(params.get("t"));

  const status = h("p", { class: "transport-status", role: "status", "aria-live": "polite" });
  const playBtn = h("button", { class: "key primary play", type: "button" }, "Play");
  const backBtn = h("button", { class: "key", type: "button", "aria-label": "Back 5 seconds" }, "Back 5 s");
  const fwdBtn = h("button", { class: "key", type: "button", "aria-label": "Forward 5 seconds" }, "Forward 5 s");
  const liveBtn = h("button", { class: "key live", type: "button", hidden: true }, "Go to live edge");
  const muteBtn = h("button", { class: "key quiet", type: "button", hidden: true }, "Mute");
  const fullBtn = h("button", { class: "key quiet", type: "button" }, "Full screen");
  const facts = h("aside", { class: "facts", "aria-label": "Session facts" });
  const titleEl = h("h1", { class: "title" });
  const metaEl = h("div", { class: "session-meta" });

  const seek = (t: Hns) => {
    if (!player) return;
    if (!player.seek(t)) {
      const pending = map.firstPending;
      status.textContent =
        pending !== null
          ? `${formatClock(t)} is not playable yet. Segment ${pending} is not final, so the playlist stops at ${formatClock(map.playableEnd)}.`
          : `${formatClock(t)} has not been uploaded yet.`;
      timeline?.setPlayhead(player.time());
      return;
    }
    status.textContent = "";
    timeline?.setPlayhead(t);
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
    const url = ctx.api.playlistUrl(id);
    player = url
      ? new HlsPlayer({ url, token: () => ctx.api.token(), audio: d.meta.audio, onError: (m) => (status.textContent = m) })
      : new DemoPlayer(fps, (t) => timeline!.appAt(t));
    player.onTick(() => {
      timeline?.setPlayhead(player!.time());
      syncButtons();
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
      ),
    );
  };

  const update = (d: SessionDetail) => {
    detail = d;
    const segments = normalizeSegments(d.segments);
    map = buildMediaMap(segments);
    const live = d.state === "recording";
    const known = segmentsEnd(segments);
    const elapsed = live ? Math.max(known, (Date.now() - new Date(d.meta.started_at).getTime()) * 10_000) : known;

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
      paused: pausedSpans(d.events, elapsed),
      fps: d.meta.fps,
      segmentTarget: d.meta.segment_target_hns,
    });

    if (!started) {
      started = true;
      const t = Number.isFinite(startAt) && startAt > 0 ? startAt * SEC : live ? Math.max(0, map.playableEnd - 20 * SEC) : 0;
      seek(Math.min(t, map.playableEnd));
    }
    renderFacts(d, segments);
  };

  const renderFacts = (d: SessionDetail, segments: ReturnType<typeof normalizeSegments>) => {
    const m = d.meta;
    const c = countSegments(segments);
    const size = segments.reduce((a, s) => a + s.size_bytes, 0);
    const swatch = (k: string) => h("span", { class: `sw sw-${k}`, "aria-hidden": "true" });
    const countRow = (k: string, label: string, n: number) => (n ? [h("dt", null, swatch(k), label), h("dd", { class: "num" }, String(n))] : []);
    const hb = d.last_heartbeat;
    const evs = [...d.events].sort((a, b) => a.client_event_id - b.client_event_id);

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
        h(
          "dl",
          null,
          countRow("verified", CELL_STYLES.verified.label, c.verified),
          countRow("uploaded", "Verifying", c.uploaded),
          countRow("pending", "Uploading", c.uploading),
          countRow("failed", "Failed, re-uploading", c.failed),
          countRow("lost", "Lost", c.lost),
          countRow("recovered", "Recovered", c.recovered),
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
              fact("Heartbeat", formatAgo(hb.at)),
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
                const t = e.detail["t_hns"];
                const detailText = eventDetail(e);
                return h(
                  "li",
                  { class: `event event-${e.kind}` },
                  typeof t === "number"
                    ? h("span", { class: "tc event-time", title: "Session timecode" }, formatTimecode(t, m.fps))
                    : h("span", { class: "event-time event-wall", title: "Received by the server" }, formatTime(e.received_at)),
                  h("span", { class: "event-label" }, eventLabel(e)),
                  detailText ? h("span", { class: "event-detail" }, detailText) : null,
                );
              }),
            )
          : h("p", { class: "muted" }, "The recorder has not reported any events for this session."),
      ),
    );
  };

  stopPoll = poll(
    async () => {
      try {
        const d = await ctx.api.getSession(id);
        if (!timeline) build(d);
        update(d);
      } catch (err) {
        const el = failure(ctx, err, "session");
        if (el && !detail) replace(head, h("a", { class: "back", href: "#/" }, "Sessions"), el);
      }
    },
    () => (detail?.state === "recording" ? 3000 : 60_000),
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
    stopPoll();
    document.removeEventListener("keydown", onKey);
    player?.destroy();
    timeline?.destroy();
  };
}
