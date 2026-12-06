import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { ApiFailure, HttpApi, authStore, toDeletion, toDeviceLedger, toSessionLedger, toSignal } from "../src/api/client";
import type { LedgerSignal } from "../src/api/types";
import { confirmWord, confirmed, deletionSummary, formatSpan, ledgerMarks, missingField, rejectionSummary, signalLabel, signalSentence } from "../src/lib/ledger";
import { ledgerTotals } from "../src/views/ledger";

const signal = (kind: string, rejects: boolean, seconds: number, evidence: Record<string, unknown> = {}, spans: [number, number][] = []): LedgerSignal => ({
  kind,
  rejects,
  seconds,
  spans,
  spans_truncated: false,
  evidence,
});

describe("durations", () => {
  it("reads as hours and minutes, minutes and seconds, or seconds", () => {
    expect(formatSpan(0)).toBe("0 s");
    expect(formatSpan(45.4)).toBe("45 s");
    expect(formatSpan(200)).toBe("3 min 20 s");
    expect(formatSpan(7500)).toBe("2 h 05 min");
    expect(formatSpan(-30.5)).toBe("-31 s");
    expect(formatSpan(Number.NaN)).toBe("0 s");
  });
});

describe("signals in words", () => {
  it("names every kind the server sends, and makes a label for one it does not know", () => {
    for (const kind of ["replayed", "clock_overlap", "wall_clock", "before_enrollment", "overlap", "not_measured", "locked", "input_off", "blocked_app", "injected", "scripted", "idle", "pointer_only", "clock_anomalies"]) {
      expect(signalLabel(kind), kind).not.toContain("_");
      expect(signalLabel(kind)[0], kind).toBe(signalLabel(kind)[0].toUpperCase());
    }
    expect(signalLabel("some_new_kind")).toBe("Some new kind");
  });

  it("states the evidence with the server's numbers", () => {
    expect(signalSentence(signal("idle", true, 184, { stretches: 1, longest_seconds: 184, allowed_seconds: 120 }))).toBe(
      "No input for longer than the 2 min 00 s allowance, 1 time; the longest stretch past it is 3 min 04 s. 3 min 04 s not accepted.",
    );
    expect(signalSentence(signal("injected", true, 60, { injected_events: 48, of_events: 52 }))).toBe("48 of 52 key, button and wheel events were flagged by Windows as sent by software. 1 min 00 s not accepted.");
    expect(signalSentence(signal("injected", false, 60, { injected_events: 48, of_events: 52, exempt: true }))).toBe(
      "48 of 52 key, button and wheel events were flagged by Windows as sent by software, over 1 min 00 s. This device is exempt from the rule. Still accepted.",
    );
    expect(signalSentence(signal("before_enrollment", true, 120, { segments: 2, earliest_seconds_before: 10800 }))).toBe(
      "2 segments start before this device was enrolled, by up to 3 h 00 min. 2 min 00 s not accepted.",
    );
    expect(signalSentence(signal("locked", true, 4, { stretches_ended_by_input: 1 }))).toBe(
      "The workstation was locked for 4 s. Not accepted. 1 stretch has no closing event and ends at the next input.",
    );
    expect(signalSentence(signal("replayed", true, 120, { segments: 2 }))).toContain("2 segments have exactly the same bytes");
    expect(signalSentence(signal("replayed", true, 60, { segments: 1 }))).toContain("1 segment has exactly");
    expect(signalSentence(signal("overlap", true, 178, { sessions: 1 }))).toContain("1 earlier session of this device");
    expect(signalSentence(signal("scripted", true, 300, { press_gaps: 59, mean_gap_ms: 1000 }))).toContain("59 presses came at almost identical gaps of about 1000 ms");
    expect(signalSentence(signal("blocked_app", true, 60, { apps: [{ app: "steam.exe", seconds: 60 }] }))).toContain("(steam.exe)");
  });

  it("says when a signal rejects nothing, and never guesses at a reason", () => {
    const s = signalSentence(signal("pointer_only", false, 600));
    expect(s).toContain("Still accepted");
    expect(signalSentence(signal("clock_anomalies", false, 0, { events_out_of_order: 3 }))).toContain("Nothing rejected");
    expect(signalSentence(signal("made_up", false, 0))).toContain("nothing rejected");
    expect(signalSentence(signal("made_up", true, 10))).toBe("10 s not accepted.");
    for (const kind of ["idle", "injected", "scripted", "replayed", "overlap"]) {
      expect(signalSentence(signal(kind, true, 60)).toLowerCase(), kind).not.toMatch(/fraud|cheat|dishonest/);
    }
  });

  it("sums up the largest rejection reasons", () => {
    expect(rejectionSummary({ rejected_by_reason: {} })).toBe("None");
    expect(rejectionSummary({ rejected_by_reason: { idle: 720, injected: 190, locked: 20 } })).toBe("Idle 12 min 00 s, Injected input 3 min 10 s, 1 more");
  });

  it("adds up the rows it shows", () => {
    expect(ledgerTotals([])).toBe("0 s accepted, 0 s not accepted, 0 s pending.");
    expect(
      ledgerTotals([
        { payable_seconds: 3600, rejected_seconds: 60, pending_seconds: 8 },
        { payable_seconds: 1800, rejected_seconds: 0, pending_seconds: 0 },
      ]),
    ).toBe("1 h 30 min accepted, 1 min 00 s not accepted, 8 s pending.");
  });
});

