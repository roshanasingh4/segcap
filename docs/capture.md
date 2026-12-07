# Capture pipeline

What the Windows recorder (`segcap-capture`) records, how a session ends,
and what it does not capture. The wire format of the events mentioned here
is in [api.md](api.md).

## What a session contains

- One monitor, as H.264 video at a constant frame rate, upright, at the
  monitor's native size (even dimensions). Every frame slot gets a frame;
  a screen that did not change repeats the previous one. A slot that
  ends up without a frame of its own is a hole and is declared (see "Gaps
  in the video"). Monitors larger than 4096x2304
  are scaled down to fit (aspect preserved); an explicit output size
  overrides this.
- An AAC audio track with the system's default output device (WASAPI
  loopback). The track exists whenever the AAC encoder is available, even
  with no output device: it then holds silence, and real audio is attached
  when a device appears. `audio_endpoint` events say which of the two a
  stretch of silence is.
- Input events: mouse, keys (virtual-key and scan codes, never text),
  foreground window changes. Logging can be paused at any time.
- Not everything: keys typed into password fields are counted instead
  of recorded, and while a program on the never-recorded list is in
  front (or the PC is locked) the video is black, the audio silent and
  input only counted. [privacy.md](privacy.md) says exactly what is
  left out and when.
- Context events that are recorded even while input logging is paused:
  `display_geometry`, `session_locked`, `session_unlocked`, `input_blind`,
  `input_restored`, `audio_endpoint`, `video_gap`, and
  `redaction_started` / `redaction_ended` for a redaction that blacks
  the video. They carry no user
  input. An audio device is identified by a short hash tag (`ep-` and
  eight hex digits), never by its name, which usually contains the
  owner's name.
  Two of them say a little about the person while logging is paused,
  and are recorded all the same because a reader needs them:
  - `input_restored` is written at the first input the hooks receive
    after a blind stretch, so its `t_hns` is the time of one mouse
    movement or key press (not which, and not where). It also means the
    blind stretch ends at the first input after it, which can be later
    than the moment the elevated window lost the focus.
  - `display_geometry` carries `keyboard_layout`, the input locale of
    the foreground window's thread when the event was written (a
    language and layout setting, for example `04090409`). It is a
    snapshot, taken when the geometry is published, not a log of layout
    switches.

With input logging switched off for a whole session
(`RecorderConfig::input_events = false`, `segcap-rec record --no-input`)
no hook is installed and the session is marked `input_events: false`. The
event file next to each segment is still written, and still holds the
context events above except `input_blind` and `input_restored`, which
only exist while hooks are installed.

Segments target 4 seconds by default (a segment always ends on a keyframe,
and there is a keyframe every second).

## Choosing the monitor

The monitor is chosen once, at session start: the primary monitor, an
index, or a stable id (`RecorderConfig::monitor_id`, `segcap-rec record
--monitor-id`). The stable id is the monitor's device interface path where
the OS reports one, else its GDI device name; `segcap-rec probe` lists it
as `stable_id`.

A running session never moves to another monitor. After a graphics device
loss the same monitor is looked up again by its stable id. If it is gone
(unplugged, disabled), the session ends with `display_lost`.

## Mapping input to video

Mouse coordinates are virtual-desktop physical pixels and are global: the
pointer can be on a monitor that is not recorded. The `display_geometry`
event (at time 0, and whenever it changes) carries the recorded monitor's
rectangle, the rectangle its image occupies inside the video frame and the
whole monitor topology, which is everything needed to map a point to a
video pixel or to decide that it is not in the video.
`segcap_core::model::DisplayGeometry::map_point` implements the mapping.
`pointer_monitor` events mark the moments the pointer enters or leaves the
recorded monitor.

## How a session ends

`RecorderHandle::stop()` returns a summary with a `stop_reason`; the same
reason is written to the journal as a `recorder_stopped` session event.
`RecorderHandle::stop_because(reason)` is the same stop made on someone
else's behalf: the session records `reason` instead of `requested`, unless
the pipeline had already stopped on its own, whose reason then stands.
While recording, `RecorderHandle::is_failed()` turns true once the pipeline
stopped on its own, and `RecorderHandle::stop_reason()` says why.

