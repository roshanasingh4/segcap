# segcap recorder app

The Windows recorder: a compact window (420 x 640) and a tray icon around the
capture and upload engine. Tauri 2, with the window UI in `ui/` (Vite and
TypeScript, same design tokens as the dashboard: `design/tokens.css`).
Design rationale: [`docs/design.md`](../docs/design.md).

```
app/
  package.json        UI build + Tauri CLI
  ui/                 window UI (vanilla TypeScript)
  src-tauri/          Rust shell: commands, tray, hotkey (crate segcap-app)
    src/lib.rs        commands, events, tray, single instance
    tauri.conf.json   identifier dev.segcap.app, NSIS bundle
    icons/            generated from icons/mark.svg (npm run icons)
    engine/           everything behind the window (crate segcap-app-engine)
      src/engine.rs   Engine trait, types shared with the UI, MockEngine
      src/real.rs     RealEngine: recorder, journal, recovery, uploader
      src/binding.rs  which server a data folder belongs to
      src/store.rs    settings and enrollment files, device token store
      src/shell.rs    tray tooltip and quit sequence, as plain functions
```

`src-tauri` is a Cargo workspace of its own, excluded from the root one
because it needs WebView system libraries; it depends on `segcap-core`,
`segcap-capture` and `segcap-uploader` by path. The engine is a separate
crate so that its tests link no window toolkit: a Tauri test binary on
Windows only loads with the common-controls v6 manifest, which the build
embeds in the app executable alone. `segcap-app` therefore has no tests;
anything worth testing belongs in `engine/`.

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
`{ "code": "invalid" | "busy" | "network" | "internal" | "needs_confirmation", "message": "..." }`;
`message` is written for the user.

| Command | Args | Returns | Notes |
| --- | --- | --- | --- |
| `get_status` | | `Status` | Cheap; also pushed as the `status` event |
| `start_recording` | | `Status` | Works without a server (recordings stay on this PC); `busy` if one is running |
| `stop_recording` | | `Status` | Seals the open segment; uploads continue |
| `set_input_logging` | `{ enabled }` | `Status` | Video keeps recording |
| `get_settings` | | `Settings` | |
| `save_settings` | `{ settings, confirmAbandonBacklog? }` | `Settings` | Validates, registers a changed pause shortcut, persists; keeps `server_url` |
| `enroll` | `{ serverUrl, enrollKey, confirmAbandonBacklog? }` | `Enrollment` | `POST /v1/devices`; the key is not stored; one at a time |
| `list_recent_sessions` | | `RecentSession[]` | Last 5 |
| `open_dashboard` | `{ sessionId? }` | `null` | Opens `<server>/#/s/<id>` in the browser |
| `dismiss_recovery` | | `null` | Clears the recovery banner |

Types are defined in `src-tauri/engine/src/engine.rs` and mirrored in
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

`RealEngine` (`src-tauri/engine/src/real.rs`) is selected in default builds.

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
  it is toggled while a recording is still starting (the recorder reads a
  shared pause flag at the moment its pipeline goes live, before its input
  thread exists); capture settings apply to the next session. `settings.json` is validated when it is loaded:
  values that cannot be used are replaced by defaults and
  `Status.last_error` says which.
- **A data folder belongs to one server.** The first time an uploader
  starts on a data folder (the first enrollment, for a folder that already
  holds local recordings) the engine writes `server-binding.json` into it,
  naming the server origin. From then on the marker, not `settings.json`,
  decides what the folder may be used for: the uploader refuses to start on
  a folder bound to a different server, recording into one is refused, and
  `Status.last_error` says why. A lost, repaired or hand-edited settings
  file therefore cannot get one server's recordings uploaded to another.
- **Server changes.** Enrolling with a different server always continues in
  a fresh sibling folder (`segcap-2`, `segcap-3`, ...), created and bound to
  the new server at that moment, and used after a restart; the old folder
  keeps its segments, session state and journal exactly as they are. The
  old server's token is removed from the credential store. If segments
  still wait for the old server the call fails with code
  `needs_confirmation` and a `backlog` object (`pending_segments`,
  `pending_bytes`, `old_server`, `folder`); the window states what stays
  where and repeats the call with `confirmAbandonBacklog: true` only if the
  user agrees. The check runs before the enrollment request and again when
  the answer is committed, under the lock `start_recording` also takes: a
  recording that began meanwhile fails the enrollment with `busy`, a
  backlog that appeared meanwhile asks for the confirmation, and nothing is
  changed in either case. A server change is refused while recording.
- **Data folder changes.** The folder cannot change while a recording runs,
  and recording needs a restart once it was changed
  (`Status.restart_required` holds the sentence the window shows). A folder
  bound to a different server cannot be chosen. Without a server the folder
  changes freely. When enrolled and segments are still waiting, the save
  fails with `needs_confirmation` as above.
- **What a confirmation does.** Nothing is deleted. Uploads from the open
  folder stop at once, then a `backlog_abandoned` event with the number of
  segments that really stay is written to that folder's journal and
  `Status.last_error` says what was left. Setting the data folder back to
  the open one before restarting resumes uploads (`backlog_resumed`).
- **Quit** waits up to 15 seconds for a recording that is starting, running
  or stopping to be sealed; the stop runs on a helper thread, so the limit
  holds even if a device never lets it return. After that crash recovery
  repairs the recording on the next launch.
- **Not measured yet:** GPU load (`Status.gpu_percent` is null and the meter
  is hidden) and CPU load while idle.

The recorder sits behind `RecorderBackend` / `ActiveRecorder`, so the tests
in `engine/src/real/tests.rs` run the engine on any platform with a fake recorder
that seals real journal rows and files. Capture itself only works on
Windows; elsewhere `start_recording` returns the capture crate's
"unsupported platform" error and everything else works.

## Checks

```sh
cd app && npm ci && npm run build
cd app/src-tauri
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace
cargo clippy --workspace --all-targets --features mock-engine -- -D warnings
```
