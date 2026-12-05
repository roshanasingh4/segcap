import type { Hns, InputEvent } from "../api/types";

export interface Density {
  start: Hns;
  bin: Hns;
  keys: Uint16Array;
  clicks: Uint16Array;
}

/**
 * Counts key presses and mouse button presses per bin over [start, end).
 * Only `down` transitions count, so a held key is one press. Events outside
 * the window are ignored. Counts saturate at 65535.
 */
export function bucketDensity(events: Iterable<InputEvent>, start: Hns, end: Hns, bin: Hns): Density {
  if (bin <= 0) throw new Error("bin must be positive");
  const n = Math.max(0, Math.ceil((end - start) / bin));
  const keys = new Uint16Array(n);
  const clicks = new Uint16Array(n);
  for (const e of events) {
    if (e.t_hns < start || e.t_hns >= end) continue;
    const i = Math.floor((e.t_hns - start) / bin);
    if (e.type === "key" && e.down) {
      if (keys[i] < 0xffff) keys[i]++;
    } else if (e.type === "mouse_button" && e.down) {
      if (clicks[i] < 0xffff) clicks[i]++;
    }
  }
  return { start, bin, keys, clicks };
}

/** Merges adjacent bins by summing, for drawing at a coarser pixel scale. */
export function rebin(src: Uint16Array, factor: number): Uint16Array {
  const f = Math.max(1, Math.floor(factor));
  const out = new Uint16Array(Math.ceil(src.length / f));
  for (let i = 0; i < src.length; i++) {
    const j = Math.floor(i / f);
    out[j] = Math.min(0xffff, out[j] + src[i]);
  }
  return out;
}

export interface FocusRun {
  app: string;
  title: string;
  start: Hns;
  end: Hns;
}

/**
 * Turns focus_change events into contiguous runs. Consecutive changes to the
 * same app (title changes) merge into one run. The last run ends at `end`.
 */
export function focusRuns(events: Iterable<InputEvent>, end: Hns): FocusRun[] {
  const changes = [...events]
    .filter((e): e is Extract<InputEvent, { type: "focus_change" }> => e.type === "focus_change")
    .sort((a, b) => a.t_hns - b.t_hns);
  const runs: FocusRun[] = [];
  for (const c of changes) {
    const prev = runs[runs.length - 1];
    if (prev && prev.app === c.app) continue;
    if (prev) prev.end = c.t_hns;
    runs.push({ app: c.app, title: c.title, start: c.t_hns, end });
  }
  return runs.filter((r) => r.end > r.start);
}

/** Stable band tint index (0..5) for an app name. */
export function appTint(app: string): number {
  let h = 2166136261;
  for (let i = 0; i < app.length; i++) {
    h ^= app.charCodeAt(i);
    h = Math.imul(h, 16777619);
  }
  return (h >>> 0) % 6;
}

/** Friendly app name from an executable name: "Adobe Premiere Pro.exe" to "Adobe Premiere Pro". */
export function appLabel(app: string): string {
  return app.replace(/\.exe$/i, "");
}