| Reason | Restartable | Meaning |
|---|---|---|
| `requested` | no | `stop()` was called. |
| `session_end` | no | `stop_because(StopReason::SessionEnd)` was called: the tray app sealed the recording because Windows is signing out, restarting or shutting down (or the Restart Manager closes the app). A system end, not a stop by the user. |
| `app_update` | no | `stop_because(StopReason::AppUpdate)` was called: the tray app sealed the recording before an update of itself is installed. |
| `suspend` | yes | The system suspended. The session is sealed before the machine sleeps where the notification allows it. |
| `clock_jump` | yes | The process was frozen while the machine was awake (a debugger, a paused virtual machine): the capture loop asked to sleep for a frame and woke more than 5 seconds late, or one pass of its own work took more than 90 seconds. Up to 90 seconds inside the recorder's own calls is a blocked call, not a jump; see "A blocked capture loop" below. |
| `display_lost` | yes | The recorded monitor went away. |
| `device_lost` | yes | The graphics device was lost more than three times in ten minutes, or could not be rebuilt. |
| `encoder_changed` | yes | The encoder's parameter sets changed mid-session (a rebuild selected a different encoder). |
| `segmenter_stall` | no | The disk accepted no video for 60 seconds. |
| `write_error` | no | Writing a segment or the journal failed. |
| `error` | no | Anything else. |

Restartable means: start a new session (after resume, for `suspend`). The
capture crate does not restart by itself; the tray app does (see
"Automatic restart" below). Nothing is ever encoded across a suspend or a
frozen process: no frame is stretched over it and no silence is generated
to fill it.

Audio trouble never ends a session. A lost or slow audio endpoint leaves
silence in the track (bracketed by `audio_endpoint` events), reopening is
retried with a pause that grows from 1 to 16 seconds, and an audio loop
that fell behind catches up in steps of at most one second of silence.

## A blocked capture loop

A call into the OS can take seconds: a display driver during a monitor
hot-plug, a GPU timeout, an encoder rebuild, a Bluetooth audio device that
is out of range. From the inside that looks like the clock running far
ahead of the loop, which is also what a suspend looks like. The recorder
tells them apart with two clocks and by knowing which part of an iteration
the time went into:

- the session clock counts through sleep, the system's unbiased interrupt
  time does not. More than a second of difference between them over an
  interval means the machine slept: `suspend`;
- a long interval with the machine awake that covers the loop's own calls
  is a blocked call, up to 90 seconds. The session continues;
- a long interval with the machine awake that covers only the loop's
  short sleep is a frozen process: `clock_jump`;
- more than 90 seconds inside the loop's own calls with the machine awake
  is treated as a frozen process too: `clock_jump`. No call the recorder
  makes is known to take that long, a process frozen in the middle of its
  work looks the same from the inside, and a session is not continued
  across a hole of minutes or hours. Nothing is encoded after such an
  interval; the app starts a new session.

After a blocked call the video loop resynchronises to the clock, counts
the frames it could not take as skipped, forces a keyframe and declares
the time without video as a `video_gap` (`cause`: `capture_stalled`), as
it declares every slot it passed over.
`RecorderStats::loop_stalls` counts these. A frame is stamped with the
slot that is due when it was fetched, not the one that was due before
the calls that fetched it: if the display check or the capture call
blocked for more than 2 seconds, the frame they return is placed after
the hole, never in front of it. When the recorded monitor
cannot be found during a device rebuild the lookup is retried for 3
seconds before the session ends with `display_lost`: during a hot-plug
the monitor list is briefly empty.

## Gaps in the video

The video is paced by the session clock: frame slot `n` is at
`n / fps` seconds, and each slot gets a frame. When nothing new was
captured for a slot (Windows.Graphics.Capture delivers nothing while the
screen does not change) the slot repeats the previous frame; that is not
a hole. A slot that has no frame of its own in the file is one, and a
recording can have such holes while the session continues:

- the capture loop did not get to the slot: it woke late (a busy or
  throttled CPU, a slow conversion or encoder call), a call into the
  system blocked, the graphics device was rebuilt (`cause`:
  `capture_stalled`). The loop never makes up missed slots in a burst;
- the encoder was given the frame and did not return it: a hardware
  encoder that does not ask for input in time has its oldest queued frame
  dropped (at most three wait), an encoder can skip a frame under rate
  control, and output that cannot be written is dropped (`cause`:
  `encoder_dropped`);
