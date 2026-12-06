/**
 * The segment timeline: segments at true time scale, crash markers, the
 * playhead, and two synced lanes (input density, focused app). Drawn on a
 * canvas; exposed to keyboard and assistive tech as a slider.
 */
import { HNS_PER_SEC, type Hns, type InputEvent, type SegmentRow } from "../api/types";
import { cssVar, h } from "../dom";
import { appLabel, appTint, bucketDensity, focusRuns, type FocusRun } from "../lib/density";
import { cellStyle, segmentLabel, videoExpired, type CellTone, type Marker } from "../lib/segments";
import { formatClock, formatTimecode, segmentAt } from "../lib/time";

const SEC = HNS_PER_SEC;
/** In whole-session view, events load this far either side of the playhead. */
const LOAD_AROUND = 120 * HNS_PER_SEC;

/** Index of the first segment that ends after t (segments sorted by start). */
function firstEndingAfter(segs: readonly SegmentRow[], t: Hns): number {
  let lo = 0;
  let hi = segs.length;
  while (lo < hi) {
    const mid = (lo + hi) >> 1;
    if (segs[mid].start_hns + segs[mid].duration_hns < t) lo = mid + 1;
    else hi = mid;
  }
  return lo;
}
const plural = (n: number, word: string) => `${n} ${word}${n === 1 ? "" : "s"}`;

export interface TimelineData {
  /** Normalized (see normalizeSegments), sorted by index. */
  segments: SegmentRow[];
  markers: Marker[];
  /** Session extent on the session clock, including the live tail. */
  end: Hns;
  /** Where the not-yet-uploaded live tail starts, or null when not recording. */
  liveTailFrom: Hns | null;
  /** End of the playable prefix (the HLS playlist). */
  playableEnd: Hns;
  /**
   * The server's processed watermark: every segment before `t` is verified
   * or lost. `label` is the sentence that says so. null when not known.
   */
  processed: { t: Hns; label: string } | null;
  fps: number;
  segmentTarget: Hns;
  /**
   * Stretches the ledger has a signal for. Rejected time is drawn
   * hatched in an outline, evidence-only stretches as an empty outline.
   * The lane is there only when there is something to show.
   */
  ledger?: { start: Hns; end: Hns; kind: string; rejects: boolean }[];
}

export interface TimelineOptions {
  loadEvents(index: number): Promise<InputEvent[]>;
  onSeek(t: Hns): void;
  /** Called after a segment's events arrive (focus runs may have changed). */
  onEventsLoaded?(): void;
}

type Zoom = "all" | 300 | 60;

/** Keys per second that fill the upper half of the input lane. */
const KEY_SCALE = 8;
/** Clicks per second that fill the lower half. */
const CLICK_SCALE = 4;

interface Layout {
  width: number;
  height: number;
  gutter: number;
  plotX: number;
  plotW: number;
  narrow: boolean;
  ruler: [number, number];
  seg: [number, number];
  input: [number, number];
  app: [number, number];
  ledger: [number, number] | null;
}

const toneColor = (P: Palette, tone: CellTone): string => (tone === "cobalt" ? P.cobalt : tone === "faint" ? P.faint : P.ink);

interface Palette {
  ink: string;
  muted: string;
  faint: string;
  rule: string;
  hatch: string;
  cobalt: string;
  amber: string;
  tally: string;
  panel: string;
  apps: string[];
  appInk: string;
}

export class Timeline {
  readonly el: HTMLElement;
  private canvas = h("canvas", { class: "tl-canvas" });
  private wrap: HTMLElement;
  private tip = h("div", { class: "tl-tip", role: "presentation", hidden: true });
  private readout = h("span", { class: "tl-readout tc" });
  private total = h("span", { class: "tl-total" });
  private legendNote = h("p", { class: "tl-note" });
  private zoomButtons = new Map<Zoom, HTMLButtonElement>();

  private data: TimelineData | null = null;
  private playhead: Hns = 0;
  private zoom: Zoom = "all";
  private viewStart: Hns = 0;
  private follow = true;
  private layout: Layout | null = null;
  private palette: Palette | null = null;
  private frame = 0;
  private hoverX: number | null = null;
  private scrubbing = false;

  // Lazy events
  /** Focus runs per loaded segment. Raw events are not kept. */
  private loaded = new Map<number, FocusRun[]>();
  private inflight = new Set<number>();
  private failedAt = new Map<number, number>();
  private queue = new Set<number>();
  private byIndex = new Map<number, SegmentRow>();
  private dataVersion = 0;
  private windowKey = "";
  private destroyed = false;
  private keys = new Uint16Array(0);
  private clicks = new Uint16Array(0);
  private covered = new Uint8Array(0);
  private runs: FocusRun[] = [];
  private runsDirty = false;
  /** `input_logging` switches per loaded segment, and the derived paused spans. */
  private switches = new Map<number, { t: Hns; enabled: boolean }[]>();
  private paused: { start: Hns; end: Hns }[] = [];

  private ro: ResizeObserver;
  private mq = matchMedia("(prefers-color-scheme: dark)");
  private onScheme = () => {
    this.palette = null;
    this.draw();
  };

