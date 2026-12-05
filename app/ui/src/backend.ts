import type { Commands, Events } from "./types";

export interface Backend {
  readonly preview: boolean;
  invoke<K extends keyof Commands>(cmd: K, ...args: Commands[K]["args"] extends undefined ? [] : [Commands[K]["args"]]): Promise<Commands[K]["result"]>;
  listen<K extends keyof Events>(event: K, cb: (payload: Events[K]) => void): Promise<() => void>;
}

/** Inside the Tauri webview: real IPC. */
async function tauriBackend(): Promise<Backend> {
  const { invoke } = await import("@tauri-apps/api/core");
  const { listen } = await import("@tauri-apps/api/event");
  return {
    preview: false,
    invoke: (cmd, ...args) => invoke(cmd, args[0] as Record<string, unknown> | undefined),
    listen: (event, cb) => listen(event, (e) => cb(e.payload as never)),
  } as Backend;
}

export async function connect(): Promise<Backend> {
  if ("__TAURI_INTERNALS__" in window) return tauriBackend();
  // In a plain browser (vite dev, screenshots), simulate the recorder.
  const { PreviewBackend } = await import("./preview");
  return new PreviewBackend(new URLSearchParams(location.search));
}