- the disk could not keep up. Video is dropped in whole GOPs and resumes
  at a keyframe as soon as the writer has room (`cause`:
  `writer_backpressure`). Only a writer that accepts nothing for 60
  seconds ends the session (`segmenter_stall`).

Every hole is declared, however short: one missed slot at 60 fps (17 ms)
is a `video_gap` like a hole of minutes. The recorder finds them on the
frames that reach the segment writer, by their slots, so a hole is
declared whatever caused it. A hole at the very start counts too: when
the session's first frame is not for the first slot paced, the slots
before it are declared. Each hole is a `video_gap` event in the input
event stream, with its start (the time of the first slot without a
frame), its duration and the number of frame slots lost. The event is
stamped with the time of the frame that ends the hole. The journal does
not get a row per hole: a machine that misses slots all the time would
write thousands an hour. It gets a `video_gaps` session event per cause
instead, at most once a minute of session time: how many holes there
were since the last one, the slots and the time they lost, the longest,
and the first and last of them. The holes not yet summarised when the
session ends are summarised before it ends, whether it ends normally or
on an error. Short holes are logged at most once a minute, with the
number not logged; each one is still an event. When the work on one
slot takes 250 ms or more (fifteen slots at 60 fps), the log also says
where the time went, at most once every 10 seconds: the line "the work
on one frame slot took long and held up the slots after it" with
`blocked_ms` (the whole slot), and in `what` the call that took most of
it with its `took_ms`: `topology` (the display layout check), `poll`
(taking the newest frame from the capture source), `redaction` (the
look at the window in front), `convert` (colour conversion on the
graphics device) or `encode` (the encoder and the hand-over to the
writer). `what=elsewhere` means no one call accounts for half of the
time: the thread did not get to run, the time went between the calls or
to a rebuild of the graphics device (which is not one of the timed
calls), or several calls shared it.
That line does not replace the declaration; it is what makes a
`capture_stalled` hole seen on one machine traceable to a call. In the
files a hole appears like this:

- up to 2 seconds without a frame: the last frame before the hole is
  shown for that long. Nothing else changes;
- more than 2 seconds: the open segment ends at the last frame before the
  hole, and a new segment begins at the first keyframe after it. Segment
  timestamps stay session-absolute, so the next segment's `start_hns` is
  later than the previous one's end by the length of the hole. Audio that
  falls into the hole stays with the earlier segment up to its end and is
  not carried into the next one, so audio and video start together again.

If the session ends inside a hole of more than 2 seconds after the
segment before it was sealed (video came back, but not yet with a
keyframe), the input events since then, the `video_gap` declaration
among them, have no segment to go to. A sealed events file is not
reopened: its digest is in the journal and it may already be uploading. They are written to the
journal as `trailing_input_events` session events instead and reach the
server that way (see [api.md](api.md)); nothing is dropped without a
trace. The hole is counted in a `video_gaps` session event in any case.

No fragment (a segment file is written as a sequence of them) therefore
spans more than 12 seconds, however long the hole was: a fragment is cut
once it holds 10 seconds of video, and no frame in it is held for more
than 2. That is the longest fragment the server accepts. A segment can be
longer than its target when keyframes are late, but never across a hole.
Players see the hole as a discontinuity: the playlist puts one before every segment file, and the
dashboard places each segment on the timeline by its own start time.

## Automatic restart

The tray app answers a restartable stop by starting a new session itself:

- `suspend`: after the machine has been back for 3 seconds (it compares
  the same two clocks). If no sleep is observed within 20 seconds of the
  notification, the suspend was cancelled and the session starts anyway.
  The interruption is often only dealt with after the machine is back:
  the capture loop finds the sleep on its clocks once it runs again, or
  the suspend was announced and the machine slept before the last segment
  was sealed. That is still an observed sleep. The stop summary says how
  long the recorder saw the machine asleep (`slept_secs`), and the app
  reads its own clocks before it seals, not after;
- every other restartable reason: after 2 seconds, counted from the
  moment the app noticed the interruption (sealing the interrupted
  session is part of the 2 seconds, not added to them);
- an attempt that fails (the display is not back yet) is repeated after
  2, 4, 8, 16 and then every 30 seconds, for up to 10 minutes of awake
  time;