  constructor(private readonly opts: TimelineOptions) {
    const zoomGroup = h("div", { class: "seg-buttons", role: "group", "aria-label": "Timeline zoom" });
    for (const [z, label] of [
      ["all", "Whole session"],
      [300, "5 min"],
      [60, "1 min"],
    ] as [Zoom, string][]) {
      const b = h("button", { class: "key", type: "button", "aria-pressed": "false", onclick: () => this.setZoom(z) }, label);
      this.zoomButtons.set(z, b);
      zoomGroup.append(b);
    }
    this.wrap = h(
      "div",
      {
        class: "tl-plot",
        role: "slider",
        tabindex: "0",
        "aria-label": "Session timeline. Arrow keys move one second, Page keys one segment.",
        "aria-valuemin": "0",
      },
      this.canvas,
      this.tip,
    );
    this.el = h(
      "section",
      { class: "tl", "aria-label": "Segment timeline" },
      h("div", { class: "tl-bar" }, h("span", { class: "lbl" }, "View"), zoomGroup, h("span", { class: "tl-time" }, this.readout, this.total)),
      this.wrap,
      h("div", { class: "tl-foot" }, this.legend(), this.legendNote),
    );

    this.wrap.addEventListener("pointerdown", this.onPointerDown);
    this.wrap.addEventListener("pointermove", this.onPointerMove);
    this.wrap.addEventListener("pointerup", this.onPointerUp);
    this.wrap.addEventListener("pointercancel", this.onPointerUp);
    this.wrap.addEventListener("pointerleave", () => {
      this.hoverX = null;
      this.tip.hidden = true;
      this.draw();
    });
    this.wrap.addEventListener("wheel", this.onWheel, { passive: false });
    this.wrap.addEventListener("keydown", this.onKey);
    this.ro = new ResizeObserver(() => {
      this.layout = null;
      this.draw();
    });
    this.ro.observe(this.wrap);
    this.mq.addEventListener("change", this.onScheme);
    void document.fonts?.ready.then(() => this.draw());
    this.setZoom(innerWidth < 640 ? 300 : "all");
  }

  destroy(): void {
    this.destroyed = true;
    this.queue.clear();
    this.ro.disconnect();
    this.mq.removeEventListener("change", this.onScheme);
    cancelAnimationFrame(this.frame);
  }

  setData(d: TimelineData): void {
    const prevEnd = this.data?.end ?? 0;
    // The ledger lane comes and goes with its data.
    if (!!this.data?.ledger?.length !== !!d.ledger?.length) this.layout = null;
    this.data = d;
    this.byIndex = new Map(d.segments.map((s) => [s.index, s]));
    this.dataVersion++;
    const secs = Math.ceil(d.end / SEC) + 1;
    if (secs > this.keys.length) {
      const grow = <T extends Uint16Array | Uint8Array>(a: T, n: number): T => {
        const b = new (a.constructor as new (n: number) => T)(n);
        b.set(a);
        return b;
      };
      const n = Math.max(secs, Math.ceil(this.keys.length * 1.25));
      this.keys = grow(this.keys, n);
      this.clicks = grow(this.clicks, n);
      this.covered = grow(this.covered, n);
    }
    if (d.end !== prevEnd) this.runsDirty = true;
    this.total.textContent = ` of ${formatClock(d.end)}`;
    this.wrap.setAttribute("aria-valuemax", String(Math.floor(d.end / SEC)));
    this.updateNote();
    this.draw();
  }

  setPlayhead(t: Hns): void {
    this.playhead = t;
    this.draw();
  }

  /* ------------------------------------------------------------ */

  private legend(): HTMLElement {
    const item = (cls: string, label: string) => h("li", { "data-k": cls }, h("span", { class: `sw sw-${cls}`, "aria-hidden": "true" }), label);
    return h(
      "ul",
      { class: "tl-legend", "aria-label": "Legend" },
      item("verified", "Verified"),
      item("uploaded", "Uploaded, verifying"),
      item("pending", "Uploading"),
      item("waiting", "Not playable yet"),
      item("failed", "Failed verification, re-uploading"),
      item("lost", "Lost"),
      item("expired", "Video deleted by retention"),
      item("unknown", "Unknown"),
      item("recovered", "Recovered after crash"),
      item("processed", "Processed through here"),
      item("rec", "Recording"),
      item("rejected", "Not accepted by the ledger"),
      item("evidence", "Ledger signal, time accepted"),
    );
  }

