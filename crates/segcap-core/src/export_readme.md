# segcap dataset export

One recorded session of a video editor's screen, packaged for training:
what was on screen (video) and what the person did (input events), on one
shared clock. This file describes export schema version 4.

## Files

| File | What it is |
| --- | --- |
| `manifest.json` | Session facts, the recorded display, the clock, the list of clips and gaps, totals, and the size and SHA-256 of every other file. Read this first. |
| `events.jsonl` | Every input event of the session, one JSON object per line, sorted by time. |
| `actions.jsonl` | The events reduced to actions (click, drag, scroll, hotkey, ...), each with the frame to look at before it. Start here for training. |
| `episodes.jsonl` | The session cut into spans of continuous work, with idle time, pauses and holes labelled. |
| `steps.parquet` | The actions as a table, one row each, with the episode they belong to. |
| `segments.jsonl` | The recorder's original segment files that this export was built from, with their checksums. |
| `DATASET_CARD.md` | A one-page summary of this export: how much is in it, what was redacted, known limitations, where it came from. |
| `video/clip_NNNN.mp4` | The screen recording. Each clip is one unbroken stretch of video as a fragmented MP4 (H.264, plus AAC audio if the session recorded it). |
| `video/clip_NNNN.frames.jsonl` | Only for a clip whose frames are not evenly spaced: the exact time of every frame. |
| `frames/` | Only if the export was made with `--keyframes`: the frame before each click, drag and hotkey as a PNG. See Keyframes. |

## Clips and gaps

The recorder writes video in short segments. Segments that follow each
other without a break are joined into one clip, without re-encoding. Where
a segment was lost (a crash, a deleted file, a failed checksum), the video
stops and a new clip starts after the hole. Each hole is listed under
`gaps` in the manifest with the segments it covers and, where known, its
start and length. `complete` is true only when there are no gaps and no
segment was still being recorded at export time.

A clip also ends wherever the video itself has a hole, although no
segment is missing: `starts_after` of the next clip is `video_gap` if
the recorder dropped frames there (its disk or its capture could not
keep up for more than two seconds), or `time_discontinuity` if the
recording was stopped and resumed. Inside a clip frame times never
skip. These holes are not listed under `gaps` and do not make
`complete` false; input from a `video_gap` is in the events, without a
frame. Where frames were dropped for less than two seconds the clip
simply shows the last frame for that long, and a `video_gap` event in
`events.jsonl` says so.

Nothing is invented to fill a gap. If you need unbroken episodes, treat
each clip as its own episode.

## The clock

Every time in the export is on the session clock, which starts at zero
when the session starts. The unit is HNS: 100 nanoseconds, so
10,000,000 HNS per second. `t_s` is the same time in seconds.

Video timestamps inside the clip files are on that same clock, in ticks
of 1/90000 second. They are not reset at the start of each clip: the first
frame of a clip that begins 80 seconds into the session has timestamp
80 s, and `clips[i].start_ticks` says so.

To convert: `tick = round_half_away(t_hns * 9 / 1000)`, that is the
nearest integer, a half rounding away from zero. In integer arithmetic,
for times that are not negative: `tick = (t_hns * 9 + 500) // 1000`. The
recorder rounded each frame's time the same way.

## From a time to a frame

The frame on screen at a time is the last frame that starts at or before
it: the last frame with `pts_ticks <= tick`. Find the clip with
`start_ticks <= tick < end_ticks`. If the clip has `"cfr": true`, its
frames are evenly spaced:

    clip_frame = min(floor((tick - start_ticks) / frame_duration_ticks), frame_count - 1)
    frame      = first_frame + clip_frame

`clip_frame` counts frames from the start of the clip file; `frame` counts
them across the whole session, skipping nothing but the gaps. If `cfr` is
false, look the time up in the clip's `frames_file` instead (the last line
with `pts_ticks <= tick`).

You rarely need to do this yourself: every event already carries the
answer.

## The frame before an action

If you pair an action with a picture to learn "what did the person see
when they decided to do this", do not use `frame`. An event stamped on
the very tick a frame starts gets that frame, and that frame may already
show the result of the action. Use `frame_before`: the last frame that
starts strictly before the event. To derive it yourself:

    pts_ticks    = start_ticks + clip_frame * frame_duration_ticks   (cfr clips)
    prev         = clip_frame if pts_ticks < tick else clip_frame - 1
    frame_before = first_frame + prev, or none if prev < 0