- at most 5 automatic restarts in any 10 minutes. The next interruption
  inside that window stops the recording with a message that says so.
  The window is counted in awake time, so a night asleep does not clear
  it. A suspend after which the machine really slept is not counted at
  all: closing the lid six times in ten minutes is ordinary use and every
  one of them restarts. A suspend notice that is not followed by sleep
  (the 20 second case above) is counted like any other interruption.

While a restart is pending the app's state is `resuming` and it says what
it waits for ("Resuming after sleep", "Waiting for the display to come
back"). Stop cancels a pending restart; if the new session is being
started at that moment it is sealed at once. A Stop that arrives while
the interrupted session is still being sealed is accepted and remembered:
nothing restarts after it. A restart passes the same checks as a start by
the user: it does not happen when the data folder or server was changed
and waits for an application restart.

A restart also goes through the app's exit gate, like a start by the
user. Once the app is quitting, a pending restart is cancelled and an
interruption leaves nothing pending. While an update is being installed
a pending restart is held, and the installer's seal then cancels it, as
it ends a recording that began just before the gate closed. If the
install is given up after the seal (the channel no longer offers the
update, the installer does not start), the app starts recording again in
a new session; only if it is given up before the seal does the held
restart itself go ahead. A restart that is
already inside the recorder's start when the gate closes is waited for,
and the session it started is sealed before the process ends. An update
is never installed over a pending restart: "Install and restart" is
refused while the state is `resuming`, with the reason, until the user
stops the recording.

The app records the primary display. After `display_lost` the new session
therefore records whichever display is primary at that moment, which is
not necessarily the one that went away (undocking a laptop makes its own
panel primary). The restart does not wait for the original display to
return: the setting is "the primary display", and the new session's
`display_geometry` event names the monitor it records, so a reader can
see the change.

The new session's journal gets a `session_continues` session event naming
the session it continues and the reason, so a reader can put the two
recordings one after the other. Each session keeps its own clock; the
time between them (the sleep) is in neither.

A session the app resumes at launch is linked the same way: its
`session_continues` event names the session that was recording when the
app last ended, with that session's stop reason (`session_end` after a
restart or shutdown of Windows, `app_update` after an update) or
`interrupted` when it ended without a stop (a crash, a power loss). A
launch after the user stopped the recording resumes nothing and links
nothing.

`segcap-rec` records one session and exits; a script that wants the same
behaviour restarts it when the JSON summary says `"restartable": true`.
The summary's `slept_secs` is above zero when the machine slept around
the end of the session.

## The machine around the recording

