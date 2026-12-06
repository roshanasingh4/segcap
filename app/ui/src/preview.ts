/**
 * Browser preview of the recorder, mirroring MockEngine in
 * app/src-tauri/src/engine.rs. Used by `npm run dev` outside Tauri and for
 * screenshots. Like MockEngine it starts unenrolled with no history.
 * Query flags: `demo=1` starts enrolled with two past sessions,
 * `recording=<seconds>` starts already recording (implies demo),
 * `recovery=1` shows a crash recovery report (implies demo: the report
 * names a past session), `files=1` shows segments
 * with missing and returned files, `paused=1` starts with input
 * logging paused, `hotkey=0` simulates a shortcut another app holds,
 * `update=ready|required|downloading|held|halted|failed|local` sets what the
 * About section shows (default: a stable build that is up to date).
 */
import type { Backend } from "./backend";
import type { AppRule, Commands, Events, RecentSession, RedactionReason, SegmentTile, Settings, Status, UpdateStatus } from "./types";

const HNS = 10_000_000;
const SEGMENT_MS = 4000;

/** A short stand-in for the engine's built-in list. */
const BUILT_IN: AppRule[] = [{ exe: "1Password.exe" }, { exe: "Bitwarden.exe" }, { exe: "KeePassXC.exe" }, { exe: "msedge.exe", title: "[InPrivate]" }, { exe: "firefox.exe", title: "Private Browsing" }];

export class PreviewBackend implements Backend {
  readonly preview = true;
  private listeners = new Map<keyof Events, Set<(p: never) => void>>();
  private settings: Settings = {
    server_url: "",
    local_only: false,
    fps: 30,
    bitrate_kbps: null,
    segment_seconds: 4,
    encoder: "auto",
    capture_method: "auto",
    audio: true,
    data_dir: "C:\\Users\\editor\\AppData\\Local\\segcap-data",
    storage: { min_free_gb: 5, backlog_quota_gb: 50 },
    startup: { autostart: false, resume_recording: false },
    uploads: { paused: false, limit_kbps: 0, metered: "pause", metered_limit_kbps: 1000, on_battery: false },
    input_logging: true,
    record_window_titles: true,
    pause_hotkey: "Ctrl+Shift+F9",
    redaction: {
      blocklist: BUILT_IN.map((r) => ({ ...r })),
      allow_only: false,
      allowlist: [],
    },
  };
  private enrolled = false;
  private redaction: RedactionReason | null = null;
  private hotkeyOk = true;
  private recording = false;
  private startedAt = 0;
  private lastSeal = 0;
  private next = 0;
  private tiles: SegmentTile[] = [];
  private queue: { index: number; size: number; sent: number }[] = [];
  private verifyAt: { index: number; at: number }[] = [];
  private rate = 0;
  private recovery: Status["recovery"] = null;
  private files = false;
  private update: UpdateStatus = {
    version: "0.1.0",
    channel: "stable",
    commit: "1a2b3c4",
    enabled: true,
    disabled_reason: null,
    phase: "idle",
    last_check: Math.floor(Date.now() / 1000) - 5400,
    outcome: { kind: "up_to_date", message: "segcap is up to date." },
    available: null,
    downloaded_bytes: 0,
    total_bytes: null,
  };
  private seed = 7;
  private sessions: RecentSession[] = [
    { session_id: "0193a3b0-1f52-7c88-8e21-94d0b6f3a210", started_at: new Date(Date.now() - 20 * 3600e3).toISOString(), duration_hns: 868 * HNS, state: "interrupted", segments: 87, verified_segments: 86, lost_segments: 1 },
    { session_id: "01939e10-5a2b-7c41-a0f3-8b7e6d5c4a31", started_at: new Date(Date.now() - 30 * 3600e3).toISOString(), duration_hns: 3124 * HNS, state: "stopped", segments: 313, verified_segments: 313, lost_segments: 0 },
  ];

