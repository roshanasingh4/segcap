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
- **Closing the window** destroys it and its webview; recording and
  uploads continue and the tray icon stays (see "The window comes and
  goes" below). Quit from the tray. Quitting closes the window, stops a running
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

## Running unattended

What the app does when nobody is watching it. Each rule is a plain
function in the engine crate with tests; the Windows calls behind them
are in `crates/segcap-capture/src/host/`.

### Disk space (`engine/src/disk.rs`)

Two limits in Settings, Storage:

- **Keep free** (`storage.min_free_gb`, default 5): recording is held
  while the volume of the data folder has less than this free.
- **Backlog limit** (`storage.backlog_quota_gb`, default 50, 0 for none):
  recording is held while more than this waits on this PC to be uploaded.

A recording that crosses a limit is stopped the way Stop stops it: the
open segment is sealed and nothing is deleted. The state becomes
`resuming` with `Status.storage.blocked` set (`disk_low` or
`backlog_full`) and `Status.storage.message` saying how much is free and
what makes room. The disk is looked at every two seconds. Recording
starts again on its own, in a new session that names the one it
continues, once there is room to spare: a quarter of the floor (at least
1 GB) above the floor, or the backlog back under 90 % of its limit. Stop
ends the hold. A start by hand is refused with code `storage` while a
limit is crossed. A volume that does not report its free space is never
held for the floor.

### A device the server no longer accepts (`segcap-uploader/src/auth.rs`)

When the server answers 401 to the device token, or 403 to a heartbeat,
the uploader stops sending requests about sessions and segments. It
keeps a single heartbeat as a probe: the first 5 seconds later, then
after 1 minute and with growing pauses up to 15 minutes. Recording
continues and every segment stays on this PC. One 401 alone can be a
mistake of the moment (a server being restored, a proxy in the way), so
the user is only asked to enroll again once that first probe has been
refused too; an accepted probe ends it all. Then
`Status.uploads.needs_enrollment` is true, the window
says "This device needs to be enrolled again" with an "Enroll again"
button, the tray tooltip says the same, and one `error` event with code
`needs_enrollment` is sent.

Enrolling again with the same server keeps the data folder and its
backlog; uploads start again with the new token. One limit is on the
server's side: enrolling creates a new device, and sessions the server
already holds under the old device are refused for the new one (403).
Their segments stay on this PC and are offered again every hour;
`Status.uploads.refused_sessions` counts those sessions and the window
says so. Sessions the server had not seen yet, and everything recorded
afterwards, upload normally.

### The recorder window in the recording (`host/window.rs`)

On Windows 10 version 2004 (build 19041) and later the app window is
excluded from every capture (`SetWindowDisplayAffinity` with
`WDA_EXCLUDEFROMCAPTURE`): the user sees it, the recording shows the
desktop behind it. On older builds the flag does not exist; the window is
then recorded like any other while it is open, `Status.self_capture` is
`visible` and the window says so. The older `WDA_MONITOR` is not used:
it would put a black rectangle into the video. The tray menu is a system
popup and is recorded on every build.

### Starting with Windows, and resuming (`engine/src/intent.rs`, `host/autostart.rs`)

Both are off by default, in Settings, Startup.

- **Start segcap when I sign in to Windows** (`startup.autostart`) writes
  the value `segcap` under
  `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` with the command
  `"<path to segcap-app.exe>" --autostart`. A launch with `--autostart`
  opens no window; the app is in the tray. The value is written again at
  every launch, so it follows an app that was moved. Switching the entry
  off in Task Manager's Startup tab keeps working: that switch lives in
  a different key, which segcap does not touch.
- **Resume recording after a restart** (`startup.resume_recording`) is
  the consent to start recording at launch when a recording was running
  as segcap last ended and the user had not stopped it.

Whether a recording was meant to be running is kept in `intent.json` in
the config folder, written when it changes:

| What happens | The intent to record |
| --- | --- |
| The user starts a recording and it runs | set |
| Stop (window, tray), or Quit | cleared, whenever pressed and whatever it is answered |
| Sealed before an update is installed | kept |
| Sealed because Windows ends the session | kept |
| Update given up or shutdown called off, the seal had ended nothing, and nothing records | cleared, unless it was kept for a resume that failed before: then kept |
| A resume that fails (at launch, or after an update given up or a shutdown called off) | kept |
| Waiting to restart (after sleep, a full disk) | kept |
| Ended on its own for good (error, restart budget used up) | cleared |
| Crash, power loss | kept (the file is already written) |

The record also says when the recording was last known to be meant to
run (`confirmed_at`: written when it starts and about once an hour while
it runs), and which session was recording (`last_session`: its id and
data folder when it goes live, also when a restart that was starting is
sealed at once, and its stop reason once the app sealed it). An intent
older than seven days is not resumed, and a record without that time
counts as old.

At launch (`Engine::resume_on_launch`, once): no intent, nothing starts,
and that includes the first run. An intent without consent starts nothing
and is dropped, so switching the option on later does not bring back a
recording from last week. With consent a new session starts, says
"Recording resumed when segcap started", and logs a `resumed_on_launch`
event. It also logs a `session_continues` event naming the session that
was recording, with that session's stop reason (`session_end` after a
restart or shutdown of Windows, `app_update` after an update) or
`interrupted` when the app ended without sealing it, the same link a
restart after sleep writes. A session that recorded into another data
folder is not linked: that folder's journal does not hold it. If three
launches within ten minutes each resumed, the fourth does not and says
why: a resume that ends the app is not repeated without end. A resume
onto a full disk is held like any recording the disk holds back. A
resume that fails is shown as an error; the intent stands (the app
failed, the user did not stop), so the next launch tries again, within
the two limits above. Stop or Quit ends it.

