# segcap recorder app

The Windows recorder: a compact window (420 x 640) and a tray icon around the
capture and upload engine. Tauri 2, with the window UI in `ui/` (Vite and
TypeScript, same design tokens as the dashboard: `design/tokens.css`).
Design rationale: [`docs/design.md`](../docs/design.md).

```
app/
  package.json        UI build + Tauri CLI
  ui/                 window UI (vanilla TypeScript)
  src-tauri/          Rust shell: commands, tray, hotkey, Engine boundary
    src/engine.rs     Engine trait, MockEngine, RealEngine stub
    src/lib.rs        commands, events, tray, single instance
    tauri.conf.json   identifier dev.segcap.app, NSIS bundle
    icons/            generated from icons/mark.svg (npm run icons)
```

`src-tauri` is excluded from the root Cargo workspace because it needs
WebView system libraries; it depends on `segcap-core`, `segcap-capture` and
`segcap-uploader` by path.

## Build

```sh
cd app
npm ci
npm run build                 # typecheck + build ui/dist
npm run tauri dev             # run the app with MockEngine
npm run tauri build           # Windows: NSIS installer in src-tauri/target/release/bundle
npm run dev                   # UI only, in a browser, with a simulated recorder
```

On Linux, `cargo check` in `src-tauri` needs
`libwebkit2gtk-4.1-dev libayatana-appindicator3-dev librsvg2-dev`.

The browser preview (`npm run dev`, then open http://localhost:1420) uses
`ui/src/preview.ts`, a TypeScript mirror of `MockEngine`. Flags:
`?recording=<seconds>`, `?recovery=1`, `?paused=1`, `?firstrun=1`,
`?view=settings|sessions`.

`SEGCAP_MOCK_RECOVERY=1 npm run tauri dev` makes `MockEngine` report a crash
recovery on launch, which shows the recovery banner.

## Behaviour

- **Single instance.** A second launch focuses the running window and exits
  (`tauri-plugin-single-instance`).
- **Closing the window** hides it; recording continues and the tray icon
  stays. Quit from the tray. Quitting while recording stops the session
  first so the last segment is sealed cleanly.
- **Tray menu:** Start recording / Stop recording, Show segcap, Quit segcap.
  Left click shows the window. The tooltip shows the state, for example
  `segcap: recording 00:24:13` or `segcap: stopped, uploading 3 segments`.
- **Input logging pause.** A global shortcut (default `Ctrl+Shift+F9`,
  `tauri-plugin-global-shortcut`) pauses and resumes input logging from any
  app. Video keeps recording while input logging is paused. The window says
  plainly what is logged: key codes and clicks, which can reveal what was
  typed, so users should pause before typing anything private.
- **Window titles** are recorded by default and can be turned off in
  Settings; titles often contain document names.

## Commands

Invoked from the UI with `invoke(name, args)`. Argument keys are camelCase
on the JS side (Tauri converts them). Errors reject with
`{ "code": "invalid" | "busy" | "network" | "internal", "message": "..." }`;
`message` is written for the user.

| Command | Args | Returns | Notes |
| --- | --- | --- | --- |
| `get_status` | | `Status` | Cheap; also pushed as the `status` event |
| `start_recording` | | `Status` | Fails with `invalid` when not enrolled |
| `stop_recording` | | `Status` | Seals the open segment; uploads continue |
| `set_input_logging` | `{ enabled }` | `Status` | Video keeps recording |
| `get_settings` | | `Settings` | |
| `save_settings` | `{ settings }` | `Settings` | Validates, persists, re-registers the pause shortcut |
| `enroll` | `{ serverUrl, enrollKey }` | `Enrollment` | `POST /v1/devices`; the key is not stored |
| `list_recent_sessions` | | `RecentSession[]` | Last 5 |
| `open_dashboard` | `{ sessionId? }` | `null` | Opens `<server>/#/s/<id>` in the browser |
| `dismiss_recovery` | | `null` | Clears the recovery banner |

Types are defined in `src-tauri/src/engine.rs` and mirrored in
`ui/src/types.ts`.

## Events

| Event | Payload | When |
| --- | --- | --- |
| `status` | `Status` | Every 500 ms while recording or uploading, and after any state change |
| `segment_sealed` | `{ index, duration_hns, size_bytes, recovered }` | A segment file was closed, fsynced and hashed |
| `upload_progress` | `{ index, state, bytes_sent, bytes_total, backlog_segments, backlog_bytes, rate_bps }` | During uploads |
| `recovery_report` | `{ session_id, kept_segments, repaired_segments, lost_segments, recovered_at }` | After crash recovery on launch (also kept in `Status.recovery`) |
| `error` | `{ code, message }` | Engine, tray or shortcut failures |

## Wiring the real engine

`RealEngine` in `src-tauri/src/engine.rs` implements `Engine` with `todo!()`
bodies; each method's comment says which crate and call it needs. Swap it in
where `MockEngine::new` is called in `src-tauri/src/lib.rs` (`run`, inside
`setup`). The app layer already handles threading (slow calls run on a
blocking pool), the 500 ms status push, tray updates and event forwarding
through the `EventSink`.
