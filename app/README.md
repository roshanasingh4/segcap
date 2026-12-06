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
    src/updater.rs    self-update glue around tauri-plugin-updater
    tauri.conf.json   identifier dev.segcap.app, NSIS bundle
    icons/            generated from icons/mark.svg (npm run icons)
    engine/           everything behind the window (crate segcap-app-engine)
      src/engine.rs   Engine trait, types shared with the UI, MockEngine
      src/real.rs     RealEngine: recorder, journal, recovery, uploader
      src/binding.rs  which server a data folder belongs to
      src/store.rs    settings and enrollment files, device token store
      src/shell.rs    tray tooltip and quit sequence, as plain functions
      src/update.rs   update decisions: channel, rollout, halt, schedule
      src/update_sig.rs  bundle signature check used by the release pipeline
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
npm test                      # unit tests of the UI logic (node --test; Node 22.18 or newer)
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
`?recording=<seconds>`, `?recovery=1`, `?files=1` (segments with missing
and returned files), `?paused=1`, `?hotkey=0` (shortcut held by another
app), `?view=settings|sessions`,
`?update=ready|required|downloading|held|halted|failed|local` (what the
About section shows).

## Behaviour

- **Single instance.** A second launch focuses the running window and exits
  (`tauri-plugin-single-instance`).
- **Closing the window** hides it; recording continues and the tray icon
  stays. Quit from the tray. Quitting hides the window, stops a running
  session off the main thread so the last segment is sealed, then exits
  (also if the stop fails: crash recovery covers it next launch). A second
  Quit while that runs is ignored.
- **Tray menu:** Start recording / Stop recording, Show segcap, Quit segcap.
  The first item reads "Starting..." or "Stopping..." while a change is
  under way. It is disabled while a recording starts. While one is being
  saved it still sends a stop: the recorder may have ended on its own and
  be about to restart, and the stop keeps it stopped.
  There is one menu per meaning of that item, built once and kept for
  the life of the app (`shell::TrayMenu`): a start menu (item id
  `toggle-start`), a stop menu (`toggle-stop`, whose item is relabelled
  between "Stop recording", "Stop recording (restart pending)" and
  "Stopping...", which all mean stop) and a "Starting..." menu with the
  item disabled. Show and Quit are the same two items in all three. A
  state change attaches another menu to the icon; no item ever changes
  its meaning. A click is acted on by its id (`shell::tray_action`): the
  stop item can only stop, and does nothing if the recording is already
  over; the start item can only start, only while the recorder is idle,
  and does nothing if a recording is running by then. So a menu that was
  opened while it read "Stopping..." cannot start a recording, however
  late it is clicked. Left
  click shows the window. The tooltip shows the state, for example
  `segcap: recording 00:24:13`, `segcap: stopped, uploading 3 segments` or,
  with no server, `segcap: not recording, 3 segments on this PC`.
  Tray handles are cloned out of their lock before any tray call, so a tray
  update from the status thread cannot deadlock with the main thread.
- **One status at a time.** Every status the window and the tray are sent
  goes through `shell::StatusPusher`: sends happen one after another, each
  status is read at the moment it is sent, and one equal to the last is
  skipped. Two threads that report a change at the same moment therefore
  cannot leave the window on the older status. No lock is held during a
  send.
- **The Record key** sends a start only from `idle`. In every state with
  a recording to end, `stopping` included, it sends a stop
  (`ui/src/transport.ts`).
- **Input logging pause.** A global shortcut (default `Ctrl+Shift+F9`,
  `tauri-plugin-global-shortcut`) pauses and resumes input logging from any
  app. Video keeps recording while input logging is paused. The window says
  plainly what is logged: "Logs key codes, mouse activity and the focused
  window with the video", and that pausing stops all of it: keys, mouse,
  focus and window titles.
