import { describe, expect, it } from "vitest";
import { toDetail, toDevice, toSummary, toWatermark } from "../src/api/client";
import { DemoApi } from "../src/api/demo";
import type { SegmentRow, Watermark } from "../src/api/types";
import { normalizeSegments } from "../src/lib/time";
import { blockedReason, formatHms, formatWait, lagDetail, lagText, processedLine, watermarkFromSegments, watermarkTime } from "../src/lib/watermark";

const SEC = 10_000_000;
const NOW = Date.parse("2026-12-05T12:00:00Z");
const ago = (s: number) => new Date(NOW - s * 1000).toISOString();

const mark = (p: Partial<Watermark>): Watermark => ({
  session_id: "s",
  state: "recording",
  segment_count: null,
  final_through: 0,
  lost_in_prefix: 0,
  watermark_hns: 0,
  advanced_at: null,
  complete: false,
  stale: false,
  blocked_on: null,
  ...p,
});

const seg = (index: number, state: SegmentRow["state"], p: Partial<SegmentRow> = {}): SegmentRow => ({
  index,
  state,
  start_hns: state === "lost" ? 0 : index * 4 * SEC,
  duration_hns: state === "lost" ? 0 : 4 * SEC,
  size_bytes: 1,
  sha256: null,
  recovered: false,
  error: null,
  fragment_count: null,
  width: null,
  height: null,
  has_audio: null,
  uploaded_at: null,
  verified_at: null,
  ...p,
});

describe("processed line", () => {
  it("reads like the sentence an operator would say", () => {
    const w = mark({
      final_through: 1256,
      watermark_hns: (3600 + 23 * 60 + 40) * SEC,
      blocked_on: { index: 1256, state: "uploaded", since: ago(40), error_code: null },
    });
    expect(processedLine(w, 1260, NOW)).toBe("Processed through 01:23:40, segment 1255 of 1260, waiting on 1256 (uploaded 40 s ago)");
  });

  it("says what it waits for in each state", () => {
    const b = (state: string, since: string | null, error_code: string | null = null) => ({ index: 7, state, since, error_code });
    expect(blockedReason(b("uploaded", ago(5)), NOW)).toBe("uploaded 5 s ago");
    expect(blockedReason(b("pending", ago(200)), NOW)).toBe("upload started 3 min ago");
    expect(blockedReason(b("failed", ago(7500), "checksum_mismatch"), NOW)).toBe("failed verification 2 h 05 min ago, checksum mismatch");
    expect(blockedReason(b("failed", null, "something_new"), NOW)).toBe("failed verification, something_new");
    expect(blockedReason(b("absent", null), NOW)).toBe("not uploaded yet");
    // A state this build does not know is shown as it came, not guessed at.
    expect(blockedReason(b("quarantined", null), NOW)).toBe("quarantined");
  });

  it("covers the edges: nothing yet, lost segments, complete", () => {
    expect(processedLine(mark({ blocked_on: { index: 0, state: "absent", since: null, error_code: null } }), null, NOW)).toBe(
      "Nothing processed yet, waiting on segment 0 (not uploaded yet)",
    );
    expect(
      processedLine(mark({ final_through: 4, lost_in_prefix: 2, watermark_hns: 8 * SEC, blocked_on: { index: 4, state: "absent", since: null, error_code: null } }), 3, NOW),
    ).toBe("Processed through 00:00:08, segment 3 of 3, 2 lost, waiting on 4 (not uploaded yet)");
    expect(processedLine(mark({ state: "stopped", final_through: 12, watermark_hns: 48 * SEC, complete: true, segment_count: 12 }), 11, NOW)).toBe(
      "Processed through 00:00:48, all 12 segments",
    );
    // The newest known index is unknown or behind the watermark: no "of".
    expect(processedLine(mark({ final_through: 3, watermark_hns: 12 * SEC }), null, NOW)).toBe("Processed through 00:00:12, segment 2");
    expect(processedLine(mark({ final_through: 3, watermark_hns: 12 * SEC }), 1, NOW)).toBe("Processed through 00:00:12, segment 2");
  });

  it("formats times without surprises", () => {
    expect(formatHms(0)).toBe("00:00:00");
    expect(formatHms(-5)).toBe("00:00:00");
    expect(formatHms(100 * 3600 * SEC + 59 * SEC)).toBe("100:00:59");
    expect(formatWait(-3)).toBe("0 s");
    expect(formatWait(59.4)).toBe("59 s");
    expect(formatWait(60)).toBe("1 min");
    expect(formatWait(3600)).toBe("1 h 00 min");
  });
});