### Sign-out, restart and shutdown (`engine/src/session_end.rs`, `host/session_end.rs`)

A hidden top-level window receives `WM_QUERYENDSESSION` and
`WM_ENDSESSION`. Windows allows about five seconds for each.

1. On the question, no new recording can start any more and the open
   recording is sealed on a thread of its own. The answer waits for that
   for up to 3 s. A seal normally takes well under a second, and then
   nothing else happens: Windows is never asked to wait.
2. Only if the seal is still running after 3 s is a shutdown block
   reason created ("Saving the last seconds of the recording."), which
   the Windows shutdown screen shows.
3. While a reason is held Windows sends nothing more, so the seal
   thread wakes the window's thread when it is done and the reason is
   destroyed at that moment. If the seal hangs, the reason is destroyed
   after 10 s regardless.
4. On "the session ends" the seal gets up to 4 s more. Then the reason
   is destroyed, sealed or not. It is never held longer than the seal
   runs.
5. Anything not sealed by then is repaired at the next launch by crash
   recovery, exactly as after a power loss.

A recording sealed this way ends with stop reason `session_end` and the
log line says `by=system`: Windows ended it, the user did not. A seal
before an update ends with `app_update`, `by=update`. Only Stop and
Quit record `requested`, `by=user`.

If the shutdown is called off, recording starts again in a new session.
If the seal is still running at that moment, the hidden window's thread
waits for it (at most 16 s) before starting anything, and a new shutdown
asked for in that time is answered after the wait. That keeps the exit
gate from being opened again under a seal that has just begun; it only
happens with a seal that is held up.
If Windows never answers its own question, the end counts as called off
after 45 s. The intent to record is kept through a shutdown, so with the
consent above the next launch goes on recording. The same two messages
are sent when an installer closes the app through the Restart Manager
(`ENDSESSION_CLOSEAPP`): then nobody ends the process, so after the seal
the app exits by itself.

### Proxies and inspected HTTPS (`segcap-uploader/src/proxy.rs`, `host/proxy.rs`)

The proxy is chosen per request, in this order:

1. `HTTPS_PROXY` (for an `https://` server), `HTTP_PROXY`, `ALL_PROXY`,
   with `NO_PROXY` for hosts that go direct (names match their
   subdomains; `host:port` and `*` work; CIDR ranges do not). Lower-case
   names win. If any of the three is set, the Windows settings are not
   used.
2. Windows "Use setup script" (PAC) and "Automatically detect settings"
   (WPAD). WinHTTP evaluates them (`WinHttpGetProxyForUrl`), once per
   host, cached for five minutes (a lookup that failed, for one minute).
   The lookup runs on a blocking thread before the request is sent, never
   on the async runtime, and requests to one host that arrive together
   share it. Fetching the script has WinHTTP timeouts of 5 s per step
   (10 s to receive), and a request waits at most 10 s for the lookup:
   after that it goes out with the host's last answer if there is one
   (even past its time), or else as if the lookup had failed, and so do
   the requests waiting with it and the ones after it, without waiting,
   until the lookup answers (or for a minute); the answer then serves
   later requests. For the settings in force, there is never more than
   one lookup per host at a time. The script is asked without the
   user's Windows credentials first, and with them only if the server
   holding it asks for a sign-in.
   A script that answers `DIRECT` means a direct connection, even with a
   manual proxy configured; only when there is no answer at all (the
   script cannot be found, fetched or run) is the manual proxy used. Only
   the scheme, host and port are passed to the script, never the path of
   a presigned URL.