- **Never recorded.** Keys typed into password fields are always left
  out. Settings has a list of programs that are never recorded (password
  managers and private browser windows out of the box) and an optional
  list of the only programs that are. A change applies to a running
  recording at once. While something is being left out the recorder
  window says what and why, and the tray tooltip ends in
  `, not recording this window` or `, leaving out keys`. What exactly is
  left out, and the limits, are in
  [docs/privacy.md](../docs/privacy.md).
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
| `start_recording` | | `Status` | Works without a server (recordings stay on this PC); `busy` if one is running, or while the app quits or installs an update |
| `stop_recording` | | `Status` | Seals the open segment; uploads continue |
| `set_input_logging` | `{ enabled }` | `Status` | Video keeps recording |
| `get_settings` | | `Settings` | |
| `save_settings` | `{ settings, confirmAbandonBacklog? }` | `Settings` | Validates, registers a changed pause shortcut, persists; keeps `server_url` |
| `enroll` | `{ serverUrl, enrollKey, confirmAbandonBacklog? }` | `Enrollment` | `POST /v1/devices`; the key is not stored; one at a time |
| `list_recent_sessions` | | `RecentSession[]` | Last 5 |
| `open_dashboard` | `{ sessionId? }` | `null` | Opens `<server>/#/s/<id>` in the browser |
| `dismiss_recovery` | | `null` | Clears the recovery banner |
| `get_update_status` | | `UpdateStatus` | Version, channel, last check, what is on offer |
| `check_for_updates` | | `UpdateStatus` | Resolves when the manifest is answered; a download continues and reports through `update` |
| `install_update` | | `null` | Idle only (`busy` otherwise). Seals, asks the channel again, then runs the installer; on success the app exits |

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
| `update` | `UpdateStatus` | Every change of the update state, including download progress |

## Updates

How releases are built, signed, rolled out and halted is in
[`docs/release.md`](../docs/release.md). In the app:

- **A build belongs to one channel** (`canary`, `dev` or `stable`), baked in
  at build time from `SEGCAP_CHANNEL`, together with the public key
  (`SEGCAP_UPDATER_PUBKEY`), optionally the manifest address
  (`SEGCAP_UPDATE_ENDPOINT`) and the commit (`SEGCAP_BUILD_SHA`). A build
  without a channel is a local build; a build without a key cannot verify
  anything. Neither registers the updater plugin, neither ever asks for
  updates, and Settings says so under About.
- **Checks** run 45 to 105 seconds after launch (not within ten minutes of
  the previous check) and then every four to five hours; after a failed
  check, 20 minutes plus the same jitter. "Check for updates" under
  Settings, About checks at once.
- **What is taken.** `engine/src/update.rs` decides, in this order: the
  offered version must belong to this build's channel, and must be newer
  (an older one is refused whatever the manifest says); a manifest with
  `halted: true` stops everyone; installs older than `min_supported` take
  the update at once; everyone else takes it when their rollout bucket is
  below `rollout_percent`. The bucket (0 to 99) is a SHA-256 of a random
  install id and the offered version. The install id lives in
  `update.json` in the config directory, is created on first use, is not
  the device id or the device token, and is never sent anywhere.
- **Verification.** The bundle is downloaded in the background, also while
  recording, and verified twice against the baked key: by the plugin, and
  by the engine's own check (`update::check_download`). The signature must
  also name the announced version, so a manifest cannot pass an old bundle
  off as a new version. The plugin enforces that while tauri.conf.json
  says `requireSignedVersion`; the engine's check has no switch. A bundle
  that fails is dropped and the window says so; the app keeps running.
- **Installing never interrupts a recording.** "Install and restart" is
  enabled only while the recorder is idle; a recording that was
  interrupted and is about to restart on its own (`resuming`) counts as
  recording. It closes the exit gate
  (`shell::ExitGate`: from then on `start_recording` and the tray's start
  answer `busy`, and the engine's automatic restart does not begin), runs
  the quit sequence (`seal_before_quit`), then the
  installer in passive mode, which starts the new version (or does not,
  if Quit was clicked meanwhile). If a verified
  bundle is waiting when the user quits, it is installed after the
  recording is sealed and the app is not started again. Quit clicked
  while an install is under way is not lost: it runs as soon as the
  install has either ended the process or given up. If the install is
  given up and its seal had ended a recording (one that began just
  before the gate closed, or a restart that was pending), recording
  starts again in a new session (`shell::resume_after_install`), unless
  the app is quitting.
- **The channel is asked again right before the installer runs**
  (`update::install_gate`), with a ten second limit. The bundle is
  installed only if the channel still offers exactly that version to this
  install. Halted, rollout narrowed, replaced by a newer version or
  withdrawn: the bundle is dropped. If the channel cannot be reached,
  nothing is installed, neither on "Install and restart" (the bundle
  stays and the window says why) nor on quit (the app just quits; the
  bundle is downloaded again after the next launch). There is no
  unattended install path, and the same rule would apply to one. An
  answer from a check that was already under way when the install began
  is ignored.
- **If the installer cannot be started** after the app has already shut
  its uploader and tray down for it, the app restarts itself in the
  installed version (or simply exits, if it was quitting). Earlier
  failures leave the app running and the window says so.
- **`segcap-app --version`** prints, for example,
  `segcap 0.2.0-canary.57 (canary, 1a2b3c4)` and exits without opening a
  window.

The plugin's own webview commands are not granted in
`capabilities/default.json`; the window only uses the three commands above.

## The real engine

`RealEngine` (`src-tauri/engine/src/real.rs`) is selected in default builds.

- **Startup.** Loads `settings.json` from the config directory
  (`%APPDATA%\segcap`), takes the data directory's instance locks for as
  long as the app runs (default data directory
  `%LOCALAPPDATA%\segcap-data`; see below),
  opens the journal and runs crash recovery. A session that was interrupted
  shows in the recovery banner (`Status.recovery`, until dismissed) and as
  "Interrupted" in recent sessions. The banner counts a sealed segment
  whose video file is not found apart from the ones that were kept:
  `missing_segments` when the file's folder is there without it (recovery
  leaves it to the uploader, which uploads it if the file returns and
  gives it up as lost if it does not), `unreachable_segments` when the
  storage the file is on is away (never given up; uploaded when the
  storage is back). If the data directory is in use or
  cannot be opened the app still starts; `Status.last_error` says why and
  recording fails with the same message.