For a clip that is not `cfr`, `pts_ticks` is in line `clip_frame` of its
`frames_file`. `frame_before` never crosses into another clip: for an
event on the first tick of a clip it is `null`, because the frame before
it in time is on the other side of a gap or a pause.

Events are stamped to 100 ns and frames to one tick (about 11
microseconds). An event within half a tick of a frame's start is treated
as being exactly on it, so its `frame` is that frame and its
`frame_before` the one before. `frame_before` is therefore always a
frame that had already started; `frame` can be one that started a few
microseconds after the event.

## Events

Each line of `events.jsonl` has:

| Field | Meaning |
| --- | --- |
| `i` | Position of the line in the file, from 0. Actions refer to events by it. |
| `t_hns`, `t_s` | When it happened, on the session clock. |
| `frame` | Session-wide index of the frame on screen at that moment. |
| `frame_before` | Session-wide index of the last frame that started strictly before the event, in the same clip; `null` if there is none. |
| `clip`, `clip_frame` | Which clip file `frame` is in, and its index inside the file. |
| `type` | Input: `mouse_move`, `mouse_button`, `mouse_wheel`, `key`, `focus_change`, `input_logging`. Context: `display_geometry`, `pointer_monitor`, `session_locked`, `session_unlocked`, `input_blind`, `input_restored`, `audio_endpoint`, `video_gap`, `redaction_started`, `redaction_ended`, `input_redacted`. An export made without any redaction can hold other types too (see below). |
| other fields | Exactly as recorded. For input: `x`, `y` (physical pixels on the virtual desktop), `button`, `down`, `delta`, `horizontal`, `vk`, `scan`, `modifiers`, `injected`, `app`, `title`, `pid`, `rect`, `monitor_id`, `enabled`. |

`injected` is present, and true, on a button, wheel or key event that
software produced and no device did (remote control, automation, some
assistive tools).

The context events say what the recorder knew about the circumstances:

- `display_geometry`: which monitor is recorded and how it maps onto
  the video (see Coordinates). At the start, and again when it changes.
- `pointer_monitor`: the pointer entered (`on_captured` true) or left
  the recorded monitor.
- `session_locked`, `session_unlocked`: the workstation was locked.
- `input_blind`, `input_restored`: between the two the recorder
  received no input although there was some, usually because a window
  with administrator rights had the focus.
- `video_gap`: frames were dropped from `start_hns` for `duration_hns`.
- `audio_endpoint`: the sound device behind the audio track changed.
- `redaction_started`, `redaction_ended`: between the two the recorder
  left something out on purpose; `reason` says why and `scope` what
  (see "Redacted while recording"). One with `continued: true` repeats
  a redaction that was already open at that point and does not begin
  another.
- `input_redacted`: how many key presses (`keys`) and mouse button
  presses and wheel steps (`pointer`) were not recorded between
  `start_hns` and `start_hns + duration_hns`.

If nothing was redacted (`redaction.allowlist` in the manifest is
false), event types and fields that this list does not name are passed
through as they were recorded, so that a newer recorder does not need a
newer exporter. Skip the types you do not know. With redaction, only
what is listed here is kept.

`frame`, `frame_before`, `clip` and `clip_frame` are `null` for an event
that falls where there is no video (in a gap, or after the last frame). Events recorded
during a lost segment are not in the export at all. An event that the
recorder wrote into the files of two neighbouring segments is exported
once; `totals.duplicate_events_dropped` in the manifest counts the
copies that were left out.

An `input_logging` event with `"enabled": false` means the person paused
input logging: until the next one with `true`, the absence of events says
nothing about what they did. The same holds between `input_blind` and
`input_restored`, while the workstation is locked, and between
`redaction_started` and `redaction_ended`.

## Coordinates

`x` and `y` are physical pixels on the virtual desktop, which covers
every monitor. The video is one monitor, possibly scaled down and with
black bars. `display` in the manifest (from the first
`display_geometry` event) says how to get from one to the other:

    in the video if  monitor_rect.left <= x < monitor_rect.left + monitor_rect.width
                     (and the same for y with top and height)
    x_video = content_rect.left + min((x - monitor_rect.left) * content_rect.width // monitor_rect.width,
                                      content_rect.width - 1)
    y_video = the same with top and height

