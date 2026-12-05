import { describe, expect, it } from "vitest";
import type { InputEvent } from "../src/api/types";
import { appLabel, appTint, bucketDensity, focusRuns, rebin } from "../src/lib/density";

const S = 10_000_000;
const mods = { ctrl: false, shift: false, alt: false, win: false };
const key = (t: number, down = true): InputEvent => ({ t_hns: t, type: "key", vk: 74, scan: 36, down, modifiers: mods });
const click = (t: number, down = true): InputEvent => ({ t_hns: t, type: "mouse_button", x: 0, y: 0, button: "left", down });
const focus = (t: number, app: string): InputEvent => ({ t_hns: t, type: "focus_change", app, title: "", pid: 1 });

describe("bucketDensity", () => {
  it("counts presses per bin, ignoring releases and moves", () => {
    const ev: InputEvent[] = [key(0), key(S / 2, false), key(S / 2), click(S + 1), click(S + 2, false), { t_hns: 5, type: "mouse_move", x: 1, y: 1 }];
    const d = bucketDensity(ev, 0, 3 * S, S);
    expect([...d.keys]).toEqual([2, 0, 0]);
    expect([...d.clicks]).toEqual([0, 1, 0]);
  });
  it("ignores events outside the window and uses a half-open end", () => {
    const d = bucketDensity([key(-1), key(2 * S), key(2 * S - 1)], 0, 2 * S, S);
    expect([...d.keys]).toEqual([0, 1]);
  });
  it("supports a window that does not start at zero", () => {
    const d = bucketDensity([key(10 * S + 3)], 10 * S, 12 * S, S);
    expect([...d.keys]).toEqual([1, 0]);
  });
  it("rebins by summing", () => {
    expect([...rebin(Uint16Array.from([1, 2, 3, 4, 5]), 2)]).toEqual([3, 7, 5]);
  });
});

describe("focusRuns", () => {
  it("merges title changes in the same app and closes the last run at the end", () => {
    const runs = focusRuns([focus(0, "a.exe"), focus(3 * S, "a.exe"), focus(5 * S, "b.exe")], 9 * S);
    expect(runs.map((r) => [r.app, r.start, r.end])).toEqual([
      ["a.exe", 0, 5 * S],
      ["b.exe", 5 * S, 9 * S],
    ]);
  });
  it("gives each app a stable tint and a readable label", () => {
    expect(appTint("chrome.exe")).toBe(appTint("chrome.exe"));
    expect(appTint("x")).toBeGreaterThanOrEqual(0);
    expect(appTint("x")).toBeLessThan(6);
    expect(appLabel("Adobe Premiere Pro.exe")).toBe("Adobe Premiere Pro");
  });
});