  private updateNote(): void {
    const d = this.data;
    if (!d) return;
    // The legend lists only what this session's timeline actually shows.
    const known = d.segments.length ? d.segments[d.segments.length - 1].start_hns + d.segments[d.segments.length - 1].duration_hns : 0;
    const present = new Set<string>(d.segments.map((s) => s.state));
    if (d.segments.some((s) => s.recovered)) present.add("recovered");
    const expired = d.segments.filter(videoExpired);
    if (expired.length) present.add("expired");
    if (d.segments.some((s) => s.state === "verified" && s.start_hns >= d.playableEnd)) present.add("waiting");
    if (d.liveTailFrom !== null) present.add("rec");
    // The mark is only worth a legend entry while something is still behind it.
    if (d.processed && d.processed.t < known) present.add("processed");
    present.add("verified");
    if (d.ledger?.some((m) => m.rejects)) present.add("rejected");
    if (d.ledger?.some((m) => !m.rejects)) present.add("evidence");
    for (const li of this.el.querySelectorAll<HTMLElement>(".tl-legend li")) li.hidden = !present.has(li.dataset.k ?? "");
    const lost = d.segments.filter((s) => s.state === "lost");
    const lostTime = lost.reduce((a, s) => a + s.duration_hns, 0);
    const parts: string[] = [];
    if (lost.length) parts.push(`${lost.length} lost ${lost.length === 1 ? "segment" : "segments"} (${(lostTime / SEC).toFixed(1)} s missing)`);
    if (expired.length) parts.push(`${expired.length} ${expired.length === 1 ? "segment" : "segments"} past retention (video deleted, ${formatClock(expired.reduce((a, s) => a + s.duration_hns, 0))} not playable)`);
    const rec = d.segments.filter((s) => s.recovered).length;
    if (rec) parts.push(`${rec} recovered after a crash`);
    if (d.playableEnd < known) parts.push(`playable to ${formatClock(d.playableEnd)}; later segments are still being verified`);
    else if (d.segments.length) parts.push(`playable to ${formatClock(d.playableEnd)}`);
    let summary = parts.length ? parts.join(", ").replace(/^./, (c) => c.toUpperCase()) + ". " : "";
    if (d.processed) summary += `${d.processed.label}. `;
    const lanes = this.zoom === "all" ? "Input and app lanes fill in two minutes either side of the playhead; zoom in to load a range." : "";
    this.legendNote.textContent = summary + lanes;
  }

  private setZoom(z: Zoom): void {
    this.zoom = z;
    this.follow = true;
    for (const [k, b] of this.zoomButtons) b.setAttribute("aria-pressed", String(k === z));
    this.updateNote();
    this.draw();
  }

  private viewSpan(): Hns {
    const end = this.data?.end ?? 0;
    // A little room after the end so the live edge and end markers are not cut.
    if (this.zoom === "all") return Math.max(end * 1.015, 10 * SEC);
    return Math.min(this.zoom * SEC, Math.max(end, 10 * SEC));
  }

  private updateView(): void {
    const end = this.data?.end ?? 0;
    const span = this.viewSpan();
    if (this.zoom === "all") {
      this.viewStart = 0;
      return;
    }
    if (this.follow) {
      const rel = (this.playhead - this.viewStart) / span;
      if (rel < 0.04 || rel > 0.96) this.viewStart = this.playhead - span * 0.25;
    }
    this.viewStart = Math.max(0, Math.min(this.viewStart, Math.max(0, end - span)));
  }

  private computeLayout(): Layout {
    const width = this.wrap.clientWidth;
    const narrow = width < 560;
    const gutter = narrow ? 0 : 84;
    const label = narrow ? 16 : 0;
    let y = 0;
    const lane = (hgt: number, withLabel = true): [number, number] => {
      if (withLabel) y += label;
      const r: [number, number] = [y, y + hgt];
      y += hgt;
      return r;
    };
    const ruler = lane(22, false);
    y += 4;
    const seg = lane(narrow ? 30 : 36);
    y += 10;
    const input = lane(narrow ? 40 : 48);
    y += 8;
    const app = lane(22);
    let ledger: [number, number] | null = null;
    if (this.data?.ledger?.length) {
      y += 8;
      ledger = lane(14);
    }
    y += 4;
    return { width, height: y, gutter, plotX: gutter, plotW: Math.max(10, width - gutter - 2), narrow, ruler, seg, input, app, ledger };
  }

  private readPalette(): Palette {
    return {
      ink: cssVar("--ink"),
      muted: cssVar("--ink-muted"),
      faint: cssVar("--ink-faint"),
      rule: cssVar("--rule"),
      hatch: cssVar("--hatch"),
      cobalt: cssVar("--cobalt"),
      amber: cssVar("--amber"),
      tally: cssVar("--tally"),
      panel: cssVar("--panel"),
      apps: [1, 2, 3, 4, 5, 6].map((i) => cssVar(`--app-${i}`)),
      appInk: cssVar("--app-ink"),
    };
  }

  private x(t: Hns): number {
    const L = this.layout!;
    return L.plotX + ((t - this.viewStart) / this.viewSpan()) * L.plotW;
  }

  private tAt(px: number): Hns {
    const L = this.layout!;
    return this.viewStart + ((px - L.plotX) / L.plotW) * this.viewSpan();
  }

  draw(): void {
    if (this.frame) return;
    this.frame = requestAnimationFrame(() => {
      this.frame = 0;
      this.render();
    });
  }