Actions already carry the result (`on_screen`, `x_video`, `y_video`).
`display` also says whether the mouse cursor is drawn into the frames
(`cursor_in_video`), the display scaling (`dpi_scale`), the capture
method and the keyboard layout that was active at the start. If
`display.geometry_events` is more than 1 the geometry changed during
the session: `display` is the first state, and each later
`display_geometry` event applies from its time on. If `display` is
`null`, the recording was made without this information and none of it
is known.

## Actions

Each line of `actions.jsonl` is one thing the person did:

| `type` | What it is | Its own fields |
| --- | --- | --- |
| `click`, `right_click`, `middle_click` | A button pressed and released in place. | `x`, `y`, `button` |
| `double_click` | Two left clicks within 500 ms and 4 pixels. | `x`, `y`, `button` |
| `drag` | A button held while the pointer moved more than 4 pixels. | `x`, `y`, `x_end`, `y_end`, `button`, `path` (the pointer samples as `[t_hns, x, y]`), `path_points_recorded` (how many samples there were before any thinning), `path_truncated` (present and true only if the path was cut at 50,000 points) |
| `scroll` | A burst of wheel movement in one direction. | `x`, `y`, `delta` (total), `direction`, `wheel_events` |
| `hotkey` | A key combination. | `keys` such as `["ctrl","shift","k"]`, `vk`, `scan`, `key`, `repeats` (present only if the key was held long enough to auto-repeat: how many times) |
| `key_press` | A single key pressed on its own: a key that types nothing (such as `enter`) with no modifier held, or one lone character key, for which shift may be held (see `modifiers`). | `vk`, `scan`, `key` (a name such as `enter`), `repeats` (as for `hotkey`) |
| `typing` | A run of typed keys. Only how many and for how long, never which. | `count` |
| `type` | Only if the export was made with `--reconstruct-text`: a typing run with its `text`. | `count`, `text` |

Every action also has:

| Field | Meaning |
| --- | --- |
| `a` | Position of the line in the file, from 0. |
| `t_hns`, `t_end_hns` | When it started and ended. |
| `events` | `[first, last]`: the `i` of the raw events it was made from. |
| `frame_before` | The last frame that started strictly before the action began. This is the picture to show a model that should predict the action. |
| `frame_after` | The first frame that starts at least half a second after the action's last event, in the clip that event is in; `null` if that clip ends first, or if the last event has no frame. That clip is `clip` in all but one case: an action that runs across a clip change without a hole (`starts_after: "init_change"`) ends in the next clip. |
| `clip` | The clip the action's first event, and so `frame_before`, is in. |
| `app` | The program that had focus, or `null` if not known. |
| `modifiers` | Modifier keys held when it began, such as `["shift"]`, or `[]` for none. `null` means not known: the export has no key events, or the action began after a hole in the video or in the input (a pause of input logging, `input_blind`, a locked workstation) and before the next key event told which modifiers were down. Before the first key event of a session none is assumed to be held. |
| `injected` | `"none"`, `"some"` or `"all"`: how many of the button, wheel and key events the action was made from were produced by software (`injected` in the events). Pointer movement is not counted, nor are the modifier keys held during a hotkey. Nothing is removed on these grounds; filter on it if you want only what a person did by hand. |
| `on_screen` | Only on clicks, drags and scrolls, and only when known: whether the position `x`, `y` is on the recorded monitor. If false, the action happened on another monitor and the video does not show it. |
| `x_video`, `y_video` | The same position as a pixel of the video frame, when `on_screen` is true and the geometry says how to map it. A drag also has `x_end_video`, `y_end_video` for its release, if that is in the video. `x`, `y` and `path` are always the recorded desktop coordinates. |
| `interrupted` | Present only if the end of the action was not seen. `gap`: the video stopped. `input_paused`: input logging was paused. `input_blind`: the recorder stopped receiving input. `session_locked`: the workstation was locked. `redacted`: the recorder began or ended a redaction. `missing_release`: the same button or key went down again although it had not come up (for a key: more than 2 seconds after its last auto-repeat). `timeout`: cut by a limit, namely held for more than 10 minutes, more than 16 keys held at once, or too many later actions waiting behind this one. `end`: still held when the session ended. |