- **Default data directory.** `%LOCALAPPDATA%\segcap-data`, next to and
  not inside `%LOCALAPPDATA%\segcap`, where the installer puts the
  program. Versions before this separation recorded into
  `%LOCALAPPDATA%\segcap` itself: if that folder already holds a journal
  or the server binding marker, it stays the default
  (`engine::pick_default_data_dir`). Nothing is moved or deleted, and a
  data directory chosen in Settings is used as it is. On other platforms
  (development and CI only) the default is `segcap` in the XDG data
  directory.
- **Recording.** `start_recording` builds a `RecorderConfig` from the
  settings (frame rate, bitrate, 4 second segments by default, encoder,
  capture method, audio, window titles, input logging) and blocks while
  `Status.state` is `starting`; `stop_recording` blocks while it is
  `stopping` and the last segment is sealed. Both are called from the
  blocking pool, never the main thread. A monitor thread checks the
  recorder twice a second: if the pipeline failed it seals what was
  recorded, returns to `idle`, sets `Status.last_error` and emits `error`
  with code `recorder_failed`.
- **Interruptions.** A recording that ended because the computer went to
  sleep, the recorded display or the graphics device went away, the
  encoder changed or the process was frozen is not an error: the session
  is sealed, `Status.state` becomes `resuming` (`Status.resuming` says
  what is awaited, for example "Resuming after sleep") and the monitor
  thread starts a new session when the moment is right, with the same
  checks as a start by the user. Failed attempts are repeated with a
  growing pause. At most 5 automatic restarts happen in 10 minutes of
  awake time, not counting a suspend after which the machine really
  slept; after
  that the recording stops with `Status.last_error` and an `error` event
  (`restart_budget_exhausted`, or `restart_failed` when attempts kept
  failing for 10 minutes). Stop cancels a pending restart, also when it
  arrives while the interrupted session is still being sealed, from the
  window or from the tray. A restart
  is a start: it goes through the exit gate, so none begins while the app
  quits (the pending one is cancelled) or installs an update (it is
  held, then cancelled by the installer's seal), and one that is already
  starting is waited for and its session sealed. The new session
  carries a `session_continues` event naming the one it continues, and
  says so in `Status.notices`, next to the recorder's own notices (an
  encoder fallback, an applied size or rate limit). `Status.fps` is the
  rate the session really records at. Timing rules are in
  [docs/capture.md](../docs/capture.md).
- **Uploads.** When enrolled, one `segcap-uploader` runs on a tokio runtime
  owned by the engine for the whole life of the app: uploads continue after
  a recording stops and resume from the journal after a restart. Every
  sealed segment wakes it. `Status` carries its backlog, rate, uploaded
  bytes, verified count and last error (`upload_error`). It also carries
  what the uploader knows about files that are not where they were sealed,
  each shown as a line under the backlog while it is not zero:
  `waiting_for_files_segments` (backlog segments waiting for a file that is
  not in the data folder), `events_lost_segments` (segments uploaded
  without their input events, with `events_files_returned` of them having
  an events file on this PC again) and `lost_files_kept` (lost segments
  whose file is back and is kept, not uploaded). A segment that waits
  for a file is not an upload error: it shows in its own line and not in
  `upload_error`. When not enrolled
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