3. Windows "Use a proxy server", including per-protocol entries
   (`http=...;https=...`) and the exception list (`*.corp.example`,
   `10.*`, `<local>`).
4. No proxy.

`localhost`, `127.0.0.0/8` and `::1` always go direct. The Windows
settings are read at launch and again once a minute.

Supported: `http://` and `https://` proxies, without sign-in or with a
user and password in the proxy address (basic). Not supported: SOCKS
proxies (ignored, with a notice), proxies that require NTLM or Kerberos
sign-in (the error names it when the proxy answers 407), and a setup
script on a platform other than Windows.

TLS certificates are verified with the Windows certificate store. A
network that inspects HTTPS works when its root certificate is installed
there. When it is not, the upload error and the enrollment error say
that the certificate is not trusted on this PC and what to install,
instead of a bare "network error". Certificate checks cannot be switched
off.

## Staying out of the way

Recording is the urgent part; everything else gives way to the work the
PC is used for.

### When uploads run (`engine/src/uploads.rs`)

One function, `uploads::plan`, decides from the settings and three facts
(the device is refused, the connection is metered, the PC is on battery)
whether segment uploads are held, at what rate they run, and the one
reason shown to the user. The engine asks Windows for the two machine
facts every five seconds and applies the plan when it changes; a
transfer in flight is cancelled when uploads become held and resumes
from the parts the server already has.

| Setting | Default | Effect |
| --- | --- | --- |
| Pause uploads (main window, `set_uploads_paused`) | off | Nothing is uploaded until resumed. Persisted across restarts |
| Upload limit, Mbit/s (`uploads.limit_kbps`) | 0, no limit | A token bucket over all segment uploads together; changes apply to transfers in flight. At least 0.064 |
| On a metered connection (`uploads.metered`) | wait | `pause`: wait for an unmetered connection. `limit`: upload at the lower of the upload limit and the metered limit (default 1 Mbit/s). `allow`: as on any connection |
| Upload on battery (`uploads.on_battery`) | off | When off, uploads wait for mains power |

When more than one reason holds, the status names the one the user can
act on first: enrolling again, then their own pause, then the metered
connection, then battery. `Status.uploads.waiting` carries the reason
(`needs_enrollment`, `paused`, `metered`, `battery`) and
`Status.uploads.message` the sentence the window shows; the tray tooltip
names the reason while segments wait and nothing records.

"Held" means segment bytes. The device still says hello to the server
and registers sessions, a few hundred bytes a minute. Nothing recorded
is deleted while uploads wait; the backlog limit under "Disk space"
bounds what accumulates, by holding the recording when it is reached.
When Windows cannot say whether the connection is metered or what the
power source is, uploads run.

### Priority (`host/priority.rs`)

The uploader's worker threads (HTTP and TLS) run at
`THREAD_PRIORITY_BELOW_NORMAL`, lowered once each, the first time it goes
idle. Its blocking threads stay at normal priority, because they run the
journal's SQLite calls: one that held the journal's lock at low priority
while the CPU is busy would keep the recorder waiting on the journal.
Hashing a segment on such a thread lowers it for the hash only. The
segment files the uploader reads are opened with a low I/O priority hint,
per handle, so journal writes keep their I/O priority. Thread-wide
background mode (`THREAD_MODE_BACKGROUND_BEGIN`) is not used for the same
reason. Capture and encoding threads are not touched. On a PC with idle cores this changes nothing measurable;
it is meant for the moment an export wants every core and the disk.

### The window comes and goes (`src/lib.rs`)

The window and its WebView2 webview exist only while the window is
open. Closing it destroys both; the tray icon, the recorder, the
uploader and the pause shortcut live in the Rust process and continue.
"Show segcap", a second launch, or an error that needs the user creates
the window again and its page reloads its state from `get_status`. The
new window is left out of recordings before it is shown.

- With no window left the app does not exit: only an exit that was
  asked for (Quit, an update) goes through.
- Errors raised while no window listens are kept (the newest eight,
  `shell::MissedErrors`) and handed over when the next window calls
  `take_missed_errors` after attaching its listeners.