`frame_before` and `frame_after` are session-wide frame numbers like
`frame`. Subtract the clip's `first_frame` to get the index inside the
clip file.

The exact limits used (double-click time, drag distance and so on) are in
`manifest.json` under `derivation.action_thresholds`. Key names come from
a fixed table based on a US keyboard whatever layout was really in use
(`display.keyboard_layout` in the manifest names the one active at the
start, if it was recorded), so trust `vk` and `scan` over `key` and
`text`. Drag and double-click distances are in desktop pixels, not
video pixels.

## Episodes

`episodes.jsonl` divides the whole recording into consecutive spans. Each
line has a `kind`:

- `active`: the person is working in their main program
  (`derivation.primary_app` in the manifest).
- `away`: they are working in another program.
- `idle`: no mouse or keyboard input for 30 seconds or more (the exact
  value is `derivation.episode_thresholds.idle_gap_hns`).
- `input_paused`: they had switched input logging off.
- `input_blind`: the recorder received no input although there was
  some (between `input_blind` and `input_restored`).
- `locked`: the workstation was locked; the video shows the lock screen
  (or black frames, see below).
- `redacted`: the recorder left something out on purpose; `reason`
  says why (see "Redacted while recording").
- `gap`: no video (see Clips and gaps); `reason` says whether segments
  were lost (`gap`), frames were dropped (`video_gap`) or the recording
  was stopped (`time_discontinuity`).

Nothing is removed from the export on these grounds. In particular an
`idle` span only means that there was no input. The screen may still
have been changing, for example during a render or while the person
watched their edit play back. The export does not look at the pictures
and cannot tell; if it matters, compare the frames of the span.

Each line also gives the span's time range, its `clip` and frame range
(`first_frame` to `last_frame`), how many actions it contains and of
which types, how many of them were made from injected input
(`injected_actions`) or happened off the recorded monitor
(`off_screen_actions`), `actions_per_minute`, the share of time per
program in `app_share`, whether it is cut off by missing video
(`touches_gap`), by a pause of input logging (`touches_input_paused`) or
by input the recorder could not see (`touches_input_blind`), and a
`quality` score from 0 to 1 that is higher for longer, busier,
uninterrupted spans in the main program. The score is a sorting aid,
nothing more. It does not look at injected input: check
`injected_actions` yourself.

## The steps table

