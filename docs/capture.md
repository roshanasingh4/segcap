# Capture pipeline

What the Windows recorder (`segcap-capture`) records, how a session ends,
and what it does not capture. The wire format of the events mentioned here
is in [api.md](api.md).

## What a session contains

- One monitor, as H.264 video at a constant frame rate, upright, at the
  monitor's native size (even dimensions). Monitors larger than 4096x2304
  are scaled down to fit (aspect preserved); an explicit output size
  overrides this.
- An AAC audio track with the system's default output device (WASAPI
  loopback). The track exists whenever the AAC encoder is available, even
  with no output device: it then holds silence, and real audio is attached
  when a device appears. `audio_endpoint` events say which of the two a
  stretch of silence is.
- Input events: mouse, keys (virtual-key and scan codes, never text),
  foreground window changes. Logging can be paused at any time.
- Context events that are recorded even while input logging is paused:
  `display_geometry`, `session_locked`, `session_unlocked`, `input_blind`,
  `input_restored`, `audio_endpoint`, `video_gap`.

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
While recording, `RecorderHandle::is_failed()` turns true once the pipeline
stopped on its own, and `RecorderHandle::stop_reason()` says why.

| Reason | Restartable | Meaning |
|---|---|---|
| `requested` | no | `stop()` was called. |
| `suspend` | yes | The system suspended. The session is sealed before the machine sleeps where the notification allows it. |
| `clock_jump` | yes | The session clock jumped by more than 5 seconds without a suspend notification (process frozen, VM paused). |
| `display_lost` | yes | The recorded monitor went away. |
| `device_lost` | yes | The graphics device was lost more than three times in ten minutes, or could not be rebuilt. |
| `encoder_changed` | yes | The encoder's parameter sets changed mid-session (a rebuild selected a different encoder). |
| `segmenter_stall` | no | The disk accepted no video for 60 seconds. |
| `write_error` | no | Writing a segment or the journal failed. |
| `error` | no | Anything else. |

Restartable means: start a new session (after resume, for `suspend`). The
recorder does not restart by itself. Nothing is ever encoded across a
clock discontinuity: no frame is stretched over it and no silence is
generated to fill it.

A slow disk does not end the session. Video is dropped in whole GOPs and
resumes at a keyframe as soon as the writer has room; each interruption is
a `video_gap` event. Only a writer that accepts nothing for 60 seconds
ends the session.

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
  (UAC prompt, lock screen) is ever logged.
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
  locked; it records the lock screen and marks the stretch with
  `session_locked` / `session_unlocked`. Pausing is the caller's decision.