  private render(): void {
    const d = this.data;
    if (!this.layout) this.layout = this.computeLayout();
    if (!this.palette) this.palette = this.readPalette();
    const L = this.layout;
    const P = this.palette;
    const dpr = window.devicePixelRatio || 1;
    if (this.canvas.width !== Math.round(L.width * dpr) || this.canvas.height !== Math.round(L.height * dpr)) {
      this.canvas.width = Math.round(L.width * dpr);
      this.canvas.height = Math.round(L.height * dpr);
      this.canvas.style.height = `${L.height}px`;
    }
    const c = this.canvas.getContext("2d")!;
    c.setTransform(dpr, 0, 0, dpr, 0, 0);
    c.clearRect(0, 0, L.width, L.height);
    this.updateView();

    this.readout.textContent = formatTimecode(this.playhead, d?.fps ?? 30);
    this.updateAria();
    if (!d) return;

    this.drawLabels(c, L, P);
    c.save();
    c.beginPath();
    c.rect(L.plotX, 0, L.plotW, L.height);
    c.clip();
    this.drawRuler(c, L, P);
    this.drawSegments(c, L, P, d);
    this.drawInput(c, L, P);
    this.drawApps(c, L, P);
    this.drawLedger(c, L, P, d);
    this.drawMarkers(c, L, P, d);
    this.drawPlayhead(c, L, P);
    if (this.hoverX !== null && !this.scrubbing) {
      c.fillStyle = P.faint;
      c.fillRect(Math.round(this.hoverX), L.seg[0], 1, (L.ledger ?? L.app)[1] - L.seg[0]);
    }
    c.restore();
    this.requestVisibleEvents(d);
  }

  private labelFont(px: number) {
    return `560 ${px}px "Archivo Variable", "Segoe UI", sans-serif`;
  }

  private drawLabels(c: CanvasRenderingContext2D, L: Layout, P: Palette) {
    const labels: [string, [number, number]][] = [
      ["Segments", L.seg],
      ["Input", L.input],
      ["Focused app", L.app],
    ];
    if (L.ledger) labels.push(["Ledger", L.ledger]);
    c.fillStyle = P.muted;
    c.textBaseline = "middle";
    (c as CanvasRenderingContext2D & { fontStretch?: string }).fontStretch = "condensed";
    c.font = this.labelFont(L.narrow ? 12 : 13);
    for (const [text, [y0, y1]] of labels) {
      if (L.narrow) c.fillText(text, 0, y0 - 8);
      else c.fillText(text, 0, (y0 + y1) / 2);
    }
    if (!L.narrow) {
      c.font = this.labelFont(11);
      c.fillStyle = P.muted;
      c.fillText("keys", 0, L.input[0] + 8);
      c.fillText("clicks", 0, L.input[1] - 7);
    }
    (c as CanvasRenderingContext2D & { fontStretch?: string }).fontStretch = "normal";
  }

  private drawRuler(c: CanvasRenderingContext2D, L: Layout, P: Palette) {
    const span = this.viewSpan();
    const pxPerSec = L.plotW / (span / SEC);
    const steps = [1, 2, 5, 10, 15, 30, 60, 120, 300, 600, 900, 1800, 3600, 7200];
    const step = steps.find((s) => s * pxPerSec >= (L.narrow ? 64 : 84)) ?? 7200;
    const minor = step / 5;
    const [y0, y1] = L.ruler;
    c.fillStyle = P.rule;
    c.fillRect(L.plotX, y1 - 1, L.plotW, 1);
    const t0 = Math.floor(this.viewStart / SEC / minor) * minor;
    const tEnd = (this.viewStart + span) / SEC;
    c.font = `500 11px "Martian Mono Variable", Consolas, monospace`;
    c.textBaseline = "alphabetic";
    const crashX = (this.data?.markers ?? []).filter((m) => m.kind === "crash").map((m) => this.x(m.t));
    for (let s = t0; s <= tEnd; s += minor) {
      const x = Math.round(this.x(s * SEC)) + 0.5;
      const major = Math.abs(s / step - Math.round(s / step)) < 1e-6;
      if (major) {
        c.fillStyle = P.muted;
        c.fillRect(x - 0.5, y0 + 4, 1, y1 - y0 - 4);
        const label = formatClock(s * SEC);
        const right = x + 4 + c.measureText(label).width;
        // Skip labels that would run off the plot or under a crash flag.
        const clash = crashX.some((m) => m > x - 8 && m < right + 8);
        if (right <= L.plotX + L.plotW && !clash) c.fillText(label, x + 4, y0 + 13);
      } else if (minor * pxPerSec >= 6) {
        c.fillStyle = P.rule;
        c.fillRect(x - 0.5, y1 - 5, 1, 4);
      }
    }
  }

  private visibleSegments(d: TimelineData): SegmentRow[] {
    const a = this.viewStart;
    const b = this.viewStart + this.viewSpan();
    const out: SegmentRow[] = [];
    for (let i = firstEndingAfter(d.segments, a); i < d.segments.length && d.segments[i].start_hns <= b; i++) out.push(d.segments[i]);
    return out;
  }