describe("watermark from a segment list", () => {
  it("stops at the first segment that is not final, like the server", () => {
    const segments = [seg(0, "verified"), seg(1, "lost"), seg(2, "verified"), seg(3, "uploaded", { uploaded_at: ago(9) }), seg(4, "verified")];
    const w = watermarkFromSegments({ session_id: "s", state: "recording" }, segments);
    expect(w.final_through).toBe(3);
    expect(w.lost_in_prefix).toBe(1);
    expect(w.watermark_hns).toBe(12 * SEC);
    expect(w.complete).toBe(false);
    expect(w.blocked_on).toEqual({ index: 3, state: "uploaded", since: ago(9), error_code: null });
  });

  it("is blocked on a segment the server never saw", () => {
    const w = watermarkFromSegments({ session_id: "s", state: "recording" }, [seg(0, "verified"), seg(2, "verified")]);
    expect(w.final_through).toBe(1);
    expect(w.blocked_on).toEqual({ index: 1, state: "absent", since: null, error_code: null });
  });

  it("is complete only when the session ended and every declared segment is final", () => {
    const segments = [seg(0, "verified"), seg(1, "verified")];
    expect(watermarkFromSegments({ session_id: "s", state: "recording" }, segments, null).complete).toBe(false);
    expect(watermarkFromSegments({ session_id: "s", state: "stopped" }, segments, null).complete).toBe(false);
    expect(watermarkFromSegments({ session_id: "s", state: "stopped" }, segments, 3).complete).toBe(false);
    const done = watermarkFromSegments({ session_id: "s", state: "stopped" }, segments, 2);
    expect(done.complete).toBe(true);
    expect(done.blocked_on).toBeNull();
  });

  it("places the mark after trailing lost segments, not before them", () => {
    const segments = normalizeSegments([seg(0, "verified"), seg(1, "lost"), seg(2, "pending")], 4 * SEC);
    const w = watermarkFromSegments({ session_id: "s", state: "recording" }, segments);
    expect(w.final_through).toBe(2);
    expect(w.watermark_hns).toBe(4 * SEC);
    // The lost segment's derived span ends where segment 2 starts.
    expect(watermarkTime(w, segments)).toBe(8 * SEC);
    expect(watermarkTime(mark({}), segments)).toBe(0);
    // Without the row, the server's own number is all there is.
    expect(watermarkTime(mark({ final_through: 9, watermark_hns: 30 * SEC }), segments)).toBe(30 * SEC);
  });
});

