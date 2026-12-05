import { describe, expect, it } from "vitest";
import { ApiFailure, normalizeBase, toDetail, toDevice, toSummaries, toSummary } from "../src/api/client";
import { formatDateTime } from "../src/lib/format";
import { CELL_STYLES, countSegments, segmentLabel } from "../src/lib/segments";
import { liveElapsed } from "../src/lib/time";

describe("server address", () => {
  it("accepts https and loopback http, and returns the origin", () => {
    expect(normalizeBase("")).toBe("");
    expect(normalizeBase(" https://Capture.Example.com/ ")).toBe("https://capture.example.com");
    expect(normalizeBase("http://localhost:8080")).toBe("http://localhost:8080");
    expect(normalizeBase("http://127.0.0.1:8080/")).toBe("http://127.0.0.1:8080");
  });
  it("refuses other hosts over http, user info, paths, queries and fragments", () => {
    for (const bad of [
      "http://capture.example.com",
      "http://[::1]:8080",
      "https://u:p@capture.example.com",
      "https://capture.example.com/api",
      "https://capture.example.com/?a=1",
      "https://capture.example.com/#x",
      "capture.example.com",
    ]) {
      expect(normalizeBase(bad), bad).toBeNull();
    }
  });
});

describe("wire mapping", () => {
  it("fills defaults for null and missing fields", () => {
    const s = toSummary({ session_id: "a", state: "recording", segment_counts: { total: 3, verified: 2 } });
    expect(s.segment_counts).toEqual({ total: 3, pending: 0, uploaded: 0, verified: 2, failed: 0, lost: 0 });
    expect(s.verified_duration_hns).toBe(0);

    const d = toDetail({
      session_id: "a",
      state: "stopped",
      meta: { segment_target_hns: 1 },
      segments: [
        { index: 1, state: "lost", start_hns: null, duration_hns: null, size_bytes: null, sha256: null, recovered: false, error: null },
        { index: 0, state: "verified", start_hns: 0, duration_hns: 5, size_bytes: 9, sha256: "x", recovered: false, error: null, error_code: null },
      ],
      events: [{ client_event_id: 4, kind: "segment_lost", detail: { index: 1 }, created_at: "2026-12-05T10:00:00Z" }],
      last_heartbeat: null,
      playlist_url: "/v1/sessions/a/playlist.m3u8",
    });
    expect(d.segments.map((x) => [x.index, x.start_hns, x.size_bytes])).toEqual([
      [0, 0, 9],
      [1, 0, 0],
    ]);
    expect(d.events[0].created_at).toBe("2026-12-05T10:00:00Z");
    expect(d.last_heartbeat).toBeNull();
  });

  it("maps devices", () => {
    const d = toDevice({
      device_id: "d",
      name: "DESKTOP-ABC",
      os_version: "Windows 11 26100",
      created_at: "2026-12-05T10:00:00Z",
      last_seen_at: "2026-12-05T10:05:00Z",
      last_heartbeat: { session_id: null, backlog_segments: 3, backlog_bytes: 5, cpu_percent: 4.2, gpu_percent: 7, encoder: "e", app_version: "0.1.0", received_at: "2026-12-05T10:05:00Z" },
    });
    expect(d.last_heartbeat?.received_at).toBe("2026-12-05T10:05:00Z");
    expect(d.last_seen_at).toBe("2026-12-05T10:05:00Z");
  });

  it("draws a segment state it does not know as a neutral unknown cell", () => {
    const d = toDetail({
      session_id: "a",
      meta: { segment_target_hns: 1 },
      segments: [{ index: 0, state: "quarantined" }, { index: 1, state: null }, { index: 2 }, { index: 3, state: "lost" }],
    });
    expect(d.segments.map((x) => x.state)).toEqual(["unknown", "unknown", "unknown", "lost"]);
    for (const seg of d.segments) expect(CELL_STYLES[seg.state]).toBeDefined();
    expect(segmentLabel(d.segments[0])).toBe("Unknown");
    expect(CELL_STYLES.unknown.tone).toBe("faint");
    const c = countSegments(d.segments);
    expect([c.unknown, c.pending, c.lost, c.total]).toEqual([3, 0, 1, 4]);
  });

  it("renders a null or missing meta.started_at as Unknown, and keeps it out of the live length", () => {
    for (const meta of [{ started_at: null }, {}, { started_at: 0 }]) {
      const d = toDetail({ session_id: "a", state: "recording", meta });
      expect(d.meta.started_at).toBe("");
      expect(formatDateTime(d.meta.started_at)).toBe("Unknown");
      expect(liveElapsed(d.meta.started_at, Date.parse("2026-12-05T10:00:00Z"), 50, 10)).toBe(50);
    }
    const ok = toDetail({ session_id: "a", meta: { started_at: "2026-12-05T10:00:00Z", fps: 30 } });
    expect(ok.meta.started_at).toBe("2026-12-05T10:00:00Z");
    expect(ok.meta.fps).toBe(30);
    const now = Date.parse("2026-12-05T10:00:01Z");
    expect(liveElapsed(ok.meta.started_at, now, 0, 100_000_000)).toBe(10_000_000);
    expect(liveElapsed(ok.meta.started_at, now, 0, 2_000_000)).toBe(4_000_000);
    expect(liveElapsed(ok.meta.started_at, now, 30_000_000, 2_000_000)).toBe(30_000_000);
  });

  it("drops summaries without a non-empty string session_id", () => {
    const list = toSummaries([{ session_id: "a" }, { session_id: "" }, { session_id: null }, { session_id: 7 }, { state: "recording" }, null, { session_id: "b" }]);
    expect(list.map((s) => s.session_id)).toEqual(["a", "b"]);
    expect(toSummaries(undefined)).toEqual([]);
  });

  it("tolerates null summary fields, and the list still sorts and formats", () => {
    const list = [
      toSummary({ session_id: "a", started_at: null, state: null, device_name: null }),
      toSummary({ session_id: "b", started_at: "2026-12-05T10:00:00Z", state: "recording", device_name: "PC" }),
      toSummary({ session_id: "c", state: "archived" }),
    ];
    expect(() => list.sort((x, y) => y.started_at.localeCompare(x.started_at))).not.toThrow();
    expect(list[0].session_id).toBe("b");
    const a = list.find((x) => x.session_id === "a")!;
    expect([a.started_at, a.state, a.device_name]).toEqual(["", "stopped", "Unknown device"]);
    expect(list.find((x) => x.session_id === "c")!.state).toBe("stopped");
    expect(formatDateTime(a.started_at)).toBe("Unknown");
  });

  it("fails clearly when the detail has no meta", () => {
    for (const meta of [undefined, null, "x", []]) {
      expect(() => toDetail({ session_id: "a", state: "stopped", meta })).toThrow(/no meta object/);
    }
    try {
      toDetail({ session_id: "a" });
    } catch (err) {
      expect(err).toBeInstanceOf(ApiFailure);
      expect((err as ApiFailure).unauthorized).toBe(false);
    }
  });

  it("skips null elements in segments and events", () => {
    const d = toDetail({
      session_id: "a",
      state: "stopped",
      meta: { segment_target_hns: 1 },
      segments: [null, { index: 0, state: "verified" }, 7],
      events: [null, { client_event_id: 1, kind: "recorder_error", detail: null }, "x"],
    });
    expect(d.segments.map((x) => x.index)).toEqual([0]);
    expect(d.events).toEqual([{ client_event_id: 1, kind: "recorder_error", detail: {}, created_at: "" }]);
  });

  it("leaves encoder and app version null when the heartbeat lacks them", () => {
    const d = toDevice({ device_id: "d", name: "PC", last_heartbeat: { backlog_segments: 1, encoder: null } });
    expect(d.last_heartbeat?.encoder).toBeNull();
    expect(d.last_heartbeat?.app_version).toBeNull();
    const full = toDevice({ device_id: "d", last_heartbeat: { encoder: "e", app_version: "0.1.0" } });
    expect([full.last_heartbeat?.encoder, full.last_heartbeat?.app_version]).toEqual(["e", "0.1.0"]);
  });
});