describe("timeline marks", () => {
  it("turns signal spans into session-clock marks in time order", () => {
    const marks = ledgerMarks([signal("idle", true, 60, {}, [[300, 360]]), signal("pointer_only", false, 30, {}, [[10, 40]]), signal("clock_anomalies", false, 0)]);
    expect(marks).toEqual([
      { start: 100_000_000, end: 400_000_000, kind: "pointer_only", rejects: false },
      { start: 3_000_000_000, end: 3_600_000_000, kind: "idle", rejects: true },
    ]);
  });
});

describe("wire mapping", () => {
  it("fills defaults and drops spans that are not spans", () => {
    const s = toSignal({ kind: "idle", rejects: true, seconds: 5, spans: [[1, 2], [3, 3], ["a", 4], null, [5, 9]] });
    expect(s.spans).toEqual([
      [1, 2],
      [5, 9],
    ]);
    expect(toSignal({}).kind).toBe("unknown");
    const l = toSessionLedger({ session_id: "s", accepted_seconds: 100, adjusted_seconds: -10, rejected_by_reason: { idle: 20, odd: "x", zero: 0 }, signals: [null, { kind: "idle" }] });
    expect(l.payable_seconds).toBe(90);
    expect(l.rejected_by_reason).toEqual({ idle: 20 });
    expect(l.signals).toHaveLength(1);
    expect(l.deleted_at).toBeNull();
    expect(toDeviceLedger({ device_id: "d", name: null, accepted_seconds: 5 }).name).toBeNull();
    expect(toDeletion({ id: 3, scope: "device", dry_run: true, state: "preview", found: { sessions: 2 } })).toEqual({
      id: 3,
      scope: "device",
      dry_run: true,
      state: "preview",
      found: { sessions: 2, segments: 0, stored_bytes: 0, uploads_in_progress: 0, ledger_payable_seconds: 0 },
    });
  });
});

describe("deleting", () => {
  it("asks for every field before it asks the server", () => {
    expect(missingField("", "maria", "why")).toContain("admin token");
    expect(missingField("t", " ", "why")).toContain("your name");
    expect(missingField("t", "maria", "")).toContain("reason");
    expect(missingField("t", "maria", "why")).toBeNull();
  });

  it("is confirmed only by the last 8 characters of the id", () => {
    const id = "3F2A9C1E-0000-4000-8000-0000A1B2C3D4";
    expect(confirmWord(id)).toBe("a1b2c3d4");
    expect(confirmed(" A1B2C3D4 ", id)).toBe(true);
    expect(confirmed("a1b2c3d", id)).toBe(false);
    // The start of the id is shared by ids made at the same time.
    expect(confirmed("3f2a9c1e", id)).toBe(false);
    expect(confirmWord("3F2A9C1E-0000-4000-8000-0000FFFFFFFF")).not.toBe(confirmWord(id));
    expect(confirmed("", id)).toBe(false);
    expect(confirmed("", "")).toBe(false);
    expect(confirmed("abc", "abc")).toBe(false);
  });

  it("says what goes, what stays, and that it cannot be undone", () => {
    const found = { sessions: 3, segments: 412, stored_bytes: 5_200_000_000, uploads_in_progress: 1, ledger_payable_seconds: 7500 };
    const session = deletionSummary("session", found);
    expect(session[0]).toBe("412 segments: video and input files, 5.20 GB stored.");
    expect(session).toContain("1 upload in progress will be refused.");
    expect(session.join(" ")).toContain("The ledger keeps its entries and totals (2 h 05 min accepted)");
    expect(session[session.length - 1]).toBe("This cannot be undone.");
    expect(session).toContain("What is final is assessed one last time before it goes.");
    // Nothing is said about time that is not final when there is none.
    expect(session.join(" ")).not.toContain("not final");
    const pending = deletionSummary("session", { ...found, not_final_seconds: 185 });
    expect(pending).toContain("3 min 05 s uploaded but not final yet is not assessed and will not be on the ledger.");
    const device = deletionSummary("device", { ...found, uploads_in_progress: 0 });
    expect(device[0]).toBe("3 sessions and the device itself. Its token stops working.");
    expect(device.join(" ")).not.toContain("in progress");
  });
});