## To verify on Windows

The tests run on any platform with a fake recorder and without the
window toolkit. What they cannot show, and what has not been run on a
Windows build for this change:

- **A click in a tray menu that was opened before the menu changed.**
  Open the tray menu while recording and leave it open, stop the
  recording from the window, wait until the window shows it stopped, then
  click the item that still reads "Stop recording" or "Stopping...".
  Expected: nothing starts. The same with the menu opened while idle, a
  recording started from the window, and a click on "Start recording":
  the recording keeps running.
  This rests on two things read in the sources of the tray libraries
  (tray-icon 0.27.0, muda 0.22.2), not on a run: attaching another menu
  (`TrayIcon::set_menu`) leaves an open popup tracking the menu it was
  opened with, and a click is resolved by the item's own command id in
  the menu attached at that moment, so a click on an item of the
  earlier menu finds no item and raises no event. If it did raise one,
  it would carry that item's id and `shell::tray_action` would still
  refuse to start from the stop item; that part is tested.
- **Show and Quit in such a menu** still work: both items are in every
  menu.
- **The label of the stop item** follows "Stop recording", "Stopping..."
  and "Stop recording (restart pending)" while the stop menu is attached.

What the recorder leaves out ([docs/privacy.md](../docs/privacy.md)) is
decided by code that is tested on any platform, from what a thin layer
of Windows calls reports. That layer has only been compiled for
Windows, not run. To confirm on a real machine, while recording with
"Never record these programs" at its built-in list unless said
otherwise:

- **A long window title.** In Edge, open an InPrivate window on a page
  whose title is longer than 600 characters. Expected: black video and
  "Not recording this window" for as long as it is in front.
- **A dialog of a blocked window.** In that InPrivate window press
  Ctrl+S. Expected: the "Save As" dialog is black as well. The same
  dialog from a normal Edge window is recorded.
- **A Store application.** Add `CalculatorApp.exe` to the list and
  start Calculator. Expected: black from its first frame on (the last
  frame of the window before it may repeat for a fifth of a second),
  with `blocked_app`, never a frame that shows it. Without the rule:
  recorded, and the `focus_change` event names `CalculatorApp.exe`,
  not `ApplicationFrameHost.exe`. With "Record only listed programs"
  and `ApplicationFrameHost.exe` on that list: Calculator stays black.
- **A Store application that is slow to start.** Start a large Store
  application on a busy machine. Expected: its frame is never shown
  empty; after a fifth of a second the video is black (`unknown_app`)
  until the content appears, then the application is judged by its own
  name.
- **A short path.** In a command prompt run
  `for %I in ("C:\Program Files\KeePass Password Safe 2\KeePass.exe") do %~sI`
  (any program on the list will do; a volume without short names
  cannot show this). Expected: black, as when started normally.
- **Switching between windows.** Alt+Tab quickly between two programs
  that are not on the list for a minute. Expected: no black frames and
  no `redaction_started` with the scope `all` in the events; at most a
  repeated frame at a switch.
- **Sound.** Play sound in a blocked program, switch to it and away.
  Expected: silence from the moment it is in front until a tenth of a
  second after it is not, also when the machine is busy.
- **The pointer at the start.** Start a recording while a blocked
  program is in front. Expected: no `pointer_monitor`, mouse or key
  event before the `redaction_ended` event.
- **A key held across a redaction.** Hold Shift in a normal window,
  click into a password field, release Shift there. Expected: the
  events have the Shift press and its release, and nothing typed in
  the field.
- **The tray tooltip** ends in ", not recording this window" or
  ", leaving out keys" while that is so, and loses the ending when it
  is over.
- **The capture check in CI** (`scripts/ci-capture.ps1`) and the
  redaction check (`scripts/ci-redaction.ps1`) are PowerShell that has
  not been run. On the first run look for: the helper window coming to
  the front on a hosted runner (if it cannot, the capture check fails
  at once with a line that starts with `ENVIRONMENT:`), the count of
  injected F15 presses that were recorded, and any `NOT CHECKED`
  warning on the run.

## Checks

```sh
cd app && npm ci && npm test && npm run build
cd app/src-tauri
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace
cargo clippy --workspace --all-targets --features mock-engine -- -D warnings
```
