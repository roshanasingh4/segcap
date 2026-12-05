/**
 * Video playback on the session clock. `HlsPlayer` plays the server's HLS
 * playlist through hls.js (native HLS as a fallback). `DemoPlayer` runs a
 * simulated clock and draws a schematic frame for sample data.
 *
 * Both speak session time (HNS since session start); the media-time mapping
 * lives in lib/time.ts.
 */
import type Hls from "hls.js";
import type { ErrorData } from "hls.js";
import { HNS_PER_SEC, type Hns } from "../api/types";
import { h } from "../dom";
import { appLabel, type FocusRun } from "../lib/density";
import { formatTimecode, mediaToSession, sessionToMedia, type MediaMap } from "../lib/time";

const SEC = HNS_PER_SEC;

export interface Player {
  readonly el: HTMLElement;
  /** Element to send fullscreen requests to. */
  readonly surface: HTMLElement;
  time(): Hns;
  playing(): boolean;
  /** Returns false when that moment is not in the playlist yet. */
  seek(t: Hns): boolean;
  play(): void;
  pause(): void;
  setMap(map: MediaMap, live: boolean): void;
  onTick(cb: () => void): void;
  readonly hasAudio: boolean;
  muted(): boolean;
  setMuted(m: boolean): void;
  destroy(): void;
}

/* ------------------------------------------------------------------ */

export interface HlsPlayerOptions {
  url: string;
  token: () => string | null;
  audio: boolean;
  /** Whether the session is still recording (live playlist). */
  live: () => boolean;
  /** Recoverable problem worth telling the user about; "" clears it. */
  onError(message: string): void;
  /** Playback gave up; the view offers a reload. */
  onFatal(message: string): void;
}

/** Retries for network and expired-URL errors before giving up. */
const MAX_RETRIES = 5;
const MAX_MEDIA_RECOVERIES = 2;

export class HlsPlayer implements Player {
  readonly el: HTMLElement;
  readonly surface: HTMLElement;
  readonly hasAudio: boolean;
  private video = h("video", { class: "video", playsInline: true, preload: "metadata" });
  private hls: Hls | null = null;
  private map: MediaMap = { ranges: [], playableEnd: 0, firstPending: null };
  private tick: (() => void) | null = null;
  private retries = 0;
  private mediaRecoveries = 0;
  private lastMediaRecovery = 0;
  private retryTimer = 0;
  private gaveUp = false;
  private destroyed = false;

  constructor(private readonly opts: HlsPlayerOptions) {
    this.hasAudio = opts.audio;
    this.el = h("div", { class: "player" }, this.video);
    this.surface = this.el;
    this.video.addEventListener("timeupdate", () => this.tick?.());
    this.video.addEventListener("play", () => this.tick?.());
    this.video.addEventListener("pause", () => this.tick?.());
    void this.attach();
  }

  private apiOrigin(): string {
    return new URL(this.opts.url, location.href).origin;
  }

  private async attach() {
    const { default: HlsCtor } = await import("hls.js");
    if (this.destroyed) return;
    const origin = this.apiOrigin();
    if (HlsCtor.isSupported()) {
      const hls = new HlsCtor({
        // The playlist and the media URLs it lists
        // (/v1/sessions/{id}/segments/{index}/media) are API-origin /v1 URLs
        // and need the bearer token. They redirect to presigned storage
        // URLs, which must NOT carry it (the store rejects two auth
        // mechanisms); browsers drop Authorization on a cross-origin
        // redirect, and any other URL never gets it here.
        xhrSetup: (xhr, url) => {
          const u = new URL(url, location.href);
          if (u.origin === origin && u.pathname.startsWith("/v1/")) {
            xhr.setRequestHeader("Authorization", `Bearer ${this.opts.token() ?? ""}`);
          }
        },
        liveDurationInfinity: false,
        backBufferLength: 60,
        // Keep hls.js's own fragment retries short so the outer budget
        // (MAX_RETRIES with backoff) decides, and a fragment that keeps
        // failing reaches the give-up message in about half a minute.
        fragLoadPolicy: {
          default: {
            maxTimeToFirstByteMs: 10_000,
            maxLoadTimeMs: 120_000,
            timeoutRetry: { maxNumRetry: 2, retryDelayMs: 0, maxRetryDelayMs: 0 },
            errorRetry: { maxNumRetry: 2, retryDelayMs: 1000, maxRetryDelayMs: 4000 },
          },
        },
      });
      this.hls = hls;
      hls.on(HlsCtor.Events.ERROR, (_e, data) => this.onHlsError(HlsCtor, data));
      hls.on(HlsCtor.Events.FRAG_LOADED, () => {
        // Clear the "Retrying" note once loading works again.
        if (this.retries) this.opts.onError("");
        this.retries = 0;
        // A minute of clean loading earns the media recoveries back.
        if (this.mediaRecoveries && performance.now() - this.lastMediaRecovery > 60_000) this.mediaRecoveries = 0;
      });
      hls.loadSource(this.opts.url);
      hls.attachMedia(this.video);
    } else if (this.video.canPlayType("application/vnd.apple.mpegurl")) {
      // Native HLS cannot add headers, so fetch the playlist with the token
      // and hand the text over as a data: URL. Segment URLs are presigned.
      // A data: URL never reloads, so live sessions cannot play this way.
      if (this.opts.live()) {
        this.opts.onFatal("This browser cannot play sessions that are still recording. Use Chrome, Edge or Firefox, or open the session after it stops.");
        return;
      }
      try {
        const res = await fetch(this.opts.url, { headers: { Authorization: `Bearer ${this.opts.token() ?? ""}` } });
        if (!res.ok) throw new Error(`${res.status}`);
        const text = await res.text();
        this.video.src = `data:application/vnd.apple.mpegurl;base64,${btoa(text)}`;
      } catch (err) {
        this.opts.onError(`Could not load the playlist (${(err as Error).message}). Reload the page to try again.`);
      }
    } else {
      this.opts.onError("This browser cannot play HLS video. Use a current Chrome, Edge, Firefox or Safari.");
    }
  }