  constructor(q: URLSearchParams) {
    const rec = Number(q.get("recording"));
    if (q.get("demo") === "1" || rec > 0 || q.get("recovery") === "1") {
      this.enrolled = true;
      this.settings.server_url = "https://capture.example.com";
    } else {
      this.sessions = [];
    }
    if (q.get("hotkey") === "0") this.hotkeyOk = false;
    this.previewUpdate(q.get("update"));
    if (q.get("paused") === "1") this.settings.input_logging = false;
    // ?redaction=blocked_app shows the recorder as it looks while leaving something out.
    this.redaction = q.get("redaction") as RedactionReason | null;
    if (q.get("recovery") === "1") {
      this.recovery = { session_id: this.sessions[0].session_id, kept_segments: 6, missing_segments: q.get("files") === "1" ? 2 : 0, unreachable_segments: q.get("files") === "1" ? 1 : 0, repaired_segments: 1, lost_segments: 0, recovered_at: new Date().toISOString() };
    }
    this.files = q.get("files") === "1";
    if (rec > 0) {
      this.start();
      this.startedAt = performance.now() - rec * 1000;
      // Pretend the earlier segments went through the pipeline.
      const n = Math.floor((rec * 1000) / SEGMENT_MS);
      this.next = n;
      this.lastSeal = performance.now() - ((rec * 1000) % SEGMENT_MS);
      this.tiles = [];
      for (let i = Math.max(0, n - 11); i <= n; i++) {
        const age = n - i;
        const state = age === 0 ? "recording" : age <= 2 ? "sealed" : age === 3 ? "uploading" : age === 4 ? "uploaded" : "verified";
        this.tiles.push({ index: i, state, recovered: false, duration_hns: 4 * HNS, size_bytes: 2_600_000 });
        if (state === "sealed" || state === "uploading") this.queue.unshift({ index: i, size: 2_600_000, sent: state === "uploading" ? 1_200_000 : 0 });
      }
      this.queue.sort((a, b) => a.index - b.index);
    }
    setInterval(() => this.tick(), 250);
    setInterval(() => (this.recording || this.queue.length) && this.emit("status", this.status()), 500);
  }

  private previewUpdate(flag: string | null) {
    const u = this.update;
    const offer = { version: "0.2.0", notes: "Faster recovery after a crash.\nFixes the pause shortcut on some keyboards.", required: false };
    switch (flag) {
      case "ready":
      case "required":
        Object.assign(u, { phase: "ready", available: { ...offer, required: flag === "required" } });
        u.outcome = { kind: "available", message: flag === "required" ? "Version 0.2.0 is available. This version is no longer supported; install the update soon." : "Version 0.2.0 is available." };
        break;
      case "downloading":
        Object.assign(u, { phase: "downloading", available: offer, downloaded_bytes: 4_200_000, total_bytes: 9_800_000 });
        u.outcome = { kind: "available", message: "Version 0.2.0 is available." };
        break;
      case "held":
        u.outcome = { kind: "held", message: "Version 0.2.0 is rolling out gradually (25 % of installs so far). This PC gets it later." };
        break;
      case "halted":
        u.outcome = { kind: "halted", message: "Updates on this channel are paused by the publisher. Nothing was installed." };
        break;
      case "failed":
        u.outcome = { kind: "failed", message: "Version 0.2.0 could not be downloaded or verified (the signature verification failed). Nothing was installed; segcap keeps running this version and tries again later." };
        break;
      case "local":
        Object.assign(u, { channel: null, commit: null, enabled: false, disabled_reason: "This is a local build. It does not update itself.", last_check: null, outcome: null });
        break;
    }
  }

  private rand() {
    this.seed = (this.seed * 16807) % 2147483647;
    return this.seed / 2147483647;
  }

  private emit<K extends keyof Events>(k: K, p: Events[K]) {
    for (const cb of this.listeners.get(k) ?? []) (cb as (p: Events[K]) => void)(p);
  }