`segcap_capture::host` holds the Windows calls that are not capture
itself but decide whether a recording survives an ordinary working week.
Each module is a thin wrapper; what to do with the answers is decided in
the app's engine and in the uploader, where it is tested without
Windows. The behaviour is described in
[`app/README.md`](../app/README.md#running-unattended).

| Module | Windows API | Used for |
| --- | --- | --- |
| `host::disk` | `GetDiskFreeSpaceExW` | Free space of the data volume, for the floor under which recording is held |
| `host::window` | `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)`, `RtlGetVersion` | Keeping the recorder's own window out of the video (Windows 10 2004 and later) |
| `host::autostart` | `HKCU\...\Run` | Starting with Windows, in the tray |
| `host::session_end` | `WM_QUERYENDSESSION`, `WM_ENDSESSION`, `ShutdownBlockReasonCreate` | Sealing the open segment before sign-out or shutdown |
| `host::proxy` | `WinHttpGetIEProxyConfigForCurrentUser`, `WinHttpGetProxyForUrl` | The user's proxy settings, and evaluating a setup script |
| `host::conditions` | `NetworkInformation.GetInternetConnectionProfile`, `GetConnectionCost`, `GetSystemPowerStatus` | Whether the connection is metered and whether the PC runs on battery, for holding uploads |
| `host::priority` | `SetThreadPriority(THREAD_PRIORITY_BELOW_NORMAL)` and back to normal, `SetFileInformationByHandle(FileIoPriorityHintInfo)` | Running uploads and hashing below the user's own work, never a thread while it runs journal calls. Capture and encoder threads are not touched |

On other platforms every one of them answers "not available" and
nothing is held, excluded or registered.

A recorder window that is excluded from capture is invisible to both
capture paths: the frame shows what is behind it. On Windows builds
before 19041 the window is recorded like any other window; see the
limitations below.

## Identifying the window in front

Redaction fails closed: a window whose program is not known is left out
(`unknown_app`, see [privacy.md](privacy.md)). The recorder holds the
last frame for 200 ms before it blacks anything out, so a window that
is identified within that time costs at most a few repeated frames and
no blackout. Blackouts of a third to almost half a second when
Calculator started or the OneDrive flyout opened meant that some
windows took longer than that to identify.

### Why it took about 400 ms

The foreground is looked at synchronously, on every video frame, every
audio read and every key, and on the `EVENT_SYSTEM_FOREGROUND` event;
there is no polling interval to shorten. The time went into two kinds
of window that could not be identified when they first came to the
front:

- **Store applications** (Calculator, Settings) are shown in a frame
  that belongs to `ApplicationFrameHost.exe`. The recorder named the
  application by the process of the content window inside the frame,
  and that window is only put into the frame once the application has
  started. Until then the frame was "not identified yet". On the
  hosted runner (Windows Server 2025) Settings was black for 1,466 ms
  on its first start and 400 ms on a second one.
- **Shell surfaces** (the notification centre, flyouts of the
  notification area such as OneDrive's) take the input before they have
  a window that Windows calls the foreground window, so for a while
  there is no foreground window at all. That is treated as unknown
  after the grace. On the runner the notification centre left the
  foreground empty for 482 ms, of which 300 ms were black.

### What the recorder does now

- **A Store application is named from its package.** The frame carries
  the application's AppUserModelID (the window property
  `System.AppUserModel.ID`) from the moment it is shown. The id names
  the package family and the application in it; the recorder finds the
  installed packages of the family (`GetPackagesByPackageFamily`,
  `GetPackagePathByFullName`) and reads the `Executable` of that
  application from their `AppxManifest.xml`, for example
  `CalculatorApp.exe`. That is the same name the content window would
  give, so the same rules apply. The lookup is done by a thread of its
  own (`segcap-identify`), not under the lock that video, audio and
  input share. It holds no guess:
  - When the family has several packages (an update being installed,
    two architectures), the one with the highest version decides;
    packages without the application (resource packages) are left
    aside. Packages of that version that name different executables, or
    a version that cannot be read, leave the window unresolved.
  - What a manifest says is kept per package full name, which includes
    the version, so an update that renames the executable is read
    afresh. A manifest that could not be read is not read again for
    5 s, and meanwhile the window is unresolved.
  - The package names the application the frame was opened for; the
    content window is the process that is actually there. Once the
    content window exists, its process decides, and if that process
    cannot be read the window is unresolved again, whatever the package
    said.
  - A frame without an id is judged by its content window when that
    appears, as before. Short 8.3 file names are expanded on the same
    thread.
- **The lookup is made before the frame is in front.** The first lookup
  in a recorder process was the slow one: on the runner 25 to 108 ms,
  and once 445 ms, which left Settings black for 266 ms after the grace.
  Part of that is paid once per process (the shell's property store and
  the package APIs), part once per package (its manifest from a cold
  disk), and part on every lookup: the query for the family's packages
  took 1 to 25 ms even with the manifest in memory, the longer times
  while the system was starting the very application whose frame had
  just come to the front. So a third thread (`segcap-read-ahead`) uses
  the property store and the package query once when the recording
  starts, looks up the frames that are shown (`IsWindowVisible`; a frame
  the frame host keeps hidden is looked up if it is shown later), and
  then looks up every frame that the frame host creates or shows
  (`EVENT_OBJECT_CREATE`, `EVENT_OBJECT_SHOW`) as soon as it has its id. The frame is shown some
  tens of milliseconds before it is in front (25 to 95 ms on the
  runner), and the lookup made then is not held up by the application's
  start. Meanwhile it reads the manifests of every main package
  registered for this user, the system's own applications included (as
  the package manager lists them), one per pass of its loop, also while
  a frame it looks at has no id yet. A frame that never gets one would
  otherwise hold the reads up for two seconds: on the runner the second
  and third recordings start with a frame that is visible to
  `IsWindowVisible` (probably cloaked, as the frame host keeps it for
  later) and has no id, and before this the reads there took about
  2 s instead of 11 to 30 ms. Only the file read is
  made at background priority. So the manifest of an application
  started later is already in memory: one run on the runner read the
  Settings manifest from a cold disk in 186 ms. The manifests it reads
  are kept with the others; what it named for the frame is kept for
  that frame and that id for half a second, several times the 25 to 95
  ms between shown and in front, so that the family's package list it
  used is at most that old.
  When the frame comes to the front the identify thread reads its id
  again and uses that answer only for the same frame with the same id;
  otherwise it looks the package up itself, as before. A read ahead
  that fails is not remembered, and once the content window exists its
  process decides, as before.