  /**
   * Media URLs in the playlist are stable API URLs
   * (`/v1/sessions/{id}/segments/{index}/media`) that answer with a redirect
   * to a freshly presigned storage URL, so they do not expire. If a fragment
   * still fails with 400/401/403 (an older server that put presigned URLs in
   * the playlist, or a token change), the playlist is reloaded as a fallback.
   *
   * Playlist failures (load error, timeout, parse error, or no levels) reload
   * the source; other network failures restart loading. Every retry counts
   * against MAX_RETRIES with exponential backoff and is reported to the
   * view; a loaded fragment resets the count. Media errors get
   * MAX_MEDIA_RECOVERIES attempts, earned back after a minute of clean
   * loading. Past either limit loading stops and the view offers a reload.
   */
  private onHlsError(HlsCtor: typeof Hls, data: ErrorData) {
    const hls = this.hls;
    if (!hls || this.gaveUp) return;
    const D = HlsCtor.ErrorDetails;
    const status = (data.response as { code?: number } | undefined)?.code;
    const manifest = data.details === D.MANIFEST_LOAD_ERROR || data.details === D.MANIFEST_LOAD_TIMEOUT || data.details === D.MANIFEST_PARSING_ERROR;
    if (manifest && status === 401) {
      this.giveUp("The server rejected the viewer token for the playlist. Change the token, then reload.");
      return;
    }
    const fragLike = data.details === D.FRAG_LOAD_ERROR || data.details === D.FRAG_LOAD_TIMEOUT || data.details === D.KEY_LOAD_ERROR;
    const expired = fragLike && (status === 403 || status === 401 || status === 400);
    const noPlaylist = manifest || hls.levels.length === 0;
    if (expired || (data.fatal && (data.type === HlsCtor.ErrorTypes.NETWORK_ERROR || noPlaylist))) {
      if (this.retries >= MAX_RETRIES) {
        this.giveUp("Playback stopped. Reload to try again.");
        return;
      }
      const delay = 1000 * 2 ** this.retries;
      this.retries++;
      this.opts.onError(`Trouble loading video. Retrying (${this.retries} of ${MAX_RETRIES}).`);
      const at = this.video.currentTime;
      const wasPlaying = !this.video.paused;
      hls.stopLoad();
      window.clearTimeout(this.retryTimer);
      this.retryTimer = window.setTimeout(() => {
        if (this.destroyed) return;
        if (noPlaylist || expired) {
          // A new source loads the playlist again; startLoad alone would
          // not, and would leave a black player.
          if (at > 0) {
            hls.once(HlsCtor.Events.LEVEL_LOADED, () => {
              this.video.currentTime = at;
              if (wasPlaying) void this.video.play().catch(() => {});
            });
          }
          hls.loadSource(this.opts.url);
          return;
        }
        hls.startLoad(at);
      }, delay);
      return;
    }
    if (!data.fatal) return;
    if (data.type === HlsCtor.ErrorTypes.MEDIA_ERROR && this.mediaRecoveries < MAX_MEDIA_RECOVERIES) {
      this.mediaRecoveries++;
      this.lastMediaRecovery = performance.now();
      hls.recoverMediaError();
      return;
    }
    this.giveUp("Playback stopped. Reload to try again.");
  }