`steps.parquet` has one row per action, in the same order as
`actions.jsonl`, for tools that prefer a table
(`pandas.read_parquet("steps.parquet")`). Columns: `episode` (line of
`episodes.jsonl`), `action` (line of `actions.jsonl`), `type`, `params`
(the action's own fields as a JSON string), `t_hns`, `t_end_hns`, `clip`,
`frame_before`, `frame_after`, `app`, `injected` (`none`, `some` or
`all`). It holds nothing that is not also in the two JSON Lines files.

## Keyframes

An export made with `--keyframes` has a `frames/` directory:
`frames/action_NNNNNNNN.png` is the `frame_before` of action `NNNNNNNN`
(its `a`, padded to eight digits), at the size of the video. Only
clicks of every kind, drags and hotkeys get one, and only those that
have a `frame_before`; there is an upper limit (2000 unless changed), so
a long session has pictures for its first actions only.
`frames/index.jsonl` lists what is there: `action`, `file`, `frame`,
`clip`, `clip_frame`, `bytes` and `sha256`.

Each picture is frame `clip_frame` of its clip, picked by counting
frames from the start of the clip file, exactly as the command under
"Loading it" does.

The pictures are a convenience. They are decoded from the clips, hold
nothing the clips do not, and are not listed in `manifest.json`: the
rest of the export is byte for byte the same with or without them.

## Redacted while recording

The recorder leaves some things out while it records, and marks where:

- While the keyboard focus is in a password field (`reason`
  `password_field`), or the recorder cannot tell whether it is
  (`unknown_focus`), key events are missing. Everything else is
  recorded. `scope` is `keys`.
- While a blocked application is in the foreground (`blocked_app`), or
  one that is not on the person's allow list (`not_allowed_app`), or
  the lock screen or a Windows security prompt (`secure_desktop`), or
  a window the recorder could not identify (`unknown_app`), the frames
  are black, the audio is silent, there are no key or mouse events,
  and the focused program and window title read `[redacted]`. `scope`
  is `all`. The clip is not cut: the black frames are counted like any
  others.

Each such stretch is a `redacted` line in `episodes.jsonl` and an entry
of `capture_redaction.listed` in the manifest, which also adds up the
time and the counts. `input_redacted` events say how many key presses
and mouse presses were left out, never which. No action is made from
what was left out; an action that was open when a redaction began is
marked `"interrupted": "redacted"`.

A blocked program is only hidden while it is the focused one. A window
of it that is visible beside or behind the focused window is in the
video.

## Redaction

**Redaction covers the events file only. The video and audio are never
changed.** Whatever was on screen is still in the clips: window titles
in title bars, text as it was typed, file and project names. If those
must not leave the building, the events flags below are not enough.

`manifest.json` records what was removed at export time under `redaction`:

- `keys_removed`: keyboard events (`type` `key`) were dropped.
- `titles_removed`: window titles in events were replaced by empty
  strings.
- `allowlist`: true if either of the two is. Then only the event types
  and fields listed under Events were kept, each with a value of the
  expected kind. Anything else in the recording's event files was
  dropped; `events_dropped_unknown` and `fields_dropped_unknown` say how
  much (normally zero).

Kept in every case: `app` (the program's file name, such as
`Resolve.exe`), `pid`, the position of the focused window, the
`injected` flag, the context events (they hold numbers, flags and
device identifiers, no text anyone typed) and the session's `started_at`
(the date and time the recording began).

Key events hold key codes, not text, but an ordered stream of key codes
can be turned back into what was typed. Treat an export with keys as
sensitive as the video itself.

## Loading it

Python, standard library only. This loads the actions and shows which
frame to look at for the first click, and when that frame is on screen:

```python
import json
m = json.load(open("manifest.json"))
actions = [json.loads(line) for line in open("actions.jsonl")]
a = next(a for a in actions if a["type"] == "click" and a["frame_before"] is not None)
clip = m["clips"][a["clip"]]
k = a["frame_before"] - clip["first_frame"]  # index of the frame inside the clip file
if clip["cfr"]:
    pts = clip["start_ticks"] + k * clip["frame_duration_ticks"]
else:  # uneven frames: line k of the clip's frame table
    pts = json.loads(open(clip["frames_file"]).readlines()[k])["pts_ticks"]
scale = m["clock"]["video_timescale"]  # ticks per second
t = a["t_hns"] / m["clock"]["hns_per_second"]  # seconds on the session clock
print(f"click at ({a['x']}, {a['y']}) at {t:.4f} s in {a['app']}")
print(f"frame before it: frame {k} of {clip['file']}, on screen from {pts / scale:.4f} s")
print(f"that is {(pts - clip['start_ticks']) / scale:.4f} s into the clip file")
```

To save that picture with the `ffmpeg` command, pick the frame by its
index `k` in the clip file (write the number in place of `K`):

    ffmpeg -i video/clip_0000.mp4 -an -vf "select=eq(n\,K)" -frames:v 1 -update 1 frame.png

This decodes the clip from its start and keeps frame `K`, counting from
0. It is exact for every clip, and the test suite runs this very line.

Do not address a frame with ffmpeg's `-ss`. The timestamps in a clip
file are session times, and `-ss` does not take a timestamp: it counts
from the earliest timestamp of any stream in the file. In a clip with
audio that is usually an audio packet, which can lie several hundredths
of a second before the first video frame (and before `start_ticks`), so
an offset computed from the video alone can land on a neighbouring
frame. A decoder library that hands you each frame with its timestamp
has no such problem: there a frame's timestamp is its `pts_ticks`, and
counting frames gives `clip_frame`.

## Checking integrity

`files` in the manifest lists the byte size and SHA-256 of every file
except the manifest itself and the optional `frames/` directory, which
has its own list in `frames/index.jsonl`. The clips are plain fragmented MP4:
`ffprobe -count_frames -show_streams video/clip_0000.mp4` should report
the clip's `frame_count` as `nb_read_frames` of the video stream.