describe("requests", () => {
  /** Everything the page has stored, as the browser would hold it. */
  let stored: Map<string, string>;
  const signIn = (base: string) => authStore.set({ base, token: "viewer-token" }, false);
  beforeEach(() => {
    stored = new Map();
    const storage = { getItem: (k: string) => stored.get(k) ?? null, setItem: (k: string, v: string) => void stored.set(k, v), removeItem: (k: string) => void stored.delete(k) };
    vi.stubGlobal("sessionStorage", storage);
    vi.stubGlobal("localStorage", storage);
    vi.stubGlobal("location", { origin: "http://localhost" });
  });
  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it("sends a deletion with the admin token it was given, not the viewer token, and stores neither", async () => {
    signIn("https://capture.example.com");
    const before = JSON.stringify([...stored]);
    const calls: { url: string; init: RequestInit }[] = [];
    vi.stubGlobal("fetch", async (url: string, init: RequestInit) => {
      calls.push({ url, init });
      return new Response(JSON.stringify({ id: 9, scope: "session", dry_run: true, state: "preview", found: { sessions: 1, segments: 2 } }), { status: 200 });
    });
    const d = await new HttpApi().requestDeletion("admin-token", { scope: "session", session_id: "abc", actor: "maria", reason: "asked", dry_run: true });
    expect(d.found.segments).toBe(2);
    expect(calls).toHaveLength(1);
    expect(calls[0].url).toBe("https://capture.example.com/v1/admin/deletions");
    expect(calls[0].init.method).toBe("POST");
    expect((calls[0].init.headers as Record<string, string>).Authorization).toBe("Bearer admin-token");
    expect(JSON.parse(calls[0].init.body as string)).toEqual({ scope: "session", session_id: "abc", actor: "maria", reason: "asked", dry_run: true });
    expect(JSON.stringify([...stored])).toBe(before);
    expect(before).toContain("viewer-token");
    expect(JSON.stringify([...stored])).not.toContain("admin-token");
  });

  it("passes the server's refusal on with its code", async () => {
    signIn("");
    vi.stubGlobal("fetch", async () => new Response(JSON.stringify({ error: "forbidden", message: "no admin token is configured" }), { status: 403 }));
    await expect(new HttpApi().requestDeletion("x", { scope: "device", device_id: "d", actor: "a", reason: "r", dry_run: false })).rejects.toMatchObject({ status: 403, code: "forbidden" });
  });

  it("reads a session's ledger, and takes 404 for not assessed yet", async () => {
    signIn("");
    vi.stubGlobal("fetch", async (url: string) =>
      String(url).includes("/missing")
        ? new Response(JSON.stringify({ error: "not_found", message: "no ledger" }), { status: 404 })
        : new Response(JSON.stringify({ session_id: "s", accepted_seconds: 60, signals: [], entry_list: [{ id: 1, seq: 1, kind: "assessment", accepted_delta_seconds: 60 }] }), { status: 200 }),
    );
    const api = new HttpApi();
    expect(await api.getSessionLedger("missing")).toBeNull();
    const l = await api.getSessionLedger("s");
    expect(l?.entry_list[0].accepted_delta_seconds).toBe(60);
    vi.stubGlobal("fetch", async () => new Response("{}", { status: 500 }));
    await expect(api.getSessionLedger("s")).rejects.toBeInstanceOf(ApiFailure);
  });
});