describe("wire mapping of watermark fields", () => {
  it("fills defaults for a server that does not send them", () => {
    const s = toSummary({ session_id: "a", state: "recording" });
    expect([s.final_through, s.lost_in_prefix, s.watermark_hns, s.watermark_at, s.stale]).toEqual([0, 0, 0, null, false]);
    const d = toDevice({ device_id: "d", name: "n" });
    expect(d.watermark).toBeNull();
    expect(lagText(d.watermark)).toBe("Unknown");
    const detail = toDetail({ session_id: "a", state: "stopped", meta: { segment_target_hns: 1 }, events: [{ client_event_id: 1, kind: "x" }] });
    expect(detail.events_total).toBe(1);
    expect(detail.segment_count).toBeNull();
  });

  it("maps a watermark, tolerating junk", () => {
    const w = toWatermark({
      session_id: "a",
      state: "recording",
      final_through: 5,
      lost_in_prefix: 1,
      watermark_hns: 160_000_000,
      advanced_at: "2026-12-05T11:59:00Z",
      complete: false,
      stale: true,
      segment_count: null,
      blocked_on: { index: 5, state: "failed", since: "2026-12-05T11:59:30Z", error_code: "malformed" },
    });
    expect(w.final_through).toBe(5);
    expect(w.stale).toBe(true);
    expect(w.blocked_on?.error_code).toBe("malformed");
    const junk = toWatermark({ state: "weird", final_through: "5", blocked_on: { state: "uploaded" }, complete: "yes" });
    expect(junk).toMatchObject({ state: "stopped", final_through: 0, blocked_on: null, complete: false, segment_count: null });
  });

  it("maps the device watermark and parked sessions", () => {
    const d = toDevice({
      device_id: "d",
      name: "EDIT-BAY-04",
      last_heartbeat: { received_at: ago(2), parked: [{ session_id: "s1", reason: "server returned 403" }, { reason: "no id" }, null] },
      watermark: {
        sessions_behind: 2,
        lag_seconds: 75.2,
        recorded_head: { session_id: "s2", last_sealed_index: 40, sealed_hns: 1640000000, reported_at: ago(2) },
        oldest_incomplete: { blocked_on: { index: 12, state: "uploaded", since: ago(31), error_code: null } },
      },
    });
    expect(d.last_heartbeat?.parked).toEqual([{ session_id: "s1", reason: "server returned 403" }]);
    expect(d.watermark?.recorded_head?.last_sealed_index).toBe(40);
    expect(lagText(d.watermark)).toBe("1 min");
    expect(lagDetail(d.watermark, NOW)).toBe("Waiting on segment 12 (uploaded 31 s ago). 2 sessions behind.");
  });

  it("words the lag column", () => {
    const w = (lag: number | null, behind: number) => ({ sessions_behind: behind, lag_seconds: lag, recorded_head: null, blocked_on: null });
    expect(lagText(w(0, 0))).toBe("None");
    expect(lagText(w(0.4, 1))).toBe("None");
    expect(lagText(w(42, 1))).toBe("42 s");
    // Behind, but the recorder never reported its head: not a number to invent.
    expect(lagText(w(null, 1))).toBe("Unknown");
    expect(lagText(w(null, 0))).toBe("None");
    expect(lagDetail(w(0, 0))).toBeNull();
    expect(lagDetail(w(42, 1))).toBeNull();
    expect(lagDetail(null)).toBeNull();
  });
});

describe("sample data", () => {
  it("serves a watermark that agrees with its own segment list", async () => {
    const api = new DemoApi();
    const sessions = await api.listSessions();
    expect(sessions.length).toBeGreaterThan(1);
    for (const s of sessions) {
      const [d, w] = await Promise.all([api.getSession(s.session_id), api.getWatermark(s.session_id)]);
      expect(w).not.toBeNull();
      const derived = watermarkFromSegments(d, d.segments, d.state === "recording" ? null : d.segment_count);
      expect(w!.final_through).toBe(derived.final_through);
      expect(w!.final_through).toBe(d.final_through);
      expect(w!.final_through).toBeLessThanOrEqual(d.segments.length);
      if (d.state !== "recording") expect(w!.complete).toBe(w!.final_through === d.segments.length);
      // The sentence always renders.
      expect(processedLine(w!, d.segments.length - 1)).toMatch(/^(Processed through \d\d:\d\d:\d\d|Nothing processed yet)/);
    }
    const { devices } = await api.listDevices();
    expect(devices[0].watermark?.sessions_behind).toBe(1);
    expect(devices[1].watermark?.lag_seconds).toBe(0);
  });
});
