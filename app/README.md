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
    src/engine.rs     Engine trait, types shared with the UI, MockEngine
    src/real.rs       RealEngine: recorder, journal, recovery, uploader
    src/store.rs      settings and enrollment files, device token store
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

`RealEngine` records with `segcap-capture`, keeps the journal and crash
recovery of `segcap-core` and uploads with `segcap-uploader`; see "The real
engine" below. Whenever `MockEngine` runs, `Status.simulated` is true and the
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
  change is under way. Left
  click shows the window. The tooltip shows the state, for example
  `segcap: recording 00:24:13`, `segcap: stopped, uploading 3 segments` or,
  with no server, `segcap: not recording, 3 segments on this PC`.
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
| `start_recording` | | `Status` | Works without a server (recordings stay on this PC); `busy` if one is running |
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
| `upload_progress` | `{ index, state, bytes_sent, bytes_total, backlog_segments, backlog_bytes, rate_bps }` | During uploads (simulated engine only; the real one reports uploads through `status`) |
| `recovery_report` | `{ session_id, kept_segments, repaired_segments, lost_segments, recovered_at }` | After crash recovery on launch (also kept in `Status.recovery`) |
| `error` | `{ code, message }` | Engine, tray or shortcut failures |

## The real engine

`RealEngine` (`src-tauri/src/real.rs`) is selected in default builds.

- **Startup.** Loads `settings.json` from the config directory
  (`%APPDATA%\segcap`), takes the data directory's instance locks for as
  long as the app runs (default data directory `%LOCALAPPDATA%\segcap`),
  opens the journal and runs crash recovery. A session that was interrupted
  shows in the recovery banner (`Status.recovery`, until dismissed) and as
  "Interrupted" in recent sessions. If the data directory is in use or
  cannot be opened the app still starts; `Status.last_error` says why and
  recording fails with the same message.
- **Recording.** `start_recording` builds a `RecorderConfig` from the
  settings (frame rate, bitrate, 4 second segments by default, encoder,
  capture method, audio, window titles, input logging) and blocks while
  `Status.state` is `starting`; `stop_recording` blocks while it is
  `stopping` and the last segment is sealed. Both are called from the
  blocking pool, never the main thread. A monitor thread checks the
  recorder twice a second: if the pipeline failed it seals what was
  recorded, returns to `idle`, sets `Status.last_error` and emits `error`
  with code `recorder_failed`.
- **Uploads.** When enrolled, one `segcap-uploader` runs on a tokio runtime
  owned by the engine for the whole life of the app: uploads continue after
  a recording stops and resume from the journal after a restart. Every
  sealed segment wakes it. `Status` carries its backlog, rate, uploaded
  bytes, verified count and last error (`upload_error`). When not enrolled
  nothing is uploaded, `Status.enrolled` is false, `backlog_*` counts the
  segments kept on this PC and the window says "Not connected. Recordings
  stay on this PC."
- **Enrollment.** `enroll` validates the address, calls `POST /v1/devices`
  and stores the device token in Windows Credential Manager (`keyring`
  crate), keyed by the server address. The token is never written to
  `settings.json`, `enrollment.json` (device id and name) or a log. On other
  platforms, which are for development and CI only, the token goes to
  `device-token.json` in the config directory with mode 0600.
- **Settings** are written atomically (temp file, fsync, rename), one save
  at a time. Input logging applies to a running session at once, also when
  it is toggled while a recording is still starting; capture settings apply
  to the next session. `settings.json` is validated when it is loaded:
  values that cannot be used are replaced by defaults and
  `Status.last_error` says which.
- **Data folder and server changes.** Segments are only uploaded from the
  open data folder, to the server they were recorded for. Neither can
  change while a recording runs, and recording needs a restart once the
  folder was changed. Without a server the folder changes freely. When
  enrolled and segments are still waiting, a different folder or a
  different server fails with code `needs_confirmation` and a `backlog`
  object (`pending_segments`, `pending_bytes`, `old_server`, `folder`); the
  window then states what stays where and repeats the call with
  `confirmAbandonBacklog: true` only if the user agrees. A confirmed change
  deletes nothing: the old folder and journal stay as they are, a
  `backlog_abandoned` event is written to that journal and
  `Status.last_error` says what was left. A confirmed server change also
  moves the data folder setting to a new sibling folder and stops uploads
  until the restart, so nothing recorded for one server reaches another.
- **Quit** waits up to 15 seconds for a recording that is starting, running
  or stopping to be sealed; after that crash recovery repairs it on the
  next launch.
- **Not measured yet:** GPU load (`Status.gpu_percent` is null and the meter
  is hidden) and CPU load while idle.

The recorder sits behind `RecorderBackend` / `ActiveRecorder`, so the tests
in `src/real/tests.rs` run the engine on any platform with a fake recorder
that seals real journal rows and files. Capture itself only works on
Windows; elsewhere `start_recording` returns the capture crate's
"unsupported platform" error and everything else works.

## Checks

```sh
cd app && npm ci && npm run build
cd app/src-tauri
cargo fmt --check
cargo clippy --all-targets -- -D warnings && cargo test
cargo clippy --all-targets --features mock-engine -- -D warnings && cargo test --features mock-engine
```