  private drawSegments(c: CanvasRenderingContext2D, L: Layout, P: Palette, d: TimelineData) {
    const [y0, y1] = L.seg;
    const hgt = y1 - y0;
    for (const s of this.visibleSegments(d)) {
      const xa = this.x(s.start_hns);
      const xb = this.x(s.start_hns + s.duration_hns);
      const w = xb - xa;
      const gap = w >= 3 ? 1 : 0;
      const cx = Math.round(xa);
      const cw = Math.max(1, Math.round(xb) - cx - gap);
      const style = cellStyle(s);
      const waiting = s.state === "verified" && s.start_hns >= d.playableEnd;

      if (style.hatch) {
        // A lost segment is a hatched gap with no cell. An expired one
        // keeps the outline of its cell around the hatch.
        this.hatch(c, cx, y0, Math.max(2, style.outline ? cw : cw + gap), hgt, P.hatch);
        if (!style.outline) continue;
      }
      if (style.fill > 0) {
        c.globalAlpha = waiting ? 0.42 : 1;
        c.fillStyle = toneColor(P, style.tone);
        const fh = Math.round(hgt * style.fill);
        c.fillRect(cx, y1 - fh, cw, fh);
        c.globalAlpha = 1;
      }
      if (style.outline && cw >= 3) {
        c.strokeStyle = toneColor(P, style.tone);
        c.lineWidth = 1;
        c.strokeRect(cx + 0.5, y0 + 0.5, cw - 1, hgt - 1);
      }
      if (style.crossed) {
        c.strokeStyle = P.ink;
        c.beginPath();
        c.moveTo(cx, y0);
        c.lineTo(cx + cw, y1);
        c.moveTo(cx + cw, y0);
        c.lineTo(cx, y1);
        c.stroke();
      }
      if (s.recovered) {
        c.fillStyle = P.amber;
        c.fillRect(cx, y1 + 1, cw, 3);
        const mid = cx + cw / 2;
        c.beginPath();
        c.moveTo(mid - 5, y0 - 4);
        c.lineTo(mid + 5, y0 - 4);
        c.lineTo(mid, y0 + 3);
        c.closePath();
        c.fill();
      }
    }
    // Segments that exist but are not in the playlist yet: dashed bracket under the lane.
    const known = d.segments.length ? d.segments[d.segments.length - 1].start_hns + d.segments[d.segments.length - 1].duration_hns : 0;
    if (known > d.playableEnd) {
      const xa = Math.max(L.plotX, this.x(d.playableEnd));
      const xb = Math.min(L.plotX + L.plotW, this.x(known));
      c.strokeStyle = P.muted;
      c.setLineDash([3, 3]);
      c.beginPath();
      c.moveTo(xa, y1 + 6.5);
      c.lineTo(xb, y1 + 6.5);
      c.stroke();
      c.setLineDash([]);
    }
    // The processed watermark: an ink tick through the lane with its foot
    // on the bracket line, the same mark the ruler uses for events.
    if (d.processed && d.processed.t < known) {
      const x = Math.round(this.x(d.processed.t));
      if (x >= L.plotX - 2 && x <= L.plotX + L.plotW + 2) {
        c.fillStyle = P.ink;
        c.fillRect(x, y0 - 3, 1, hgt + 10);
        c.fillRect(x - 2, y1 + 6, 5, 2);
      }
    }
    if (d.liveTailFrom !== null && d.end > d.liveTailFrom) {
      const xa = Math.round(this.x(d.liveTailFrom));
      const xb = Math.round(this.x(d.end));
      c.globalAlpha = 0.28;
      c.fillStyle = P.tally;
      c.fillRect(xa, y0, Math.max(1, xb - xa), hgt);
      c.globalAlpha = 1;
      c.fillRect(xb - 2, y0, 2, hgt);
    }
  }

  private hatch(c: CanvasRenderingContext2D, x: number, y: number, w: number, hgt: number, color: string) {
    c.save();
    c.beginPath();
    c.rect(x, y, w, hgt);
    c.clip();
    c.strokeStyle = color;
    c.lineWidth = 1;
    c.beginPath();
    for (let i = -hgt; i < w + hgt; i += 5) {
      c.moveTo(x + i, y + hgt);
      c.lineTo(x + i + hgt, y);
    }
    c.stroke();
    c.fillStyle = color;
    c.fillRect(x, y, Math.min(w, 1), hgt);
    c.fillRect(x + w - 1, y, 1, hgt);
    c.restore();
  }

  private drawInput(c: CanvasRenderingContext2D, L: Layout, P: Palette) {
    const [y0, y1] = L.input;
    const mid = Math.round((y0 + y1) / 2);
    const half = mid - y0 - 1;
    c.fillStyle = P.rule;
    c.fillRect(L.plotX, mid, L.plotW, 1);

    if (this.runsDirty) this.rebuildRuns();
    for (const p of this.paused) {
      const xa = this.x(p.start);
      const xb = this.x(p.end);
      if (xb < L.plotX || xa > L.plotX + L.plotW) continue;
      this.hatch(c, xa, y0, xb - xa, y1 - y0, P.rule);
      if (xb - xa > 130) {
        c.fillStyle = P.muted;
        c.font = this.labelFont(12);
        c.textBaseline = "middle";
        c.fillText("Input logging paused", Math.max(xa, L.plotX) + 6, y0 + 9);
      }
    }

    const span = this.viewSpan();
    const pxPerSec = L.plotW / (span / SEC);
    const n = this.keys.length;
    const bar = (x: number, w: number, k: number, cl: number) => {
      if (k > 0) {
        const hh = Math.max(1, Math.round(Math.min(1, k / KEY_SCALE) * half));
        c.fillStyle = P.muted;
        c.fillRect(x, mid - hh, w, hh);
      }
      if (cl > 0) {
        const hh = Math.max(1, Math.round(Math.min(1, cl / CLICK_SCALE) * half));
        c.fillStyle = P.cobalt;
        c.fillRect(x, mid + 1, w, hh);
      }
    };
    if (pxPerSec >= 1) {
      const s0 = Math.max(0, Math.floor(this.viewStart / SEC));
      const s1 = Math.min(n, Math.ceil((this.viewStart + span) / SEC));
      const w = Math.max(1, Math.floor(pxPerSec) - (pxPerSec >= 3 ? 1 : 0));
      for (let s = s0; s < s1; s++) if (this.covered[s]) bar(Math.round(this.x(s * SEC)), w, this.keys[s], this.clicks[s]);
    } else {
      // Several seconds per pixel: draw the mean rate of each column.
      for (let px = 0; px < L.plotW; px++) {
        const a = Math.floor(this.tAt(L.plotX + px) / SEC);
        const b = Math.max(a + 1, Math.floor(this.tAt(L.plotX + px + 1) / SEC));
        let k = 0;
        let cl = 0;
        let m = 0;
        for (let s = Math.max(0, a); s < Math.min(n, b); s++) {
          if (!this.covered[s]) continue;
          k += this.keys[s];
          cl += this.clicks[s];
          m++;
        }
        if (m) bar(L.plotX + px, 1, k / m, cl / m);
      }
    }
  }