- The same call sends the new window the current status, even if it
  equals the one sent last (`StatusPusher::new_listener`). The page
  also reads the status once when it loads; a status sent between that
  read and its listener would otherwise be missed until the next
  change. What is being left out of the recording right now
  (`Status.redaction`) reaches a window opened in the middle of it this
  way.
- A launch with `--autostart` creates no window at all.
- Which page a new window opens on (`ui/src/start.ts`, unit tests): a
  device that is not enrolled, not waiting for a restart and not
  recording opens on the enrollment page, unless its user already chose
  "Record without a server". That choice is stored with the settings
  (`local_only` in `settings.json`, through `choose_local_only`), so
  once it is made the next launch, a later update through the app and a
  later reinstall with the NSIS installer all open on the recorder. A
  choice made in a version without this setting was never stored, so the
  first launch of a version that has it asks once more. Saving the
  Settings page never clears it. Recording from the tray is not the
  choice: such a device is still asked at the next launch.
- The window opens at its default position each time; the position is
  not kept across a close.

### What is claimed, and what is measured

No memory or CPU figure for any of this was measured where it was
written: it needs Windows, WebView2 and a real network. The following
are claims to check, not results:

- With the window closed, no `msedgewebview2.exe` process belongs to
  segcap, and the app's own working set no longer includes a webview.
- With uploads held or paused, the app sends no segment bytes, and its
  CPU time outside the recorder is that of a 500 ms status tick.
- With an upload limit set, the send rate averaged over ten seconds
  does not exceed it.
- With uploads running during an export, the recorder's own figures in
  `segcap-bench` (frame drops, capture and encode latency) are not
  worse than with uploads paused. `segcap-bench` measures the recorder
  alone and does not upload, so this comparison has to be made with the
  app running next to it; see [docs/benchmark.md](../docs/benchmark.md).

## The log file

The app writes a diagnostic log (`engine/src/applog.rs`) to

```text
%LOCALAPPDATA%\segcap-data\logs\segcap.log
```

that is, `logs\segcap.log` in the data folder. The folder is the one in
the settings when the app starts; a data folder chosen while the app
runs gets the log from the next start on. When the chosen folder cannot
be opened, the log goes to the default folder above instead.

