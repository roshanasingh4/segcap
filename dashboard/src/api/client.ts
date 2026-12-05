import type { ApiError, Device, InputEvent, SessionDetail, SessionSummary } from "./types";

export interface Api {
  readonly demo: boolean;
  listSessions(): Promise<SessionSummary[]>;
  getSession(id: string): Promise<SessionDetail>;
  segmentEvents(id: string, index: number): Promise<InputEvent[]>;
  listDevices(): Promise<Device[]>;
  /** Absolute playlist URL, or null when there is no real video (demo mode). */
  playlistUrl(id: string): string | null;
  /** Bearer token for media requests made by hls.js. */
  token(): string | null;
}

export class ApiFailure extends Error {
  constructor(
    readonly status: number,
    readonly code: string,
    message: string,
  ) {
    super(message);
  }
  get unauthorized(): boolean {
    return this.status === 401 || this.code === "unauthorized";
  }
  get offline(): boolean {
    return this.status === 0;
  }
}

const TOKEN_KEY = "segcap.viewer_token";
const BASE_KEY = "segcap.api_base";

export const tokenStore = {
  get: (): string | null => localStorage.getItem(TOKEN_KEY),
  set: (t: string) => localStorage.setItem(TOKEN_KEY, t.trim()),
  clear: () => localStorage.removeItem(TOKEN_KEY),
};

/**
 * API base URL. Same origin by default (the server serves this dashboard).
 * Override once with `?api=https://host:port`; it is remembered. `?api=`
 * with an empty value resets to same origin.
 */
export function resolveApiBase(search = location.search): string {
  const q = new URLSearchParams(search);
  if (q.has("api")) {
    const v = (q.get("api") ?? "").replace(/\/+$/, "");
    if (v) localStorage.setItem(BASE_KEY, v);
    else localStorage.removeItem(BASE_KEY);
    return v;
  }
  return localStorage.getItem(BASE_KEY) ?? "";
}

export class HttpApi implements Api {
  readonly demo = false;
  constructor(private readonly base: string) {}

  token(): string | null {
    return tokenStore.get();
  }

  private async get<T>(path: string): Promise<T> {
    let res: Response;
    try {
      res = await fetch(this.base + path, {
        headers: { Authorization: `Bearer ${this.token() ?? ""}`, Accept: "application/json" },
      });
    } catch {
      throw new ApiFailure(0, "offline", `Could not reach the server at ${this.base || location.origin}.`);
    }
    if (!res.ok) {
      let body: Partial<ApiError> = {};
      try {
        body = (await res.json()) as ApiError;
      } catch {
        /* non-JSON error body */
      }
      throw new ApiFailure(res.status, body.error ?? "internal", body.message ?? `${res.status} ${res.statusText}`);
    }
    return (await res.json()) as T;
  }

  async listSessions(): Promise<SessionSummary[]> {
    const r = await this.get<{ sessions: SessionSummary[] }>("/v1/sessions?limit=50");
    return r.sessions;
  }

  getSession(id: string): Promise<SessionDetail> {
    return this.get<SessionDetail>(`/v1/sessions/${encodeURIComponent(id)}`);
  }

  segmentEvents(id: string, index: number): Promise<InputEvent[]> {
    return this.get<InputEvent[]>(`/v1/sessions/${encodeURIComponent(id)}/segments/${index}/events`);
  }

  async listDevices(): Promise<Device[]> {
    const r = await this.get<{ devices: Device[] } | Device[]>("/v1/devices");
    return Array.isArray(r) ? r : r.devices;
  }

  playlistUrl(id: string): string {
    const base = this.base || location.origin;
    return `${base}/v1/sessions/${encodeURIComponent(id)}/playlist.m3u8`;
  }
}