  private drawApps(c: CanvasRenderingContext2D, L: Layout, P: Palette) {
    if (this.runsDirty) this.rebuildRuns();
    const [y0, y1] = L.app;
    c.font = this.labelFont(12);
    c.textBaseline = "middle";
    for (const r of this.runs) {
      const xa = Math.round(this.x(r.start));
      const xb = Math.round(this.x(r.end));
      if (xb < L.plotX || xa > L.plotX + L.plotW) continue;
      const w = Math.max(1, xb - xa - 1);
      c.fillStyle = P.apps[appTint(r.app)];
      c.fillRect(xa, y0, w, y1 - y0);
      const label = appLabel(r.app);
      const vx = Math.max(xa, L.plotX) + 6;
      const room = xa + w - vx - 4;
      if (room > 24) {
        c.save();
        c.beginPath();
        c.rect(vx, y0, room, y1 - y0);
        c.clip();
        c.fillStyle = P.appInk;
        c.fillText(label, vx, (y0 + y1) / 2 + 0.5);
        c.restore();
      }
    }
  }

  /** Signal stretches: hatched in an outline when rejected, an empty outline when evidence only. */
  private drawLedger(c: CanvasRenderingContext2D, L: Layout, P: Palette, d: TimelineData) {
    if (!L.ledger || !d.ledger) return;
    const [y0, y1] = L.ledger;
    for (const m of d.ledger) {
      const xa = Math.round(this.x(m.start));
      const xb = Math.max(xa + 2, Math.round(this.x(m.end)));
      if (xb < L.plotX || xa > L.plotX + L.plotW) continue;
      if (m.rejects) this.hatch(c, xa, y0, xb - xa, y1 - y0, P.ink);
      c.strokeStyle = m.rejects ? P.ink : P.amber;
      c.lineWidth = 1;
      c.strokeRect(xa + 0.5, y0 + 0.5, xb - xa - 1, y1 - y0 - 1);
    }
  }

  private drawMarkers(c: CanvasRenderingContext2D, L: Layout, P: Palette, d: TimelineData) {
    for (const m of d.markers) {
      const x = Math.round(this.x(m.t));
      if (x < L.plotX - 6 || x > L.plotX + L.plotW + 6) continue;
      if (m.kind === "crash") {
        c.fillStyle = P.amber;
        c.fillRect(x - 1, L.ruler[1] - 6, 2, L.app[1] - L.ruler[1] + 6);
        c.beginPath();
        c.moveTo(x - 6, L.ruler[0] + 2);
        c.lineTo(x + 6, L.ruler[0] + 2);
        c.lineTo(x, L.ruler[0] + 11);
        c.closePath();
        c.fill();
      } else {
        c.fillStyle = P.ink;
        c.fillRect(x, L.ruler[1] - 8, 1, 8);
        c.fillRect(x - 2, L.ruler[1] - 9, 5, 2);
      }
    }
  }

  private drawPlayhead(c: CanvasRenderingContext2D, L: Layout, P: Palette) {
    const x = Math.round(this.x(this.playhead));
    if (x < L.plotX - 2 || x > L.plotX + L.plotW + 2) return;
    c.fillStyle = P.cobalt;
    c.fillRect(x - 1, L.ruler[0], 2, L.app[1] - L.ruler[0]);
    c.beginPath();
    c.moveTo(x - 5, L.ruler[0]);
    c.lineTo(x + 5, L.ruler[0]);
    c.lineTo(x + 5, L.ruler[0] + 5);
    c.lineTo(x, L.ruler[0] + 10);
    c.lineTo(x - 5, L.ruler[0] + 5);
    c.closePath();
    c.fill();
  }

  /* ------------------------------------------------------------ */
  /* Lazy event loading                                            */
  /* ------------------------------------------------------------ */