  private giveUp(message: string) {
    this.gaveUp = true;
    window.clearTimeout(this.retryTimer);
    this.hls?.stopLoad();
    this.opts.onFatal(message);
  }

  time(): Hns {
    return mediaToSession(this.map, Math.round(this.video.currentTime * SEC));
  }
  playing(): boolean {
    return !this.video.paused && !this.video.ended;
  }
  seek(t: Hns): boolean {
    const m = sessionToMedia(this.map, t);
    if (m === null) return false;
    this.video.currentTime = m / SEC;
    return true;
  }
  play(): void {
    void this.video.play().catch(() => {});
  }
  pause(): void {
    this.video.pause();
  }
  setMap(map: MediaMap): void {
    this.map = map;
  }
  onTick(cb: () => void): void {
    this.tick = cb;
  }
  muted(): boolean {
    return this.video.muted;
  }
  setMuted(m: boolean): void {
    this.video.muted = m;
  }
  destroy(): void {
    this.destroyed = true;
    window.clearTimeout(this.retryTimer);
    this.hls?.destroy();
    this.hls = null;
    this.video.removeAttribute("src");
    this.video.load();
  }
}

/* ------------------------------------------------------------------ */

/**
 * Sample-data player: a clock plus a schematic of the focused app with a
 * burned-in timecode window, like a monitor fed from a timecode generator.
 */
export class DemoPlayer implements Player {
  readonly el: HTMLElement;
  readonly surface: HTMLElement;
  readonly hasAudio = false;
  private canvas = h("canvas", { class: "video demo-frame", role: "img", "aria-label": "Simulated video frame" });
  private t: Hns = 0;
  private isPlaying = false;
  private last = 0;
  private raf = 0;
  private map: MediaMap = { ranges: [], playableEnd: 0, firstPending: null };
  private tick: (() => void) | null = null;
  private ro: ResizeObserver;

  constructor(
    private readonly fps: number,
    private readonly appAt: (t: Hns) => FocusRun | null,
  ) {
    this.el = h("div", { class: "player" }, this.canvas, h("p", { class: "demo-caption" }, "Simulated picture. Sample sessions have no real video."));
    this.surface = this.el;
    this.ro = new ResizeObserver(() => this.paint());
    this.ro.observe(this.canvas);
  }

  time(): Hns {
    return this.t;
  }
  playing(): boolean {
    return this.isPlaying;
  }
  seek(t: Hns): boolean {
    if (t > this.map.playableEnd) return false;
    this.t = Math.max(0, t);
    this.paint();
    this.tick?.();
    return true;
  }
  play(): void {
    if (this.isPlaying) return;
    if (this.t >= this.map.playableEnd - SEC / 10) this.t = 0;
    this.isPlaying = true;
    this.last = performance.now();
    const step = (now: number) => {
      if (!this.isPlaying) return;
      this.t += (now - this.last) * 10_000;
      this.last = now;
      if (this.t >= this.map.playableEnd) {
        this.t = this.map.playableEnd;
        this.isPlaying = false;
      }
      this.paint();
      this.tick?.();
      if (this.isPlaying) this.raf = requestAnimationFrame(step);
    };
    this.raf = requestAnimationFrame(step);
    this.tick?.();
  }
  pause(): void {
    this.isPlaying = false;
    cancelAnimationFrame(this.raf);
    this.tick?.();
  }
  setMap(map: MediaMap): void {
    this.map = map;
    this.paint();
  }
  onTick(cb: () => void): void {
    this.tick = cb;
  }
  muted(): boolean {
    return true;
  }
  setMuted(): void {}
  destroy(): void {
    this.pause();
    this.ro.disconnect();
  }