  async listen<K extends keyof Events>(event: K, cb: (payload: Events[K]) => void): Promise<() => void> {
    if (!this.listeners.has(event)) this.listeners.set(event, new Set());
    this.listeners.get(event)!.add(cb as never);
    return () => this.listeners.get(event)!.delete(cb as never);
  }

  private tile(i: number) {
    return this.tiles.find((t) => t.index === i);
  }

  private start() {
    this.recording = true;
    this.startedAt = performance.now();
    this.lastSeal = performance.now();
    this.next = 0;
    this.tiles = [{ index: 0, state: "recording", recovered: false, duration_hns: 0, size_bytes: 0 }];
  }

  private tick() {
    const now = performance.now();
    if (this.recording && now - this.lastSeal >= SEGMENT_MS) {
      this.lastSeal = now;
      const index = this.next;
      const size = Math.round(2_600_000 * (0.8 + this.rand() * 0.4));
      const t = this.tile(index);
      if (t) Object.assign(t, { state: "sealed", size_bytes: size, duration_hns: 4 * HNS });
      this.queue.push({ index, size, sent: 0 });
      this.next++;
      this.tiles.push({ index: this.next, state: "recording", recovered: false, duration_hns: 0, size_bytes: 0 });
      if (this.tiles.length > 12) this.tiles.shift();
      this.emit("segment_sealed", { index, duration_hns: 4 * HNS, size_bytes: size, recovered: false });
    }
    const q = this.settings.uploads.paused ? undefined : this.queue[0];
    if (q) {
      const chunk = 400_000 + this.rand() * 600_000;
      q.sent = Math.min(q.size, q.sent + chunk);
      this.rate = chunk * 4;
      const t = this.tile(q.index);
      if (q.sent >= q.size) {
        this.queue.shift();
        if (t) t.state = "uploaded";
        this.verifyAt.push({ index: q.index, at: now + 1200 });
      } else if (t) t.state = "uploading";
    } else this.rate = 0;
    for (const v of this.verifyAt.filter((v) => v.at <= now)) {
      const t = this.tile(v.index);
      if (t) t.state = "verified";
    }
    this.verifyAt = this.verifyAt.filter((v) => v.at > now);
  }

  private status(): Status {
    const rec = this.recording;
    return {
      state: rec ? "recording" : "idle",
      session_id: rec ? "0193b1c4-77aa-7d10-9b3e-5c2f1a0e9d84" : null,
      elapsed_hns: rec ? Math.round((performance.now() - this.startedAt) * 10_000) : 0,
      fps: this.settings.fps,
      current_segment: rec ? this.next : null,
      recent_segments: this.tiles.map((t) => ({ ...t })),
      cpu_percent: rec ? 3.4 + this.rand() * 1.8 : this.queue.length ? 0.9 : 0.2,
      gpu_percent: rec ? 5.9 + this.rand() * 2.2 : 0,
      encoder_name: this.settings.encoder === "software" ? "Microsoft H.264 Video Encoder MFT" : "NVIDIA H.264 Encoder MFT",
      hardware_encoder: this.settings.encoder !== "software",
      input_logging: this.settings.input_logging,
      redaction: rec ? this.redaction : null,
      backlog_segments: this.queue.length,
      backlog_bytes: this.queue.reduce((a, q) => a + q.size - q.sent, 0),
      upload_rate_bps: this.rate,
      uploaded_bytes: 0,
      verified_segments: 0,
      upload_error: null,
      uploads: {
        waiting: this.settings.uploads.paused ? "paused" : null,
        message: this.settings.uploads.paused ? "Uploads are paused. Recordings stay on this PC until uploads are resumed." : null,
        needs_enrollment: false,
        refused_sessions: 0,
        paused: this.settings.uploads.paused,
        limit_bytes_per_sec: (this.settings.uploads.limit_kbps * 1000) / 8,
        metered: false,
        on_battery: false,
      },
      waiting_for_files_segments: this.files ? 2 : 0,
      events_lost_segments: this.files ? 3 : 0,
      events_files_returned: this.files ? 1 : 0,
      lost_files_kept: this.files ? 1 : 0,
      last_error: null,
      resuming: null,
      notices: [],
      enrolled: this.enrolled,
      local_only: this.settings.local_only,
      device_name: this.enrolled ? "EDIT-BAY-04" : "",
      restart_required: null,
      storage: {
        free_bytes: 412 * 2 ** 30,
        min_free_bytes: this.settings.storage.min_free_gb * 2 ** 30,
        backlog_quota_bytes: this.settings.storage.backlog_quota_gb ? this.settings.storage.backlog_quota_gb * 2 ** 30 : null,
        blocked: null,
        message: null,
      },
      recovery: this.recovery,
      simulated: true,
      hotkey_registered: this.hotkeyOk,
      self_capture: "excluded",
    };
  }