It is plain text, one line per event: a UTC time, the level, where it
came from, the message and the fields. By default it holds segcap's own
events (the recorder, the journal and recovery, the uploader, the
engine and the app) at level INFO and above, and those of the libraries
the app is built on (the window toolkit, HTTP) at WARN and above.
`SEGCAP_LOG` replaces that filter, in the `RUST_LOG` syntax
(`SEGCAP_LOG=info,segcap_capture=debug` adds the recorder's details).

Size: the file is rotated before a line would take it past 4 MiB.
Rotation moves the file aside first, and only once that worked are the
older files moved up (`segcap.1.log` to `segcap.3.log`, the oldest
replaced). A file that cannot be moved, for example because another
program holds it open, is emptied instead and the older files stay as
they are; if it cannot be emptied either, the log stops until the next
start. Whatever fails, there are never more than four log files of at
most 4 MiB each: never more than 16 MiB. Tests make every file
operation fail at random and check that bound after each line.

Logging never waits for the disk: a line is handed to a writer thread
through a queue of 4096 lines without waiting. When the disk is so slow
that the queue is full, lines are dropped, and the writer then says how
many (`dropped_lines`). The input hooks and the capture threads log
under the redaction lock; none of them writes to a file. Only quitting
and a panic wait for the lines before them to be written, for at most
one second and half a second, and a panic on the writer thread itself
does not wait at all. Tests stall the disk with the queue full and check
both.

What it holds:

- `segcap started` with the version, `segcap exiting`, and a panic
  (where it happened, not its message), if there is one.
- `recording started` (session id, frame rate, whether input logging
  is on, the number of rules in the lists and the data folder) and
  `recording stopped` (session id, why, who stopped it: the user, the
  recorder or a full disk, and the error, if any); `recording could not
  start` with the reason.
- From the recorder: the capture method and the encoder that were
  chosen, every sealed segment, every gap in the video with its cause,
  a capture loop that is blocked, audio devices coming and going (by an
  opaque endpoint tag), restarts and every error shown to the user.
- `redaction started` and `redaction ended`: the reason
  (`blocked_app`, `unknown_app`, `secure_desktop`, ...), the scope, for
  `unknown_app` why the window was not known (`no_foreground_window`,
  `not_identified_yet`, `no_program_name`, `unnamed_window_on_screen`,
  `no_windows_on_screen`), and how long it lasted in milliseconds.

What it never holds: keys or anything typed, window titles, program and
executable names, window classes, device names, tokens or passwords.
The user's name is removed from paths under the profile folders and
under `\Users\` (or `/home/`). This is enforced where the lines are
written, not left to whoever writes a log call:

- **Fields are allowed by name, everything else is withheld.** Only
  the fields on the list `ALLOWED_FIELDS` in `applog.rs` (numbers,
  states, reasons and codes from segcap itself, hardware and codec
  details, paths and error texts) are written with their value. Any
  other field, whatever its name or type, is written as `[withheld]`,
  and a value that is withheld is not even formatted.
- **Messages are fixed text.** A test reads every log call in the
  sources of the recorder, the uploader, the engine and the app, and
  fails on a message that has a value formatted into it, and on a field
  that is on neither the allowed list nor the list of fields withheld
  on purpose. Values go into fields, where the list applies. The
  message of an event from a library is not written at all
  (`[message withheld]`), since what it holds is not known.
- **The user's name does not appear in paths.** The profile folders are
  written as `%USERPROFILE%`, `%LOCALAPPDATA%`, `%APPDATA%` and
  `%TEMP%`, and the folder after any other `\Users\` or `/home/` as
  `[user]`, in fields and messages alike. The data folder appears as
  `%LOCALAPPDATA%\segcap-data`. What is not recognised: a data folder
  the user named after themselves (`D:\anna\segcap`), and a profile that
  is redirected or roams to a place outside `\Users\` whose path is
  not the value of one of those variables, such as a network share.

The tests in `applog.rs` drive the real redaction state machine with a
blocked program, a key typed into it and a stretch with no window in
front, and check that no program name, title or key ends up in the
file; they log fields named after private things (`application`,
`executable`, `image_path`, `keycode`, `apikey`, a structure with a
title in it) and check that each is withheld. `scripts/ci-tray.ps1`
checks the file the real app writes on Windows.

## Commands

Invoked from the UI with `invoke(name, args)`. Argument keys are camelCase
on the JS side (Tauri converts them). Errors reject with
`{ "code": "invalid" | "busy" | "network" | "internal" | "storage" | "needs_confirmation", "message": "..." }`;
`message` is written for the user.

| Command | Args | Returns | Notes |
| --- | --- | --- | --- |
| `get_status` | | `Status` | Cheap; also pushed as the `status` event |
| `start_recording` | | `Status` | Works without a server (recordings stay on this PC); `busy` if one is running, or while the app quits, installs an update or Windows shuts down; `storage` while a disk limit is crossed |
| `stop_recording` | | `Status` | Seals the open segment; uploads continue |
| `set_input_logging` | `{ enabled }` | `Status` | Video keeps recording |
| `set_uploads_paused` | `{ paused }` | `Status` | Recording is not affected; persisted |
| `choose_local_only` | | `Status` | "Record without a server" on the first run: sets `local_only` in `settings.json`, so the window no longer opens on the enrollment page |
| `take_missed_errors` | | `EngineError[]` | Called once by a new window after it listens: errors raised while no window was open. Also sends the current status as a `status` event |
| `get_settings` | | `Settings` | |
| `save_settings` | `{ settings, confirmAbandonBacklog? }` | `Settings` | Validates, registers a changed pause shortcut, writes or removes the Run value when `startup.autostart` changed, persists; keeps `server_url` |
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
| `error` | `{ code, message }` | Engine, tray or shortcut failures. Kept for the next window when none is open |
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
- **Settings survive updates.** `settings.json`, `enrollment.json`,
  `intent.json` and `update.json` are in the config directory
  (`%APPDATA%\segcap`), apart from the program files the installer
  replaces. Neither the in-app update nor a reinstall with the NSIS
  installer touches them; that includes the choice to record without a
  server (`local_only`).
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

## Covered by CI

The `tray-windows` job (`scripts/ci-tray.ps1`) runs a debug build of the
app with the real engine on a hosted Windows runner (Windows Server 2025)
and drives it as a user would: it finds the icon in the notification
area (in the overflow flyout, where Windows puts a new icon) with UI
Automation and right-clicks it, and clicks menu items with the mouse
where they are on the screen. UI Automation shows the open tray menu as
an empty pane there, so the script reads the menu's items with the
Win32 menu calls (`MN_GETHMENU`, `GetMenuString`, `GetMenuItemRect`).
After every step it checks the journal, the segment files and
`settings.json`. Covered, with no server enrolled:

- The app starts, shows its window and a tray icon whose tooltip reads
  "segcap: not recording".
- Closing the window keeps the app and its tray icon, and the
  `msedgewebview2.exe` processes that belonged to it exit, while idle
  and while recording; recording continues with the window closed.
- "Start recording" in the tray menu starts a session (the journal
  says recording, segments are sealed, the tooltip says recording);
  while it records the menu reads "Stop recording", "Show segcap",
  "Quit segcap".
- "Show segcap", a left click on the tray icon and a second launch
  open a window that shows the recording (its Stop key); two quick
  clicks on the icon open one window.
- A window that is open on the enrollment page because it opened there
  (not enrolled, nothing recording) follows a recording started from
  the tray: the same window shows the recording and its Stop key. A
  user who opened enrollment from Settings stays on it
  (`ui/src/start.ts`, unit tests).
- The pause shortcut (Ctrl+Shift+F9) pauses and resumes input logging
  with the window closed: `settings.json`, the tooltip ("input logging
  paused") and the `input_logging` events in the recording follow it.
- A second launch exits, starts no second recorder (one process, one
  recording session in the journal) and shows the running app's window.
- "Stop recording" in the tray menu stops the session: the journal says
  stopped, every segment is sealed with its checksum and complete, and
  no new segment files appear.
- "Quit segcap" while recording exits with code 0, the journal says
  stopped with every segment sealed, crash recovery finds nothing to
  repair, and the tray icon goes away; after a second launch and a
  recording, a second Quit exits with code 0 and every session is
  stopped and sealed.
- The log file: after Stop and after each Quit, `logs\segcap.log` in the
  data folder exists and holds `segcap started`, exactly one
  `recording started` and one `recording stopped` line for each session
  (by its id), sealed segments and, after Quit, `segcap exiting`; no
  window title other than `[withheld]`, not the name of the user the
  runner runs as and no other folder under `C:\Users`, and the data
  folder as `%LOCALAPPDATA%\segcap-data`.
- Opening the window while recording does not hold the video up: the
  largest `video_gap` in the recording from 3 s before to 5 s after
  each time a window of the app came to the front (from the
  recording's `focus_change` events) must be at most 250 ms. The
  numbers, and the largest gap elsewhere in the session, are in the
  job summary. On the hosted runner (no GPU, software encoder, debug
  build) the largest was at most 100 ms (three frame slots at 30 fps;
  0 ms in some runs) over four to six times a window of the app came
  to the front, in five runs. The window already in front when the
  recording starts is no opening and is not counted: a hole of 133 ms
  at the very start of one session was the recorder's start-up. The
  stall seen on a laptop (below, "To verify on Windows") does not
  happen there. Only
  a stall that is declared as a `video_gap` is measured: a capture
  source that stops delivering new frames repeats the last one, which
  this check does not see.

The `capture-windows` job runs `scripts/ci-switch.ps1`, which records
with the built-in list while ordinary programs, Settings (a Store
application) and the shell's flyouts come and go, and fails on any
`unknown_app` blackout longer than 100 ms. It then records Settings
once without and twice with `SystemSettings.exe` on the list: the frame
check must see Settings in the first, and with it on the list every
decoded frame must be black or the screen as it was before Settings
started. See "Identifying the window in front" in
[docs/capture.md](../docs/capture.md). It then runs
`scripts/ci-excluded-window.ps1`: `segcap-rec` records while a window
with `WDA_EXCLUDEFROMCAPTURE` set before it is shown (as the app does)
is opened four times, and a plain window as often; a `video_gap` of
more than 250 ms around an excluded window's opening fails the job. On
the hosted runner there was none at all.

The `audio-windows` job (`scripts/ci-audio.ps1`) installs a virtual
audio device (Scream) on the runner, which has none, and records with
`segcap-rec` while a 997 Hz tone plays through the default output
device: every segment has an AAC track, the decoded audio holds the
tone, and a recording made with nothing playing is silent. The recorder
records loopback only, so there is no microphone to check.

## To verify on Windows

The tests run on any platform with a fake recorder and without the
window toolkit. What they cannot show, and what has not been run on a
Windows build for this change, is listed below. Some of it has since
been run by hand on one Windows 11 laptop: the window left out of the
recording, resuming after a Windows restart (with every segment
sealed), and installing a newer build over an older one. Standby was
run as well. What passed and what it found is in the top-level
[README, "Checked on a Windows PC"](../README.md#checked-on-a-windows-pc).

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

- **Disk limits.** With the floor set above the free space of the data
  volume, Record is refused with the free space in the message. Fill the
  volume during a recording: within about two seconds the recording is
  sealed, the window says how much is free, and it starts again after
  space is freed. `GetDiskFreeSpaceExW` on a network share and on a
  volume with user quotas reports what the user may use.
- **Enrolling again.** Delete the device row on the server (or change
  its token) while recording: about five seconds after the first
  refused request (one refused probe) the window offers "Enroll again", no
  further session requests reach the server (one heartbeat at growing
  intervals does), and after enrolling the backlog uploads, except
  sessions the server already held under the old device, which are
  counted as refused.
- **The window is not in the recording.** On Windows 10 2004 or later
  and on Windows 11, record with the app window open over other
  content and play the segment: the desktop behind the window is in the
  video, with both capture methods (Windows Graphics Capture and Desktop
  Duplication). On Windows 10 1909 or older the window is recorded and
  the app says so. Whether the excluded window leaves any trace (a
  shadow, a border) has not been looked at.
- **Opening the window while recording stalls the video on one
  laptop.** Seen on Windows 11 with an Intel UHD integrated GPU driving
  the display, Windows Graphics Capture and the Intel Quick Sync
  encoder at 1080p60: every opening of the window held the video up
  for about 2.3 s (whether as a declared `video_gap` or as the same
  frame repeated is not known). The window is created hidden, excluded
  from capture and only then shown, and nothing the capture loop does
  waits for the window, its webview or the engine's commands. Neither
  CI check above sees it (no GPU, software encoder). Open the window
  while recording on such a machine, then read the recording's events
  and `logs\segcap.log`:
  - If the capture thread's own work blocked, the slots it held up are
    declared as a `capture_stalled` `video_gap` (or `encoder_dropped`
    if the encode blocked), and the line "the work on one frame slot
    took long and held up the slots after it" names the call in `what`
    with `took_ms`: `convert` (colour conversion on the graphics
    device), `encode` (the encoder and the hand-over to the writer),
    `poll` (taking the newest frame from Windows Graphics Capture),
    `redaction` (the look at the window in front), `topology` (the
    display layout check), or `elsewhere`: no single call took half the
    time (the thread did not run, the time went between the calls or to
    a rebuild of the graphics device, which is not timed, or several
    calls shared it).
  - If the capture source simply stopped delivering new frames, the
    last frame repeats in the video: nothing is declared, no line is
    logged, and neither CI check would see it. Only the video itself
    (a picture that stands still while the screen changes) shows it.

  Repeating it with Settings, Capture method "Desktop Duplication", and
  then with Encoder "Software only" (each from the next session) tells
  the capture path and the encoder apart.
- **Start with Windows.** Switch the option on, sign out and in: segcap
  is in the tray with no window, and Task Manager's Startup tab lists
  it. Switch it off: the Run value is gone. With the option on, disable
  the entry in Task Manager: segcap does not start and does not re-enable
  itself.
- **Resume after a restart.** With the consent on, start a recording and
  restart Windows from the Start menu: after sign-in (with autostart on)
  a new session records and says it resumed. Repeat with the consent
  off: nothing records. Repeat after pressing Stop first: nothing
  records. Kill the process from Task Manager while recording and start
  it by hand: it resumes, and crash recovery reports the cut segment.
- **Shutdown seals the recording.** Restart Windows while recording and
  check after the next launch that no recovery banner appears and the
  last segment of the session is sealed with its checksum. Whether the
  hidden window receives `WM_QUERYENDSESSION` in a packaged build, and
  whether Windows shows the block reason for a window that is never
  visible, has not been run. Start a shutdown with an unsaved document
  open in another program and cancel it: recording goes on in a new
  session.
- **An update while recording was intended.** Install an update from
  the window while idle after a recording was sealed for it; the new
  version resumes with the consent on. The NSIS installer closes the app
  through the Restart Manager in some cases, which arrives as the same
  session-end messages with `ENDSESSION_CLOSEAPP`: expected is that the
  recording is sealed, the app exits by itself within a few seconds (the
  installer does not have to kill it), and the new version resumes with
  the consent on. That path has not been run, and neither has a
  shutdown during which the seal hangs: the "Saving the last seconds of
  the recording." reason should leave the shutdown screen after at most
  10 seconds.
- **Record without a server, then update.** On a fresh install choose
  "Record without a server", then install a newer build twice: once
  from the window (Settings, About) and once by running the NSIS
  installer over the existing install. Expected each time: the new
  version opens on the recorder, not on the enrollment page, and
  `%APPDATA%\segcap\settings.json` still has `"local_only": true`.
  Run by hand once, with builds from before the fix: a reinstall asked
  again. The fixed build has not been run on Windows yet; the engine and
  UI tests cover the stored choice and the page it leads to.
- **Proxies.** With a manual proxy in Windows settings, with a setup
  script, with WPAD, and with `HTTPS_PROXY` set: enrolling and uploading
  work, and requests to object storage take the proxy the script gives
  for that host. `WinHttpGetProxyForUrl` has not been run here; how long
  it blocks on a network without WPAD is not known (the answer is cached
  for five minutes per host, a failure for one minute, and the lookup
  runs off the async runtime). A script that returns `DIRECT` for the
  server with a manual proxy also set: requests go direct. A script on a
  server that asks for Windows sign-in: the lookup succeeds on the second
  try, and a script URL that does not exist is asked once, without
  credentials. A proxy that wants NTLM gives the sign-in
  message. Behind an HTTPS inspecting proxy whose root is in the Windows
  store uploads work; with the root missing the error names the
  certificate.
- **Pausing and limiting uploads.** With a backlog, press "Pause
  uploads": the send rate drops to zero within a few seconds and the
  window says uploads are paused; "Resume uploads" continues without
  re-sending verified parts. Set a limit of 2 Mbit/s and compare the
  rate in Task Manager's network graph over a minute. The token bucket
  and the pause are tested against a local server; the rate on a real
  link has not been looked at.
- **Metered connections.** Mark the Wi-Fi as metered in Windows
  settings, or tether to a phone: within about five seconds uploads
  wait and the window says why; with "Upload with the metered limit"
  they run at that limit. `GetInternetConnectionProfile` and
  `GetConnectionCost` have not been run here, including what they
  answer with no connection and on a VPN over a metered link.
- **Battery.** Unplug a laptop with a backlog: uploads wait and the
  window says why; plug it in: they continue. With "Upload on battery"
  on they do not wait. `GetSystemPowerStatus` on a desktop without a
  battery and on a UPS has not been run.
- **Background priority.** While uploading, the two `segcap-upload`
  worker threads show priority "Below normal" in Process Explorer, other
  `segcap-upload` threads (journal calls) show "Normal" except while one
  hashes a segment, and reads of segment files have I/O priority "Low";
  capture and encoder threads are unchanged. Whether the lower priority
  slows uploads noticeably on a busy PC, and whether the low I/O hint is
  honoured on a network share, is not known.
- **The window comes and goes,** the parts CI does not drive (see
  "Covered by CI" above for the rest): uploads continue while the
  window is closed; a window opened during a recording is not in the
  recording; close the window and let a recording fail to restart: the
  window that opens shows the error; an update still ends the app.
- **Memory and CPU.** The four claims under "What is claimed, and what
  is measured" above.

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
  application on a busy machine, and Calculator, with neither on the
  list. Expected: its frame is never shown empty, and no black frames
  and no `redaction started reason=unknown_app` in the log: the
  application is named from its package before its content exists
  (with `SEGCAP_LOG=info,segcap_capture=debug` the log says "named from
  its package" and how long it took). Still to confirm on Windows 11:
  that the frame carries the AppUserModelID from the moment it comes to
  the front, as it does on the CI runner.
- **Shell flyouts.** Open the OneDrive flyout, the notification centre
  (Win+N), quick settings (Win+A) and the calendar flyout of the clock,
  with a program in front that is not on the list. Expected: no black
  frames; the last frame may repeat for up to a fifth of a second. With
  a program on the list visible behind the flyout: black
  (`blocked_app`) while no window is in front, which is the intended,
  stricter behaviour.
- **The log on a real PC.** Record for an hour with a few blocked
  programs and a password box in use, then read
  `%LOCALAPPDATA%\segcap-data\logs\segcap.log`. Expected: the capture
  method and encoder, sealed segments, every video gap with its cause
  and every redaction with its reason and length; no program name,
  window title, key or user name anywhere in it, and paths under the
  profile written as `%LOCALAPPDATA%` and the like. Also hold the file
  open in a viewer that does not let it be renamed while the app logs a
  lot (`SEGCAP_LOG=debug`): the folder keeps at most four files of at
  most 4 MiB. A video gap like the one of 2.27 s
  seen on a laptop (not reproduced on the runner) should now be in the
  log with its cause.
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
