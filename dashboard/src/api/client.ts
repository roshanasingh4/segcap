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

const AUTH_KEY = "segcap.auth";

/** The viewer token and the server it belongs to, stored as one record. */
export interface AuthRecord {
  /** Origin of the API server, or "" for the same origin as the dashboard. */
  base: string;
  token: string;
}

/** Build-time API base (`VITE_API_BASE`); same origin when unset. */
export const DEFAULT_BASE: string = normalizeBase(import.meta.env.VITE_API_BASE ?? "") ?? "";

/**
 * Validates a server address and returns its origin. https is required,
 * except plain http on the local machine. "" means same origin. Returns null
 * when invalid. The base is never read from the page URL, so a crafted link
 * cannot send the token to another host.
 */
export function normalizeBase(raw: string): string | null {
  const t = raw.trim();
  if (!t) return "";
  let u: URL;
  try {
    u = new URL(t);
  } catch {
    return null;
  }
  const loopback = u.hostname === "localhost" || u.hostname === "127.0.0.1" || u.hostname === "[::1]";
  if (u.protocol !== "https:" && !(u.protocol === "http:" && loopback)) return null;
  if (u.username || u.password) return null;
  return u.origin;
}

/**
 * Session storage by default; local storage only when the user ticks
 * "Keep me signed in on this browser". Changing the base always drops the
 * token, because a token is only ever sent to the server it was entered for.
 */
export const authStore = {
  get(): AuthRecord | null {
    for (const store of [sessionStorage, localStorage]) {
      const raw = store.getItem(AUTH_KEY);
      if (!raw) continue;
      try {
        const r = JSON.parse(raw) as AuthRecord;
        if (typeof r.token === "string" && r.token && normalizeBase(r.base) === r.base) return r;
      } catch {
        /* corrupt record */
      }
      store.removeItem(AUTH_KEY);
    }
    return null;
  },
  set(r: AuthRecord, keep: boolean): void {
    authStore.clear();
    (keep ? localStorage : sessionStorage).setItem(AUTH_KEY, JSON.stringify({ base: r.base, token: r.token.trim() }));
  },
  clear(): void {
    sessionStorage.removeItem(AUTH_KEY);
    localStorage.removeItem(AUTH_KEY);
  },
};

export class HttpApi implements Api {
  readonly demo = false;

  private get base(): string {
    return authStore.get()?.base ?? DEFAULT_BASE;
  }

  token(): string | null {
    return authStore.get()?.token ?? null;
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