  /**
   * Which time range to load events for: the visible window when zoomed to
   * 5 minutes or tighter, otherwise about two minutes either side of the
   * playhead. Recomputed only when that range (in whole seconds) changes.
   */
  private requestVisibleEvents(d: TimelineData) {
    // While scrubbing the window moves every frame; load once on release.
    if (this.scrubbing) return;
    const span = this.viewSpan();
    const [a, b] = this.zoom === "all" ? [this.playhead - LOAD_AROUND, this.playhead + LOAD_AROUND] : [this.viewStart, this.viewStart + span];
    const key = `${Math.floor(a / SEC)}:${Math.floor(b / SEC)}:${this.dataVersion}`;
    if (key === this.windowKey) return;
    this.windowKey = key;
    const now = Date.now();
    const wanted: SegmentRow[] = [];
    for (let i = firstEndingAfter(d.segments, a); i < d.segments.length; i++) {
      const s = d.segments[i];
      if (s.start_hns > b) break;
      // The events route serves verified segments only, and answers 410
      // for an events file retention deleted.
      if (s.state !== "verified" || typeof s.events_expired_at === "string") continue;
      if (this.loaded.has(s.index) || this.inflight.has(s.index)) continue;
      const failed = this.failedAt.get(s.index);
      if (failed && now - failed < 30_000) continue;
      wanted.push(s);
    }
    // Nearest to the playhead first; sorted once here, not per frame.
    wanted.sort((x, y) => Math.abs(x.start_hns - this.playhead) - Math.abs(y.start_hns - this.playhead));
    // Only the current window is wanted; segments queued for an earlier
    // window that are no longer visible are dropped.
    this.queue.clear();
    for (const s of wanted) this.queue.add(s.index);
    this.pump();
  }

  private pump() {
    for (const index of this.queue) {
      if (this.inflight.size >= 4) break;
      this.queue.delete(index);
      const seg = this.byIndex.get(index);
      if (!seg) continue;
      this.inflight.add(index);
      this.opts
        .loadEvents(index)
        .then((events) => {
          if (!this.destroyed) this.ingest(seg, events);
        })
        // A 404/409 (not verified yet) or network error is "no events yet":
        // nothing is shown, and the next window computation retries it once
        // the 30 s back-off has passed.
        .catch(() => {
          this.failedAt.set(index, Date.now());
          this.windowKey = "";
        })
        .finally(() => {
          this.inflight.delete(index);
          if (!this.destroyed) this.pump();
        });
    }
  }

  /** Keeps only per-second counts and focus runs; the raw events are dropped. */
  private ingest(seg: SegmentRow, events: InputEvent[]) {
    if (this.loaded.has(seg.index)) return;
    const startSec = Math.floor(seg.start_hns / SEC);
    const end = seg.start_hns + seg.duration_hns;
    const dens = bucketDensity(events, startSec * SEC, end, SEC);
    for (let i = 0; i < dens.keys.length; i++) {
      const s = startSec + i;
      if (s >= this.keys.length) break;
      this.keys[s] = Math.min(0xffff, this.keys[s] + dens.keys[i]);
      this.clicks[s] = Math.min(0xffff, this.clicks[s] + dens.clicks[i]);
      this.covered[s] = 1;
    }
    this.loaded.set(seg.index, focusRuns(events, end));
    const sw: { t: Hns; enabled: boolean }[] = [];
    for (const e of events) if (e.type === "input_logging") sw.push({ t: e.t_hns, enabled: e.enabled });
    if (sw.length) this.switches.set(seg.index, sw);
    this.runsDirty = true;
    this.draw();
    this.opts.onEventsLoaded?.();
  }

  private rebuildRuns() {
    this.runsDirty = false;
    const indices = [...this.loaded.keys()].sort((x, y) => x - y);
    const runs: FocusRun[] = [];
    for (const i of indices) {
      for (const r of this.loaded.get(i)!) {
        const prev = runs[runs.length - 1];
        if (prev && prev.app === r.app && r.start - prev.end <= SEC) prev.end = r.end;
        else runs.push({ ...r });
      }
    }
    this.runs = runs;

    // Paused spans from `input_logging` events in loaded segments. State
    // carries across consecutive loaded segments; across an unloaded gap it
    // is unknown, so an open pause is closed at the last loaded segment.
    const paused: { start: Hns; end: Hns }[] = [];
    let open: Hns | null = null;
    let prev: SegmentRow | undefined;
    for (const i of indices) {
      const seg = this.byIndex.get(i);
      if (!seg) continue;
      if (open !== null && prev && i !== prev.index + 1) {
        paused.push({ start: open, end: prev.start_hns + prev.duration_hns });
        open = null;
      }
      for (const s of this.switches.get(i) ?? []) {
        if (!s.enabled && open === null) open = s.t;
        if (s.enabled && open !== null) {
          paused.push({ start: open, end: s.t });
          open = null;
        }
      }
      prev = seg;
    }
    if (open !== null && prev) paused.push({ start: open, end: prev.start_hns + prev.duration_hns });
    this.paused = paused;
  }

  appAt(t: Hns): FocusRun | null {
    if (this.runsDirty) this.rebuildRuns();
    return this.runs.find((r) => r.start <= t && t < r.end) ?? null;
  }

  /* ------------------------------------------------------------ */
  /* Interaction                                                   */
  /* ------------------------------------------------------------ */

  private clampT(t: Hns): Hns {
    return Math.max(0, Math.min(t, this.data?.end ?? 0));
  }

  private seek(t: Hns) {
    this.follow = true;
    this.playhead = this.clampT(t);
    this.opts.onSeek(this.playhead);
    this.draw();
  }

