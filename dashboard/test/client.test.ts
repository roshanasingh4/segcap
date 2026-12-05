import { describe, expect, it } from "vitest";
import { normalizeBase, toDetail, toDevice, toSummary } from "../src/api/client";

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
});