  paint(): void {
    const cv = this.canvas;
    const w = cv.clientWidth;
    const hh = cv.clientHeight;
    if (!w || !hh) return;
    const dpr = window.devicePixelRatio || 1;
    if (cv.width !== Math.round(w * dpr)) {
      cv.width = Math.round(w * dpr);
      cv.height = Math.round(hh * dpr);
    }
    const c = cv.getContext("2d")!;
    c.setTransform(dpr, 0, 0, dpr, 0, 0);
    // The "screen" is always a dark editing UI, like the real thing.
    c.fillStyle = "#14181e";
    c.fillRect(0, 0, w, hh);
    const run = this.appAt(this.t);
    const app = run ? appLabel(run.app) : "";
    const pad = Math.round(w * 0.025);
    const bar = Math.max(14, Math.round(hh * 0.05));
    c.fillStyle = "#262c35";
    c.fillRect(0, 0, w, bar);
    c.fillStyle = "#aab4c3";
    c.font = `500 ${Math.round(bar * 0.55)}px "Archivo Variable", sans-serif`;
    c.textBaseline = "middle";
    c.fillText(run?.title ?? "Waiting for input events", pad, bar / 2);

    const panel = (x: number, y: number, pw: number, ph: number, tone = "#1d222a") => {
      c.fillStyle = tone;
      c.fillRect(x, y, pw, ph);
    };
    const top = bar + pad / 2;
    const inner = w - pad * 2;
    const body = hh - top - pad;
    const kind = /premiere|resolve|after effects/i.test(app) ? "nle" : /chrome/i.test(app) ? "web" : /explorer/i.test(app) ? "files" : /slack/i.test(app) ? "chat" : "nle";
    const phase = (this.t / SEC) % 600;
    if (kind === "nle") {
      const monH = body * 0.52;
      panel(pad, top, inner * 0.22, monH);
      panel(pad + inner * 0.235, top, inner * 0.36, monH, "#0e1116");
      panel(pad + inner * 0.61, top, inner * 0.39, monH, "#0e1116");
      // Program monitor picture: slow color field that changes with time.
      const hue = Math.round((phase * 7) % 360);
      c.fillStyle = `hsl(${hue} 30% 32%)`;
      c.fillRect(pad + inner * 0.63, top + monH * 0.12, inner * 0.35, monH * 0.76);
      const tlY = top + monH + pad / 2;
      const tlH = body - monH - pad / 2;
      panel(pad, tlY, inner, tlH);
      const tracks = 5;
      for (let i = 0; i < tracks; i++) {
        const ty = tlY + 8 + i * ((tlH - 16) / tracks);
        const th = (tlH - 16) / tracks - 4;
        let x = pad + 40 - ((phase * 6) % 120);
        let k = i * 3 + 1;
        while (x < pad + inner) {
          const cw = 40 + ((k * 37) % 110);
          c.fillStyle = i < 3 ? "#3d5a9e" : "#3f6b5c";
          if (x + cw > pad + 30) c.fillRect(Math.max(x, pad + 30), ty, Math.min(cw, pad + inner - x) - (x < pad + 30 ? pad + 30 - x : 0), th);
          x += cw + 6 + ((k * 13) % 30);
          k++;
        }
      }
      c.fillStyle = "#e5e9ef";
      c.fillRect(pad + inner * 0.45, tlY, 2, tlH);
    } else if (kind === "web") {
      panel(pad, top, inner, body * 0.08, "#262c35");
      panel(pad + inner * 0.1, top + body * 0.13, inner * 0.55, body * 0.6, "#0e1116");
      c.fillStyle = `hsl(${Math.round(phase * 5) % 360} 25% 30%)`;
      c.fillRect(pad + inner * 0.12, top + body * 0.16, inner * 0.51, body * 0.54);
      for (let i = 0; i < 6; i++) panel(pad + inner * 0.7, top + body * 0.13 + i * body * 0.1, inner * 0.28, body * 0.08);
    } else if (kind === "files") {
      panel(pad, top, inner * 0.2, body);
      for (let i = 0; i < 18; i++) panel(pad + inner * 0.23 + (i % 6) * inner * 0.128, top + Math.floor(i / 6) * body * 0.3, inner * 0.11, body * 0.25);
    } else {
      panel(pad, top, inner * 0.18, body);
      for (let i = 0; i < 7; i++) panel(pad + inner * 0.21, top + i * body * 0.14, inner * (0.4 + ((i * 17) % 30) / 100), body * 0.1);
    }

    // Burned-in timecode window.
    const tc = formatTimecode(this.t, this.fps);
    const fs = Math.max(12, Math.round(hh * 0.055));
    c.font = `500 ${fs}px "Martian Mono Variable", Consolas, monospace`;
    const tw = c.measureText(tc).width;
    const bx = (w - tw) / 2 - fs * 0.5;
    const by = hh - pad - fs * 1.6;
    c.fillStyle = "#000000";
    c.fillRect(bx, by, tw + fs, fs * 1.5);
    c.fillStyle = "#ffffff";
    c.textBaseline = "middle";
    c.fillText(tc, bx + fs * 0.5, by + fs * 0.78);
  }
}
