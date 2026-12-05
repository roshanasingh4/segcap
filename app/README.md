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
    src/engine.rs     Engine trait, MockEngine, RealEngine (not wired yet)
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
npm run tauri dev -- --features mock-engine   # run with the simulated recorder
npm run tauri build           # Windows: NSIS installer in src-tauri/target/release/bundle
npm run dev                   # UI only, in a browser, with a simulated recorder
```

### Which engine runs

| Build or environment | Engine |
| --- | --- |
| default (`mock-engine` feature off) | `RealEngine` |
| `--features mock-engine`, or `SEGCAP_MOCK=1` at run time | `MockEngine` |

`RealEngine` is not wired to the capture crates yet. Every action returns
`internal: recorder engine not available in this build`, shown in the
window; it never panics, so the app still opens, enrolls nothing and quits
cleanly. Whenever `MockEngine` runs, `Status.simulated` is true and the
window shows a permanent strip: "Simulated recorder. Nothing is captured or
uploaded." The tray tooltip ends with "(simulated)".

`MockEngine` starts like a fresh install: not enrolled, no sessions. Its
enrollment only checks the address and key format. `SEGCAP_MOCK_DEMO=1`
starts it enrolled with two past sessions; `SEGCAP_MOCK_RECOVERY=1` adds a
crash recovery report on launch.

On Linux, `cargo check` in `src-tauri` needs
`libwebkit2gtk-4.1-dev libayatana-appindicator3-dev librsvg2-dev`.

The browser preview (`npm run dev`, then open http://localhost:1420) uses
`ui/src/preview.ts`, a TypeScript mirror of `MockEngine`. It starts
unenrolled. Flags: `?demo=1` (enrolled, two past sessions),
`?recording=<seconds>`, `?recovery=1`, `?paused=1`, `?hotkey=0` (shortcut
held by another app), `?view=settings|sessions`.

## Behaviour

- **Single instance.** A second launch focuses the running window and exits
  (`tauri-plugin-single-instance`).
- **Closing the window** hides it; recording continues and the tray icon
  stays. Quit from the tray. Quitting hides the window, stops a running
  session off the main thread so the last segment is sealed, then exits
  (also if the stop fails: crash recovery covers it next launch). A second
  Quit while that runs is ignored.
- **Tray menu:** Start recording / Stop recording, Show segcap, Quit segcap.
  The toggle reads "Starting..." or "Stopping..." and is disabled while a
  change is under way, and disabled when the device is not enrolled. Left
  click shows the window. The tooltip shows the state, for example
  `segcap: recording 00:24:13` or `segcap: stopped, uploading 3 segments`.
  Tray handles are cloned out of their lock before any tray call, so a tray
  update from the status thread cannot deadlock with the main thread.
- **Input logging pause.** A global shortcut (default `Ctrl+Shift+F9`,
  `tauri-plugin-global-shortcut`) pauses and resumes input logging from any
  app. Video keeps recording while input logging is paused. The window says
  plainly what is logged: "Logs key codes, mouse activity and the focused
  window with the video", and that pausing stops all of it: keys, mouse,
  focus and window titles.
- **Shortcut registration.** A new shortcut is registered before the old one
  is released, and the old one is released only after the new one works and
  the settings are saved; any failure leaves the previous shortcut working.
  `Status.hotkey_registered` is false when no shortcut could be registered
  (for example another app holds it at launch); the window then hides the
  shortcut from the pause button and shows a warning with a link to
  Settings. Saving other settings is not blocked by a shortcut that was
  already failing and was not changed.
- **Server address.** Validated with the `url` crate: https, or http only
  for a loopback host; user info, paths, queries and fragments are refused.
  The origin is stored. Only `enroll` changes it; `save_settings` keeps the
  stored value whatever the UI sends. The data folder must be an absolute
  path.
- **Errors** stay in the message bar until dismissed. Confirmations fade
  after six seconds.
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
| `save_settings` | `{ settings }` | `Settings` | Validates, registers a changed pause shortcut, persists; keeps `server_url` |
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

`RealEngine` in `src-tauri/src/engine.rs` implements `Engine` with bodies
that return `ENGINE_UNAVAILABLE`; each method's comment says which crate and
call it needs. It is already selected in default builds (`run`, inside
`setup`, in `src-tauri/src/lib.rs`). The app layer already handles threading (slow calls run on a
blocking pool), the 500 ms status push, tray updates and event forwarding
through the `EventSink`.

## Checks

```sh
cd app && npm ci && npm run build
cd app/src-tauri
cargo fmt --check
cargo clippy --all-targets -- -D warnings && cargo test
cargo clippy --all-targets --features mock-engine -- -D warnings && cargo test --features mock-engine
```