  async invoke<K extends keyof Commands>(cmd: K, ...args: unknown[]): Promise<Commands[K]["result"]> {
    const a = args[0] as Record<string, unknown> | undefined;
    const r = await this.run(cmd, a);
    return r as Commands[K]["result"];
  }

  private async run(cmd: keyof Commands, a?: Record<string, unknown>): Promise<unknown> {
    switch (cmd) {
      case "get_status":
        return this.status();
      case "start_recording":
        if (!this.enrolled) throw { code: "invalid", message: "Enroll this device with a server before recording." };
        this.start();
        return this.status();
      case "stop_recording": {
        const partial = performance.now() - this.lastSeal;
        const t = this.tile(this.next);
        if (t) Object.assign(t, { state: "sealed", duration_hns: partial * 10_000 });
        this.queue.push({ index: this.next, size: Math.max(1, Math.round(partial * 650)), sent: 0 });
        this.sessions.unshift({
          session_id: "0193b1c4-77aa-7d10-9b3e-5c2f1a0e9d84",
          started_at: new Date(Date.now() - (performance.now() - this.startedAt)).toISOString(),
          duration_hns: Math.round((performance.now() - this.startedAt) * 10_000),
          state: "stopped",
          segments: this.next + 1,
          verified_segments: this.next + 1 - this.queue.length,
          lost_segments: 0,
        });
        this.recording = false;
        return this.status();
      }
      case "set_input_logging":
        this.settings.input_logging = Boolean(a?.enabled);
        return this.status();
      case "set_uploads_paused":
        this.settings.uploads.paused = Boolean(a?.paused);
        return this.status();
      case "choose_local_only":
        this.settings.local_only = true;
        return this.status();
      case "take_missed_errors":
        return [];
      case "get_settings":
        return { ...this.settings };
      case "builtin_blocklist":
        return BUILT_IN.map((r) => ({ ...r }));
      case "save_settings": {
        const s = a?.settings as Settings;
        if (![15, 24, 30, 60].includes(s.fps)) throw { code: "invalid", message: "Frame rate must be 15, 24, 30 or 60 fps." };
        if (!s.data_dir.trim()) throw { code: "invalid", message: "Choose a data folder for segments and the journal." };
        if (!/^([a-z]:\\|\\\\|\/)/i.test(s.data_dir.trim())) throw { code: "invalid", message: "Enter the data folder as a full path, for example C:\\Users\\you\\AppData\\Local\\segcap-data." };
        if (!Number.isInteger(s.storage.min_free_gb) || s.storage.min_free_gb < 1 || s.storage.min_free_gb > 1024) throw { code: "invalid", message: "Keep between 1 and 1024 GB of the disk free." };
        if (!Number.isInteger(s.storage.backlog_quota_gb) || s.storage.backlog_quota_gb < 0 || s.storage.backlog_quota_gb > 16384) throw { code: "invalid", message: "Set the backlog limit between 1 and 16384 GB, or 0 for no limit." };
        if (s.uploads.limit_kbps !== 0 && (s.uploads.limit_kbps < 64 || s.uploads.limit_kbps > 100_000_000)) throw { code: "invalid", message: "Set the upload limit to at least 0.064 Mbit/s, or 0 for no limit." };
        if (s.uploads.metered_limit_kbps < 64 || s.uploads.metered_limit_kbps > 100_000_000) throw { code: "invalid", message: "Set the limit for metered connections to at least 0.064 Mbit/s." };
        if (!s.pause_hotkey.trim()) throw { code: "invalid", message: "Set a shortcut for pausing input logging, for example Ctrl+Shift+F9." };
        if (s.redaction.allow_only && !s.redaction.allowlist.length) throw { code: "invalid", message: "Add at least one program to record, or turn off recording only listed programs: with an empty list nothing would be recorded." };
        if (s.pause_hotkey !== this.settings.pause_hotkey) this.hotkeyOk = true;
        // Only enroll changes the server.
        this.settings = { ...s, server_url: this.settings.server_url, local_only: s.local_only || this.settings.local_only };
        return { ...this.settings };
      }
      case "enroll": {
        const url = serverOrigin(String(a?.serverUrl ?? ""));
        if (String(a?.enrollKey ?? "").trim().length < 8) throw { code: "invalid", message: "The enrollment key is too short. Copy SEGCAP_ENROLL_KEY from the server's environment." };
        await new Promise((r) => setTimeout(r, 700));
        this.enrolled = true;
        this.settings.server_url = url;
        return { device_id: "5f0c2a9e-3b71-4d6a-b0e4-1a7c9d22e801", device_name: "EDIT-BAY-04", server_url: url };
      }
      case "list_recent_sessions":
        return this.sessions.slice(0, 5);
      case "dismiss_recovery":
        this.recovery = null;
        return null;
      case "open_dashboard":
        window.open(this.settings.server_url || "about:blank", "_blank", "noopener");
        return null;
      case "get_update_status":
        return { ...this.update };
      case "check_for_updates":
        if (!this.update.enabled || this.update.phase !== "idle") return { ...this.update };
        this.update.phase = "checking";
        this.emit("update", { ...this.update });
        await new Promise((r) => setTimeout(r, 900));
        Object.assign(this.update, { phase: "idle", last_check: Math.floor(Date.now() / 1000), outcome: { kind: "up_to_date", message: "segcap is up to date." } });
        this.emit("update", { ...this.update });
        return { ...this.update };
      case "install_update":
        if (this.recording) throw { code: "busy", message: "Stop recording to install the update. It is also installed when you quit segcap." };
        if (this.update.phase !== "ready") throw { code: "invalid", message: "No update is ready to install." };
        this.update.phase = "installing";
        this.emit("update", { ...this.update });
        return null;
    }
  }
}

/** Mirrors normalize_server_url in engine.rs: returns the origin or throws. */
export function serverOrigin(raw: string): string {
  const fail = (message: string) => ({ code: "invalid", message });
  const example = "Enter the server address with https://, for example https://capture.example.com.";
  let u: URL;
  try {
    u = new URL(raw.trim());
  } catch {
    throw fail(example);
  }
  const loopback = ["localhost", "127.0.0.1", "[::1]"].includes(u.hostname.toLowerCase());
  if (u.protocol === "http:" && !loopback) throw fail("Use https:// for the server address. Plain http works only for localhost.");
  if (u.protocol !== "https:" && u.protocol !== "http:") throw fail(example);
  if (u.username || u.password) throw fail("Remove the user name and password from the server address; the enrollment key goes in its own field.");
  if (u.search || u.hash || raw.includes("#") || u.pathname !== "/") throw fail("Enter only the server address, without a path, for example https://capture.example.com.");
  return u.origin;
}