  private onPointerDown = (e: PointerEvent) => {
    if (!this.layout || e.button !== 0) return;
    const px = e.offsetX;
    if (px < this.layout.plotX) return;
    this.scrubbing = true;
    this.wrap.setPointerCapture(e.pointerId);
    this.seek(this.tAt(px));
  };

  private onPointerMove = (e: PointerEvent) => {
    if (!this.layout) return;
    const px = e.offsetX;
    if (this.scrubbing) {
      const t = this.clampT(this.tAt(px));
      this.playhead = t;
      this.opts.onSeek(t);
      this.draw();
      return;
    }
    if (px < this.layout.plotX) {
      this.hoverX = null;
      this.tip.hidden = true;
      this.draw();
      return;
    }
    this.hoverX = px;
    this.showTip(px, e.offsetY);
    this.draw();
  };

  private onPointerUp = (e: PointerEvent) => {
    if (!this.scrubbing) return;
    this.scrubbing = false;
    this.wrap.releasePointerCapture(e.pointerId);
    // Loading was held back while scrubbing; request the final window now.
    this.draw();
  };

  private onWheel = (e: WheelEvent) => {
    if (this.zoom === "all") return;
    const delta = Math.abs(e.deltaX) > Math.abs(e.deltaY) ? e.deltaX : e.shiftKey ? e.deltaY : 0;
    if (!delta || !this.layout) return;
    e.preventDefault();
    this.follow = false;
    this.viewStart += (delta / this.layout.plotW) * this.viewSpan();
    this.draw();
  };

  private onKey = (e: KeyboardEvent) => {
    const d = this.data;
    if (!d) return;
    const big = e.shiftKey ? 10 : 1;
    let t: Hns | null = null;
    switch (e.key) {
      case "ArrowLeft":
        t = this.playhead - big * SEC;
        break;
      case "ArrowRight":
        t = this.playhead + big * SEC;
        break;
      case "PageUp": {
        const cur = segmentAt(d.segments, this.playhead - 1);
        const prev = cur ? d.segments.filter((s) => s.start_hns < cur.start_hns - SEC / 2).pop() : null;
        t = cur && this.playhead - cur.start_hns > SEC / 2 ? cur.start_hns : (prev?.start_hns ?? 0);
        break;
      }
      case "PageDown": {
        const next = d.segments.find((s) => s.start_hns > this.playhead + 1);
        t = next ? next.start_hns : d.end;
        break;
      }
      case "Home":
        t = 0;
        break;
      case "End":
        t = d.end;
        break;
      default:
        return;
    }
    e.preventDefault();
    this.seek(t);
  };

  private describe(t: Hns): string {
    const d = this.data;
    if (!d) return "";
    const seg = segmentAt(d.segments, t);
    const parts = [formatClock(t)];
    if (seg) parts.push(`segment ${seg.index}, ${segmentLabel(seg).toLowerCase()}`);
    else if (d.liveTailFrom !== null && t >= d.liveTailFrom) parts.push("recording, not uploaded yet");
    else parts.push("no segment");
    return parts.join(", ");
  }

  private updateAria() {
    this.wrap.setAttribute("aria-valuenow", String(Math.floor(this.playhead / SEC)));
    this.wrap.setAttribute("aria-valuetext", this.describe(this.playhead));
  }

  private showTip(px: number, py: number) {
    const d = this.data;
    const L = this.layout;
    if (!d || !L) return;
    const t = this.clampT(this.tAt(px));
    const seg = segmentAt(d.segments, t);
    const lines: HTMLElement[] = [h("div", { class: "tc" }, formatTimecode(t, d.fps))];
    if (seg) {
      const waiting = seg.state !== "lost" && seg.start_hns >= d.playableEnd;
      lines.push(h("div", null, `Segment ${seg.index}: ${segmentLabel(seg)}`));
      if (waiting) lines.push(h("div", { class: "muted" }, "Not playable yet: an earlier segment is not final"));
    } else if (d.liveTailFrom !== null && t >= d.liveTailFrom) {
      lines.push(h("div", null, "Recording, not uploaded yet"));
    }
    const s = Math.floor(t / SEC);
    if (this.covered[s]) lines.push(h("div", { class: "muted" }, `${plural(this.keys[s], "key")}, ${plural(this.clicks[s], "click")} in this second`));
    const app = this.appAt(t);
    if (app) lines.push(h("div", { class: "muted" }, appLabel(app.app)));
    const near = d.markers.find((m) => Math.abs(this.x(m.t) - px) <= 5);
    if (near) lines.push(h("div", { class: near.kind === "crash" ? "tip-crash" : "" }, near.label));
    if (d.processed && Math.abs(this.x(d.processed.t) - px) <= 5) lines.push(h("div", null, d.processed.label));
    this.tip.replaceChildren(...lines);
    this.tip.hidden = false;
    const tw = this.tip.offsetWidth;
    const th = this.tip.offsetHeight;
    // Near the right edge the tip flips to the left of the cursor and sits
    // above the lanes, so it never covers what is being pointed at.
    const flip = px + 12 + tw > L.width;
    const left = flip ? Math.max(0, px - 12 - tw) : px + 12;
    this.tip.style.left = `${left}px`;
    this.tip.style.top = flip ? `${-th - 6}px` : `${Math.min(py + 14, L.height - 10)}px`;
  }
}