- **With no foreground window, what is on the screen decides.** Once
  the grace is over and there is still no foreground window, the rules
  are applied to every top-level window that is visible, not minimised
  and not cloaked on any monitor. If none of them is blocked and all
  are named, the screen is recorded; if one is blocked, the video is
  black with that window's reason; if a window cannot be named it stays
  `unknown_app` (`unnamed_window_on_screen` in the log), and so it does
  when there are no windows at all (`no_windows_on_screen`). This is
  stricter than the foreground rule, not looser: a blocked program that
  is merely visible behind the flyout also blacks the screen out. The
  secure desktop and a locked session are recognised before this and
  keep their own reason.

  Enumerating the windows and opening their processes is more than a
  look at one window, so it is not done under the lock or in the input
  hooks. While there is no foreground window, the video thread collects
  the windows for every frame slot, after it took the frame, and the
  audio thread at most every 20 ms, both before they take the lock. The
  hooks use the newest collection if it is at most 150 ms old and
  otherwise count the screen as unknown. On the runner a collection
  took 0.3 to 0.4 ms. Nothing is kept from one collection to the next, so a
  process id that is used again is never taken for the program it was.

Nothing became less careful. A window that is still not known after the
grace is black, as before.

### Measured on every pull request

`scripts/ci-switch.ps1` (the `capture-windows` job, step "Window
switching") checks both directions.

First, ordinary switching. It records with the built-in list while it
starts, switches to and closes ordinary programs: Notepad, Alt+Tab
between two Notepads, a command prompt, Explorer, Character Map,
Calculator, Settings twice, the Start menu, the notification centre,
quick settings and the hidden icons of the notification area. None of
them is on the list. A probe reads the foreground window every
millisecond next to the recording, so the summary says what was in
front at each moment. The step fails if any `unknown_app` redaction
after the first switch lasts longer than 100 ms. That bound is three
frames at 30 fps: a window that is identified when it comes to the
front is never blacked out at all, so any blackout here means a window
went unidentified for longer than the 200 ms grace, and more than three
black frames is plainly visible.

The first recording ends with no window in front on purpose (the
foreground handed to the desktop), and every stretch of 300 ms or more
without a foreground window must have the recorder judge the windows on
the screen, so that path is checked whenever the machine produces such
a stretch; the summary says how often it did.

Then a blocked Store application, with Settings in the light theme.
Over a plain red window the script records Settings once with
`SystemSettings.exe` not on the list, as a control, and then twice with
it on the list. Every decoded frame (as a 16x12 thumbnail, the taskbar
row left aside) is sorted into black (dark and flat), the screen as it
was before Settings started, or something else. The control must show
Settings in at least a second of frames, so the classifier is known to
see it; with Settings on the list, not one frame may show it.

On the runner, before and after this change:

| Surface | Before | After |
| --- | --- | --- |
| Settings, first start | 1,466 ms black | no blackout (named from its package in 20 to 118 ms; once 445 ms, 266 ms black) |
| Settings, first start, read ahead | (as above) | no blackout (named in 0.1 to 10 ms when in front, from the lookup made when the frame was shown; every manifest read when the recording started, about 40 in 11 to 30 ms, also with a frame without an id there) |
| Settings, second start | 400 ms black | no blackout (named in 1 to 20 ms; read ahead: 0.1 to 10 ms) |
| Notification centre | 300 ms black | no blackout (no foreground window for about 185 to 500 ms, the windows on the screen judged in 0.2 to 0.5 ms) |
| Every other program and surface | no blackout | no blackout |
| Settings with `SystemSettings.exe` blocked | (not checked) | black from the first frame it was in front: 0 of about 720 frames show Settings (in the control, without the rule, about 75 of 565 do) |

The runner has no Calculator Store application and no OneDrive (its
Calculator is the classic `win32calc.exe`), so those two cases are
covered by the mechanisms above, not by the run itself; see "To verify
on Windows" in [app/README.md](../app/README.md).

## Encoder selection and CPU budget

A hardware H.264 encoder on the capture adapter is preferred; the
Microsoft software encoder is the fallback. When only the software encoder
is usable the recorder says so in `RecorderStats::notices` and limits
itself to 1920x1080 at 30 fps, because software H.264 above that takes
more CPU than a background recorder should.
`RecorderConfig::allow_heavy_software_encode` (`segcap-rec record
--allow-heavy-software`) lifts the limit. An explicitly configured output
size is kept; only the frame rate is limited then.

## Known limitations

- **One monitor is recorded while input is global.** Keys and clicks that
  go to a window on another monitor are logged but not visible in the
  video. `pointer_monitor` events and the `monitor_id` of `focus_change`
  events say when that is the case.
- **HDR is captured as 8-bit SDR.** On an HDR display the recording is
  tone-mapped by the OS capture path (or clipped, with DXGI duplication)
  and does not reproduce HDR highlights. `hdr_active` in the geometry
  records that the display was in HDR mode.
- **Only the default shared-mode audio output is recorded.** Applications
  that use ASIO or WASAPI exclusive mode, or that play to a device other
  than the default one, are silent in the recording. Microphone input is
  not recorded.
- **No input events while an elevated window is in the foreground.**
  Windows does not deliver low-level hooks from elevated applications to a
  non-elevated recorder. The recorder notices (it sees the OS input time
  advance without hook activity) and brackets the stretch with
  `input_blind` and `input_restored`, but the events themselves cannot be
  recovered. The video is unaffected. Nothing typed on the secure desktop
  (UAC prompt, lock screen) is ever logged; typing there looks the same
  to the recorder as typing into an elevated window, so a UAC prompt that
  is typed into leaves an `input_blind` / `input_restored` pair in the
  log, and nothing else.
- **The recorder window is recorded on Windows 10 before version 2004.**
  Those builds cannot leave a window out of a capture. The app says so
  while its window is open; closing the window to the tray keeps it out.
  The tray menu is recorded on every build while it is open.
- **Opening the recorder window can stall the video on some machines.**
  On one laptop (Intel UHD integrated GPU, Quick Sync encoder, 1080p60)
  each opening of the app window held the video up for about 2.3 s
  (whether as a declared `video_gap` or as the same frame repeated is
  not known). What blocks is not known yet, and it does not happen on
  the CI runners, which measure it (no GPU there). If the capture
  thread's own work blocked, the slots it held up are declared as a
  `capture_stalled` `video_gap` (or `encoder_dropped` if the encode
  blocked), and the log line about a slow frame slot ("Gaps in the
  video" above) names the call. If the capture source simply stopped
  delivering new frames, the last frame repeats: nothing is declared,
  no line is logged, and neither CI check would see it. See "To verify
  on Windows" in [app/README.md](../app/README.md).
- **Pen pressure and tilt are not captured.** Pen and touch input appear
  as the mouse events Windows synthesises from them.
- **Windows 10 capture border and cursor.** Windows.Graphics.Capture
  shows a yellow border around the captured monitor on the user's screen.
  The recorder switches it off where the OS allows that (Windows 11 and
  later); on Windows 10 it stays visible for the whole recording. With the
  DXGI Desktop Duplication fallback (used where Windows.Graphics.Capture
  is unavailable) the cursor is composited by the recorder: animated
  cursors update only when the system reports a new shape, and if
  compositing fails the recording continues without a cursor
  (`cursor_in_video` is then `false`).
- **Protected content is black.** Windows excluded from capture by their
  application (DRM video, some password managers and banking
  applications) appear as black rectangles.
- **Lock screen.** The recorder does not pause when the workstation is
  locked. It keeps the timeline going with black frames and silence
  (a redaction with the reason `secure_desktop`, see
  [privacy.md](privacy.md)) and marks the stretch with `session_locked`
  / `session_unlocked`. Pausing is the caller's decision.
- **Redaction goes by the foreground window.** A program on the
  never-recorded list is hidden while it is in front, not while it is
  visible behind another window. The other limits of redaction are
  listed in [privacy.md](privacy.md).
