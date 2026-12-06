# segcap dataset export

`segcap-sim export` turns one recorded session into a directory an AI lab
can train from without knowing anything about segcap's journal, segments
or upload protocol. This document specifies that directory (schema
version 4) and explains why it has this shape. The implementation is
`crates/segcap-core/src/export.rs`; the app can call
`segcap_core::export::export_session` directly.

```
segcap-sim export --data-dir <dir> --session <id> --out <dir>
                  [--include-lost-gaps] [--no-keys] [--no-titles]
                  [--reconstruct-text] [--drag-path-tolerance <px>]
                  [--idle-gap-secs <seconds>]
                  [--contributor-id <id>] [--consent-version <v>]
                  [--content-license <name>]
                  [--keyframes] [--max-keyframes <n>]
```

## Why this shape

The intended use is behaviour cloning and related methods: learn what a
skilled editor does (actions) given what they see (observations). That
needs two streams and a trustworthy alignment between them:

- **Observations** are the screen recording. The export keeps the
  recorder's H.264 stream untouched (no re-encode, so no generation loss
  and no change in what a frame looks like) and only repackages it into
  fewer, longer files.
- **Actions** are the input events: mouse movement, buttons, wheel, key
  codes, and the focused application, together with what the recorder
  says about the circumstances (display geometry, a locked workstation,
  input it could not see, dropped video). They are merged into one
  time-ordered file.
- **Alignment** is the part training code usually gets wrong, so the
  export does it once and writes the answer down: every event carries the
  index of the video frame that was on screen when it happened. A loader
  can build (frame, actions until the next frame) pairs with integer
  arithmetic and never touch a timestamp.

Three further properties follow from the data being used for training:

- **Holes are stated, never papered over.** A model trained across an
  unmarked hole learns a transition that did not happen. Lost video
  splits the recording into separate clips, and the manifest lists every
  gap.
- **The export is verifiable.** Every source segment is checked against
  the checksum the recorder journaled when it sealed the file, and every
  exported file is listed with its own SHA-256.
- **The export is reproducible.** The same session exported twice gives
  byte-identical output, so a dataset can be rebuilt and compared, and a
  hash of the export identifies it.

## Layout

```
<out>/
  manifest.json
  events.jsonl
  actions.jsonl
  episodes.jsonl
  steps.parquet
  segments.jsonl
  DATASET_CARD.md
  README.md
  video/
    clip_0000.mp4
    clip_0001.mp4
    clip_0001.frames.jsonl     only if clip 1 is not constant frame rate
  frames/                      only with --keyframes
    action_00000000.png
    index.jsonl
```

`README.md` is a short plain-language version of this document for whoever
receives the directory (source: `crates/segcap-core/src/export_readme.md`).

## Clips

The recorder writes self-contained 4 second fMP4 segments. A clip is a
maximal run of consecutive segments that play as one continuous video:

```
clip = init section (ftyp + moov) of the first segment
     + every moof + mdat pair of every segment, in order
```

This is a pure remux and almost a byte copy. It is valid because of two
choices the segment writer already made:

- Sample data is addressed relative to its own `moof`
  (`default-base-is-moof`), so a fragment is correct at any file offset.
- Decode times (`tfdt`) are on the session clock, not relative to the
  segment, so consecutive fragments from different segments already line
  up.

The only bytes that differ from the source are the `mfhd` sequence
numbers, renumbered 1..N within each clip as ISO BMFF expects.

**Timestamps stay session absolute.** A clip that starts 80 s into the
session has a first frame with PTS 80 s. The alternative, rebasing every
clip to zero, was rejected: it would mean rewriting the decode time of
every fragment of both tracks, and the audio track's timescale (its sample
rate) cannot represent an arbitrary video start time exactly, so rebasing
would shift audio against video by a fraction of a sample per clip. With
absolute timestamps the file's own clock is the session clock, `t_s` of an
event is directly a PTS, and nothing is rewritten. The cost is that tools
which count from the start of the file need `clip_frame` (or
`t_s - start`), which is why every event carries `clip_frame`.

A new clip starts when:

| `starts_after` | Meaning |
| --- | --- |
| `session_start` | First clip. |
| `gap` | One or more segments before this one are missing from the export. |
| `video_gap` | The next segment does not start on the tick where the previous one ended, and a `video_gap` event of the recorder covers the hole: frames were dropped (the disk could not keep up, or the capture loop was blocked) while the recorder kept running. No segment is missing, so this is not a gap in the sense of `gaps`, and input from the hole is in the events. |
| `time_discontinuity` | The same hole in time without such an event: the recording was stopped and resumed on the same session. No segment is missing here either. |
| `init_change` | The init section changed (resolution or encoder parameters), so the fragments cannot share one `moov`. The clips touch: there is no hole between them. |

**A clip never contains a hole in time.** Two segments are joined only
if the second starts on the very tick the first ends. That is checked
on the frame times in the files, before anything else about the two
segments, so it holds whether or not the recorder declared the hole and
whatever the journal says. It is what keeps `clip_frame` and the frame
formulas honest: inside a clip, frame times never skip. (A segment that
both follows a hole and changes the init section starts its clip after
the hole, `video_gap` or `time_discontinuity`; `init_change` always
means clips that touch.)

The recorder ends a segment at a hole in the video of more than two
seconds, so such a hole always lies between two segments and becomes a
clip boundary here. A shorter one stays inside its segment: the last
frame before it is shown for that long (up to two seconds), the clip is
then not constant frame rate and gets a frame table, and events from the
hole map to that held frame, which is what the clip shows at that time.
The `video_gap` event is in `events.jsonl` either way, stamped where the
video resumes, with `start_hns`, `duration_hns` and `dropped_frames`.

Joined clips were chosen over "one file per segment plus an ordered list"
because a decoder then sees one stream with one set of parameters: no
per-segment open cost, no decoder restarts every 4 seconds, and frame
indices that mean something inside a file.

Clips have no `sidx` or `mfra` index. ffmpeg and ffprobe decode them
without one.

**Address frames by index, not by `ffmpeg -ss`.** A frame's timestamp in
the file is its session time, but ffmpeg's `-ss` does not take a
timestamp: it counts from the file's start time, which is the earliest
timestamp of *any* stream. In a clip with audio that is normally an
audio packet, and audio can begin tens of milliseconds before the first
video frame of a clip. An
offset computed from the video timeline alone is then off by that
lead, and once the lead exceeds half a frame the seek lands on a
neighbouring frame. Counting decoded frames has no such dependency:
`clip_frame` is the index of the frame in the video stream of the clip
file, and the command under "Reading an export" selects by it. The test
suite checks that command, and the keyframes, against a front-to-back
decode of clips whose audio starts 24 to 66 ms before the video, with
and without a lost segment.

## The clock

Everything is on one clock, the session clock, which starts at zero at
session start.

- Events and manifest times are in **HNS**: 100 ns units, 10,000,000 per
  second. This is the recorder's native unit. `t_s` is the same value in
  seconds, written as an exact decimal with seven digits.
- Video frame times are in **ticks** of the video timescale, 90,000 per
  second.
- `tick = round_half_away(t_hns * 9 / 1000)`: the exact quotient rounded
  to the nearest integer, a half rounding away from zero (for the
  non-negative times of a session, `(t_hns * 9 + 500) // 1000` in integer
  arithmetic). This is the same rounding the muxer applied to each
  frame's time, so an event stamped with exactly a frame's capture time
  maps to that frame and not its neighbour.

`session.started_at` is the wall clock at session start. It is for
display and bookkeeping; nothing is synchronized with it.

### From time to frame

Every frame has a start time `pts_ticks`. An event's `frame` is **the last
frame with `pts_ticks <= tick`**, where `tick` is the event's time
converted as above: the frame that is on screen at that moment.

1. Find the clip with `start_ticks <= tick < end_ticks`. If there is
   none, there is no frame (the time is in a gap, in a hole in the
   video, in a pause of the recording, or past the end).
2. If the clip has `cfr: true`:
   `clip_frame = min(floor((tick - start_ticks) / frame_duration_ticks), frame_count - 1)`.
   The `min` matters only for the last frame, which may be shown for
   longer than `frame_duration_ticks`. Otherwise `clip_frame` is the
   index of the last line of the clip's `frames_file` with
   `pts_ticks <= tick`.
3. `frame = first_frame + clip_frame`.

`frame` numbers the frames of the whole export consecutively across
clips; `clip_frame` is the frame's position in its clip file.

### The frame before an action

`frame` is the right answer to "what was on screen when this happened".
It is the wrong observation to pair with an action when the action is
stamped on the frame's own tick: that frame may already show the action's
effect (a button drawn pressed, a menu open). For that, every event also
carries `frame_before`, **the last frame that starts strictly before the
event**, never taken from another clip:

```
pts_ticks    = start_ticks + clip_frame * frame_duration_ticks     (cfr)
             = pts_ticks of line clip_frame of frames_file         (otherwise)
prev         = clip_frame       if pts_ticks < tick
             = clip_frame - 1   otherwise
frame_before = first_frame + prev, or null if prev < 0
```

`frame_before` is `null` when `frame` is `null`, and for an event on the
first tick of a clip: the frame that precedes it in time belongs to
another clip, on the far side of a gap or a pause, and is not what the
action was performed on. A consumer that wants it anyway can find it as
`first_frame - 1`.

**Rounding caveat.** Event times have 100 ns resolution and frame times
one tick (about 11.1 microseconds), so the comparison above is made
after rounding the event to the nearest tick. An event within half a
tick (about 5.6 microseconds) of a frame's start, on either side, lands
on that frame's tick: its `frame` is that frame and its `frame_before`
is the previous one. `frame_before` therefore never names a frame that
started after the event, but `frame` can name one that started up to
half a tick after it. Frame times were themselves rounded to ticks by
the muxer, by the same rule. None of this matters at capture frame
rates; it is stated so that nobody has to guess at the boundary.

### Constant frame rate is checked, not assumed

`cfr` is decided from the sample durations in the files: a clip is CFR
only if every frame starts exactly the same number of ticks after the
previous one. That number is `frame_duration_ticks` (3000 for 30 fps).
The recorder is designed to produce this (it repeats frames when the
screen is static), and when it holds a loader needs only three numbers per
clip: `start_ticks`, `frame_duration_ticks`, `frame_count`.

When it does not hold, the clip gets `video/clip_NNNN.frames.jsonl` with
one line per frame:

```json
{"clip":0,"clip_frame":1,"frame":1,"pts_ticks":3450,"duration_ticks":2550,"t_hns":383333,"t_s":0.0383333}
```

A frame rate that does not divide 90,000 (for example 7 fps) produces
frame intervals that differ by one tick, so such a clip is reported as
not CFR and gets a table. That is deliberate: `cfr: true` means the
formula is exact, never approximately right.

## Events

`events.jsonl` holds one JSON object per line, sorted by `t_hns` (events
with equal times keep their recorded order):

```json
{"i":0,"t_hns":1000000,"t_s":0.1000000,"frame":3,"frame_before":2,"clip":0,"clip_frame":3,"type":"mouse_move","x":21,"y":540}
{"i":1,"t_hns":1334333,"t_s":0.1334333,"frame":4,"frame_before":4,"clip":0,"clip_frame":4,"type":"key","down":true,"modifiers":{"alt":false,"ctrl":false,"shift":true,"win":false},"scan":30,"vk":65}
```

`i` is the line's position in the file, from 0. It is stable for a given
export and is how `actions.jsonl` points back at the raw events.

The export reads the events files of the segments and nothing else.
Input events that the recorder kept as `trailing_input_events` session
events are therefore not in it: those are the events still waiting when
a session ended with no segment open (it ended between a hole in the
video and the next keyframe; see docs/api.md). They lie at or after the
end of the session's last segment, where the export has no frame for
them, and are usually a handful, the `video_gap` declaration among them.
A session that ends this way has no `video_gap` event for its final
hole in `events.jsonl`.

The first seven fields are added by the export and always come first, then
`type`, then the event's own fields exactly as recorded (see
`InputEventKind` in `crates/segcap-core/src/model.rs` and the table in
`docs/api.md`), in key order.

**Unknown event types pass through.** When nothing is redacted, event
types and fields the exporter does not know are written exactly as they
were recorded (only the key order is made canonical), so a newer
recorder does not need a newer exporter. They take no part in actions
or episodes. With a redaction flag only known types and fields are kept,
and what is dropped is counted (see Redaction).

The types the exporter knows fall in two groups:

| `type` | What the exporter does with it beyond copying it |
| --- | --- |
| `mouse_move`, `mouse_button`, `mouse_wheel`, `key` | Input. Reduced to actions; activity for the episodes. `mouse_button`, `mouse_wheel` and `key` carry `"injected": true` when the input was synthesised by software and not by a device (absent otherwise); see "Injected input". |
| `focus_change` | Names the focused application for actions and episodes. `rect` (the window in virtual-desktop pixels) and `monitor_id` are copied when present. |
| `input_logging` | A pause of input logging the person chose: interrupts open actions, starts and ends an `input_paused` episode. |
| `display_geometry` | The recorded monitor and how it maps onto the video. The first one fills `display` in the manifest; each one, from its time on, maps pointer positions of actions to video pixels. See "Display geometry and coordinates". |
| `pointer_monitor` | The pointer entered or left the recorded monitor. Says whether an action is on screen when no geometry does. |
| `session_locked`, `session_unlocked` | The workstation was locked. Interrupts open actions; the stretch between them is a `locked` episode. |
| `input_blind`, `input_restored` | The recorder's hooks received no input although the system reported some (typically an elevated window had the focus). Interrupts open actions; the stretch between them is an `input_blind` episode. |
| `video_gap` | Frames were dropped. Labels the clip boundary it explains (see Clips); otherwise only copied. |
| `redaction_started`, `redaction_ended` | The recorder left something out on purpose between the two (a password field, a blocked application, the secure desktop). Interrupts open actions; the stretch between them is a `redacted` episode and is listed in `capture_redaction` in the manifest. See "Redacted while recording". |
| `input_redacted` | A count of the key presses (`keys`) and of the mouse button presses and wheel steps (`pointer`) that were not recorded between `start_hns` and `start_hns + duration_hns`. Summed in `capture_redaction`; never reduced to an action. |
| `audio_endpoint` | The audio device behind the audio track changed state. Only copied. |

**Event times are bounded.** `t_hns` must lie within 2^53 HNS of the
session start on either side (about 28 years; also the integers a JSON
reader that stores numbers as doubles keeps exact). A sidecar with a
time outside that range is `malformed_events`, like one with a line that
does not parse. The bounds relative to the segment are under "How events
are merged".

**An event is exported once.** The recorder writes each event to one
sidecar. If the sidecar of a segment repeats an event that an earlier
segment's sidecar already brought and that has not been written out yet
(which covers the two segments around every boundary), with the same
`t_hns`, the same `type` and the same fields, the copy is left out and
counted in `totals.duplicate_events_dropped`. Left in, a repeated
press and release would become a second click that never happened.
Events repeated inside one sidecar are kept: that is what was recorded.

`frame`, `frame_before`, `clip` and `clip_frame` are `null` when no frame
is on screen at that time in the export. Events from a segment that is not exported are
not exported either: their sidecar may be torn, and half a segment's
actions with none of its video is worse than a clean hole.

`input_logging` events mark where the user paused or resumed input
logging. Between `enabled: false` and the next `enabled: true`, silence
in the event stream does not mean the user did nothing.

## Actions

`events.jsonl` is the record: every button transition, every key code,
every pointer sample. Models that operate a computer are not trained on
that. They are trained on a small vocabulary of actions ("click here",
"drag from here along this path", "press ctrl+shift+k"), each paired with
what the screen looked like just before it. `actions.jsonl` is that
reduction, done once, with every rule written down here and every
threshold recorded in the manifest. The raw events stay untouched; an
action names the events it was made from, so anything the reduction got
wrong for your purpose can be redone from the source.

```json
{"a":0,"type":"click","t_hns":10000000,"t_end_hns":10800000,"events":[1,2],"clip":0,"frame_before":29,"frame_after":48,"app":"Resolve.exe","modifiers":[],"injected":"none","x":100,"y":100,"button":"left","on_screen":true,"x_video":75,"y_video":75}
{"a":4,"type":"drag","t_hns":38000000,"t_end_hns":43000000,"events":[21,25],"clip":0,"frame_before":113,"frame_after":144,"app":"Resolve.exe","modifiers":["shift"],"injected":"none","x":300,"y":300,"button":"left","x_end":500,"y_end":300,"path":[[38000000,300,300],[39000000,350,300],[43000000,500,300]],"path_points_recorded":3}
```

Fields of every action, in this order:

| Field | Meaning |
| --- | --- |
| `a` | Position in the file, from 0. |
| `type` | One of the ten types below. |
| `t_hns`, `t_end_hns` | Time of the action's first and last raw event. |
| `events` | `[first, last]`: the `i` of those two events. Events of other actions, and pointer movement, may lie between them. |
| `clip` | Clip of the first event, `null` if it has no frame. |
| `frame_before` | The **pre-action frame**: `frame_before` of the first event, that is the last frame that starts strictly before the action begins. `null` if the clip has no earlier frame. |
| `frame_after` | The **post-action frame**: the first frame that starts at least 500 ms (`post_action_settle_hns`) after the last event, in that event's clip. `null` if that clip ends first or the last event has no frame. The last event's clip is `clip` except for an action that runs across a clip change without a hole (`init_change`); `frame_after` is a session-wide index either way. |
| `app` | Focused application when the action began, from the last `focus_change`. `null` when unknown: before the first one, and after a hole in the video until the next one. |
| `modifiers` | Modifiers held when the action began, in the order `ctrl`, `shift`, `alt`, `win`; `[]` for none. `null` when not known: key events were removed (`--no-keys`), or the action began after a hole in the video or in the input (a pause of input logging, blind hooks, a locked workstation) and before the next key event. See "Interrupted actions". |
| `injected` | `"none"`, `"some"` or `"all"`: how many of the action's button, wheel and key events the recorder flagged as injected. See "Injected input". |
| `interrupted` | Only present when the action has no proper end. See below. |

Then the fields of its type. Actions with a pointer position (the
clicks, `drag` and `scroll`) can also have `on_screen`, `x_video`,
`y_video` and, for a drag, `x_end_video`, `y_end_video`; see "Display
geometry and coordinates".

| `type` | Made from | Fields |
| --- | --- | --- |
| `click` | Left (or `x1`, `x2`) button down and up without leaving the drag threshold. | `x`, `y` (where it went down), `button` |
| `double_click` | Two left clicks, the second pressed within 500 ms of the first press and within 4 px of it on each axis. | `x`, `y` of the first, `button` |
| `right_click`, `middle_click` | As `click`, other buttons. | `x`, `y`, `button` |
| `drag` | Button down, pointer further than 4 px from the press on either axis at any point, button up. | `x`, `y`, `button`, `x_end`, `y_end`, `path`, `path_points_recorded`, `path_truncated` |
| `scroll` | Wheel events on one axis in one direction, each within 300 ms of the one before, under the same modifiers. | `x`, `y` (of the first), `delta` (sum), `direction`, `wheel_events` |
| `hotkey` | A key pressed while `ctrl`, `alt` or `win` is held; a key that types nothing pressed while `shift` is held; or a modifier pressed and released alone. | `keys`, `vk`, `scan`, `key`, `repeats` |
| `key_press` | One key pressed on its own. Either a key that types nothing (`enter`, `delete`, `f5`, an arrow) with no modifier held, or a single character key that did not become part of a typing run; for a character key `shift` may be held (it selects the character, and is listed in `modifiers`), `ctrl`, `alt` and `win` may not (that is a `hotkey`). | `vk`, `scan`, `key`, `repeats` |
| `typing` | Two or more character keys, each within 1.5 s of the one before. | `count` |
| `type` | The same, only with `--reconstruct-text`. | `count`, `text` |

Details that matter:

- **Why `frame_before` and not `frame`.** Published computer-use
  pipelines pair an action with the last frame before the action begins.
  The frame that is on screen at the instant of a click can already show
  the button pressed or the menu open, and a model trained on it learns
  to predict an action from its own result. `frame_before` is strictly
  earlier (see "The frame before an action").
- **`frame_after` is a convenience, not a guarantee.** It is the first
  frame half a second after the action, which is long enough for most
  interface feedback and far too short for a render. The next action may
  already have started by then. For "the state the next action was
  decided on", use the next action's `frame_before`.
- **Drags keep their path.** In an editor a drag is a trim, a scrub or a
  move, and where the pointer went in between, and how fast, is the
  signal. `path` is every pointer sample from press to release as
  `[t_hns, x, y]` (the recorder samples the pointer once per video
  frame). `--drag-path-tolerance <px>` thins it with the
  Ramer-Douglas-Peucker rule, in integer arithmetic: a point is dropped
  if it lies within that many pixels of the straight line between the
  kept points around it. Kept points keep their own times. The default,
  0, drops nothing. `path_points_recorded` is the count before thinning.
  A path longer than 50,000 points is cut there and marked
  `"path_truncated": true`; `x_end`, `y_end` are still the true release.
- **Key names** (`key`, and the last element of `keys`) are a fixed
  mapping from the virtual-key code: `enter`, `escape`, `f5`, `left`,
  `numpad3`, the US-layout legend for keys that have one (`a`, `7`, `/`),
  `vk_0xNN` for anything else. `vk` and `scan` are always there too.
  `keys` lists modifiers first, in the order `ctrl`, `shift`, `alt`,
  `win`, whatever order they were pressed or released in.
- **A hotkey lasts from the key going down to the key coming up.** The
  modifiers may be released before or after it. Auto-repeat while the
  key is held is counted in `repeats` (absent when there was none), not
  emitted again. A key-down for a key that is already down counts as an
  auto-repeat only within 2 s (`key_repeat_max_gap_hns`) of the previous
  down of that key: keyboards repeat every few tens of milliseconds
  after an initial delay of at most a second. After a longer silence the
  release must have been lost, so the earlier press is closed where it
  was last seen, marked `missing_release`, and the new down starts a new
  action. Without that rule one lost release would stretch a key press
  until the next use of the same key, minutes later.
- **Typing has no characters by default.** A `typing` action says that
  `count` keys were typed between `t_hns` and `t_end_hns`, and nothing
  else. With `--reconstruct-text` the run becomes a `type` action whose
  `text` is read off a US layout (shift applied, backspace removing the
  last character, caps lock ignored). That flag is off by default
  because it turns a key stream that takes effort to read into plain,
  searchable text, passwords included. Note that `key_press` still
  names single keys, and that the raw key codes are in `events.jsonl`
  either way unless `--no-keys` is given.
- **A single letter is a `key_press`, a quick pair is `typing`.** Editors
  use bare letters as commands (J, K, L for transport). The reducer
  cannot tell `j` `j` `l` tapped quickly from text being typed; it calls
  two or more character keys within 1.5 s typing. Use the raw events and
  the focused application if you need to tell them apart.
- **Pointer movement on its own is not an action.** Hover is in the raw
  events.
- **`--no-keys` removes every key-derived action** (`hotkey`,
  `key_press`, `typing`, `type`), because the key events they would be
  made from are gone, and `modifiers` becomes `null` everywhere.
  `--no-titles` changes nothing here: actions carry the application name
  and never a window title.

### Interrupted actions

An action whose end was not observed is still written, with what was
seen of it, and marked:

| `interrupted` | Meaning |
| --- | --- |
| `gap` | The video stopped (a lost segment, dropped frames, or the recording was stopped) while the button or key was down. |
| `input_paused` | Input logging was paused or resumed while it was down. |
| `input_blind` | The recorder's hooks stopped receiving input, or started again, while it was down (`input_blind`, `input_restored`). |
| `session_locked` | The workstation was locked or unlocked while it was down. Win+L itself ends this way: the lock screen takes the releases. |
| `redacted` | The recorder began or ended a redaction while it was down (`redaction_started`, `redaction_ended`). The action is cut there because what was typed or clicked in between is not recorded. The release itself is still in `events.jsonl`: the recorder writes the release of every press it recorded, also inside a redaction. |
| `missing_release` | The same button went down again without a release in between, or the same key did more than 2 s after its last down (too late to be an auto-repeat). |
| `timeout` | Cut by a limit of the reducer: still down after 10 minutes (`max_action_hold_hns`); a 17th non-modifier key went down while 16 were held (`max_keys_down`), which cuts the one held longest; or more finished actions were waiting behind this one than are kept (`max_held_actions`, `max_held_path_points`, see below). |
| `end` | Still down at the end of the session. |

A press that is interrupted is a `drag` if the pointer had already left
the drag threshold and a click otherwise; its `t_end_hns` is the last
sample seen. Releases that arrive after the interruption belong to
nothing and are ignored.

After a hole in the video, modifier state and focused application are
reset to unknown, because both can change while nothing is recorded; a
pause of input logging, blind hooks and a locked workstation do the same
to the modifier state. `app` is `null` until the next `focus_change`,
and `modifiers` is `null` until the next key event of any kind, each of
which reports all four modifiers. One hole is different: across a
`video_gap` clip boundary the recorder kept running and its events are
all there, so the focused application (and the display geometry) stay
known; actions that were open are still cut there, since they have no
frames to end on, and with them the modifier state. A click, drag or scroll in between is written with
`modifiers: null`: the export does not claim to know that no modifier
was held. The one place where the reducer assumes instead
of knowing is the very start of a session: before the first key event,
`modifiers` is `[]`. A session can start with a key held, but calling
every action before the first key event unknown would cost far more
than that rare case is worth.

### Thresholds

All of them are constants in `crates/segcap-core/src/actions.rs` and are
written to `derivation.action_thresholds` in the manifest:

| Manifest field | Value | Meaning |
| --- | --- | --- |
| `double_click_interval_hns` | 5,000,000 (500 ms) | Longest time from the first press to the second for a double click. The Windows default. |
| `double_click_distance_px` | 4 | Furthest the second press may be from the first, per axis. |
| `drag_min_distance_px` | 4 | A press becomes a drag when the pointer is further than this from the press point, per axis. |
| `drag_path_tolerance_px` | 0 | From `--drag-path-tolerance`. |
| `scroll_coalesce_gap_hns` | 3,000,000 (300 ms) | Longest pause inside one scroll. |
| `typing_max_gap_hns` | 15,000,000 (1.5 s) | Longest pause inside one typing run. |
| `post_action_settle_hns` | 5,000,000 (500 ms) | From the action's last event to `frame_after`. |
| `max_action_hold_hns` | 6,000,000,000 (10 min) | A button, key, scroll or typing run open longer is cut. |
| `max_drag_path_points` | 50,000 | Points kept per drag. |
| `key_repeat_max_gap_hns` | 20,000,000 (2 s) | Longest silence between two downs of a held key that still counts as auto-repeat. |
| `max_keys_down` | 16 | Non-modifier keys tracked as held at once. |
| `max_held_actions` | 4,096 | Finished actions that may wait behind one still open. |
| `max_held_path_points` | 200,000 | Drag path points those waiting actions may hold between them. |

Distances are in the pixels of the raw events (virtual-desktop physical
pixels, not video pixels) and are not scaled for display density.

### Injected input

Windows marks input that software synthesised (`SendInput`, remote
control, automation, some assistive tools), and the recorder copies
that mark onto `mouse_button`, `mouse_wheel` and `key` events as
`"injected": true`. For a dataset of what a person did this is a
quality and fraud signal, so the export carries it everywhere and
filters on it nowhere:

- **Events** keep the field, also under redaction (it says how an event
  was produced, not what was typed).
- **Actions** have `injected`, always present, one of three words. The
  rule: count the button, wheel and key events the action was made
  from; `"none"` if none of them is flagged, `"all"` if every one is,
  `"some"` otherwise. What counts as made from: both presses and both
  releases of a click or double click (only the press if it was
  interrupted), the press and release of a drag, every wheel event of a
  scroll, the down, auto-repeats and up of the key of a `hotkey` or
  `key_press` (for a modifier tapped alone, its own down and up), and
  every key down and key up of a typing run. Not counted: pointer
  movement, which carries no flag (so a drag is judged by its press and
  release, not its path), and the modifier keys held during a hotkey.
- **Steps** have the same value as the `injected` column.
- **Episodes** have `injected_actions`: how many of their actions are
  `"some"` or `"all"`.

The quality score does not look at any of this; see "Quality score".
Recordings made before the recorder wrote the flag have no injected
events, which is indistinguishable here from none having been injected.

### Display geometry and coordinates

`x` and `y` of events and actions are what the input hook reported:
physical pixels on the virtual desktop, which spans every monitor. The
video shows one monitor, possibly scaled and letterboxed. A
`display_geometry` event says how the two relate: `monitor_rect` is the
recorded monitor on the virtual desktop, `content_rect` is where its
image sits inside the video frame of `output_width` x `output_height`.
The recorder writes one at session start and another whenever anything
in it changes.

```
on the recorded monitor  <=>  monitor_rect.left <= x < monitor_rect.left + monitor_rect.width
                              (and the same for y with top and height)
x_video = content_rect.left
          + min(floor((x - monitor_rect.left) * content_rect.width / monitor_rect.width),
                content_rect.width - 1)
y_video = the same with top and height
```

This is `DisplayGeometry::map_point` in `crates/segcap-core/src/model.rs`,
and it is what the action reducer applies, with the latest
`display_geometry` at or before the action:

| Field | On | Meaning |
| --- | --- | --- |
| `on_screen` | clicks, `drag`, `scroll` | Whether `x`, `y` is on the recorded monitor and so in the video. From the geometry in force; without one, from the last `pointer_monitor` event. Absent when neither says. For a double click it is that of the first click. |
| `x_video`, `y_video` | the same | `x`, `y` as a pixel of the video frame. Present when `on_screen` is true and the geometry has a `content_rect`. |
| `x_end_video`, `y_end_video` | `drag` | The same for `x_end`, `y_end`, under the geometry in force at the release. Absent if the drag ended off the monitor. |

The raw `x`, `y`, `x_end`, `y_end` and `path` are always there and are
never changed. `path` is not mapped; apply the formula with the
geometry from the manifest (or, if `display.geometry_events` is more
than 1, with the `display_geometry` events).

An action with `on_screen: false` happened on a monitor that is not in
the video: its `frame_before` shows the recorded monitor at that time,
not what was clicked. Episodes count such actions in
`off_screen_actions`.

What is known is not carried across a hole in which it could have
changed unseen: after a clip boundary of kind `gap` or
`time_discontinuity` the geometry and the pointer's monitor are unknown
until the next `display_geometry` or `pointer_monitor`, and
after a pause of input logging, blind hooks or a lock the pointer's
monitor is. Across a `video_gap` boundary both stay known.

`display` in the manifest is the first `display_geometry` of the
export, for readers who want the facts without parsing events: the
rectangles above, `native_width`/`native_height`, `dpi_scale`,
`rotation_degrees`, `refresh_hz`, `hdr_active`, `capture_method`,
`cursor_in_video` (whether the pointer is drawn into the frames),
`keyboard_layout` (the input locale when the event was written, eight
hex digits, layout in the high half and language in the low half; a
snapshot, since the layout can be switched at any time),
`utc_offset_minutes`, the mapping rule as a sentence, `source_event`
(the `i` of the event) and `geometry_events` (how many there are; more
than one means the geometry changed and the manifest holds only the
first state). `display` is `null` for a session recorded without the
event; then none of this is known, as before.

The reduction is deterministic and streaming: actions are written in the
order of their first event, so a finished action waits until every
action that started before it is finished too. What waits is bounded
three ways. In time: nothing stays open longer than
`max_action_hold_hns`. In number: at most `max_held_actions` finished
actions wait, with at most `max_held_path_points` drag path points
between them; when either is exceeded, the oldest open action is cut
where it was last seen and marked `timeout`, and what waited behind it
is written. In size: a drag keeps at most `max_drag_path_points`
points. A person holding one key while working does not come near the
second limit (4,096 actions inside ten minutes is seven a second,
sustained); it exists so that a sidecar written to exhaust memory
cannot.

## Episodes

A recorded session is hours long and is not one task. `episodes.jsonl`
cuts it where the work stops: every line is one span of the session, and
the spans together cover the video timeline from the start of the first
clip to the end of the last, without overlap and without holes.

**Nothing is deleted.** A span that is not work is still a line, with a
`kind` that says what it is. Whoever builds a training set decides what
to keep.

| `kind` | Meaning |
| --- | --- |
| `active` | Input is arriving and the primary application has focus (or focus is unknown). |
| `away` | Input is arriving and another application has focus. |
| `idle` | No input for at least the idle threshold (`--idle-gap-secs`, default 30 s). |
| `input_paused` | The user had paused input logging. What they did is not recorded. |
| `input_blind` | The recorder's hooks received no input although the system reported some, between `input_blind` and `input_restored`: typically a window of an elevated process had the focus. What the person did is not recorded. |
| `locked` | The workstation was locked, between `session_locked` and `session_unlocked`. The video shows the lock screen, or black frames when the recorder redacts the secure desktop (it then also has `redaction_started` events with the reason `secure_desktop`). |
| `redacted` | The recorder left something out on purpose, between `redaction_started` and `redaction_ended`. `reason` says why. See "Redacted while recording". |
| `gap` | No video: between two clips, because segments were lost (`reason: "gap"`), frames were dropped (`reason: "video_gap"`) or the recording was stopped and resumed (`reason: "time_discontinuity"`). |

**What `idle` cannot tell you.** An idle span is a stretch without
input. Without looking at pixels the exporter cannot distinguish "the
person left the desk" from "the person is watching a render finish" or
"reviewing playback", and in an editor the last two are real work whose
video may be exactly what you want. That is why idle spans are labelled
and kept, not dropped. To tell them apart, look at whether the frames
of the span change.

A new span starts at:

- **An idle stretch.** When no input event (pointer movement, button,
  wheel, key) arrives for the idle threshold, the span that was running
  ends at the last input and an `idle` span runs from there to the next
  input. A switch between the primary application and another one also
  counts as activity here.
- **Focus leaving and returning.** The *primary application* is the one
  that had focus for the most time while video was running
  (`derivation.primary_app`; ties go to the first by name). A
  `focus_change` to any other application starts an `away` span; the
  change back starts an `active` one. Changes among other applications,
  and title changes, do not split.
- **A pause of input logging**, at `input_logging` with
  `"enabled": false`, and its end.
- **Blind hooks, a locked workstation and a redaction**, at the events
  named above, and their ends. When several of these states hold at
  once, the span is named after one of them and is not cut where
  another begins or ends inside it: `locked` before `redacted` before
  `input_paused` before `input_blind`. A redaction whose reason changes
  starts a new `redacted` span.
  In all four kinds, input that arrives anyway is not activity and
  there is no idle time: nothing can be said about either. A state that
  was on when segments went missing or the recording was stopped is not
  assumed to hold afterwards (the event that ended it may be among what
  is missing); across a `video_gap` it is.
- **A clip boundary.** An episode never spans two clips, so its frames
  are one contiguous range of one file.

```json
{"episode":0,"kind":"active","t_start_hns":0,"t_end_hns":20800000,"duration_hns":20800000,"clip":0,"first_frame":0,"last_frame":62,"actions":3,"actions_by_type":{"click":3},"injected_actions":0,"off_screen_actions":0,"actions_per_minute":86.5385,"app_share":{"(unknown)":0.0962,"Resolve.exe":0.9038},"touches_gap":false,"touches_input_paused":false,"touches_input_blind":false,"quality":0.204}
```

| Field | Meaning |
| --- | --- |
| `episode` | Position in the file, from 0. |
| `t_start_hns`, `t_end_hns`, `duration_hns` | The span. Each span starts where the previous one ends. |
| `clip` | The clip it lies in; `null` for a `gap`. |
| `reason` | Only on a `gap` (why there is no video, see the table above) and on a `redacted` span (the reason of the redaction: `password_field`, `blocked_app`, `not_allowed_app`, `secure_desktop`, `unknown_app`, `unknown_focus` or `other`). |
| `first_frame`, `last_frame` | Session-wide frame indices: the frame on screen when the span starts, and the last frame that starts before it ends. Subtract the clip's `first_frame` for indices in the clip file. Two neighbouring spans share a frame when the cut falls inside it. `null` for a `gap`. |
| `actions`, `actions_by_type` | Actions of `actions.jsonl` whose first event lies in the span. |
| `injected_actions` | Of those, the ones whose `injected` is `"some"` or `"all"`. |
| `off_screen_actions` | Of those, the ones with `on_screen: false`. |
| `actions_per_minute` | `actions` divided by the duration in minutes; 0 for a span of no duration. |
| `app_share` | Share of the span's time per focused application (names cut to 128 characters, at most 16, the rest under `(other)`; `(unknown)` while focus has not been reported, which includes the time after a hole in the video until the next `focus_change`). Empty for a `gap`. |
| `touches_gap` | The span begins right after lost video or ends right before it. Whatever was being done there is cut off. |
| `touches_input_paused` | The span begins where input logging resumed or ends where it was paused. |
| `touches_input_blind` | The span begins where the hooks received input again or ends where they stopped receiving it. |
| `quality` | See below. |

A span can have no duration: a single click in the middle of idle time is
an `active` span that starts and ends at the click. Events stamped
before the first frame or after the last one are counted with the first
and the last span. An event stamped in a hole between two clips belongs
to that hole, also when clips without a single event lie between it and
the event before: an action that starts there is counted in that `gap`
span, and a `focus_change` there is what the next clip starts with.

### Quality score

`quality` is a number from 0 to 1 that puts the episodes most likely to
be useful first. It is deliberately simple, it is built only from the
fields above, and it is not a judgement of the work. It is 0 for `idle`,
`input_paused`, `input_blind`, `locked`, `redacted` and `gap`. For
`active` and `away`:

```
length       = min(1, duration / 10 s)
focus        = share of time in the primary application
               + half the share of time with unknown focus
activity     = min(1, actions_per_minute / 6)
completeness = 1 - 0.5 * touches_gap - 0.5 * touches_input_paused
quality      = length * (0.4 * focus + 0.3 * activity + 0.3 * completeness)
```

So an episode of ten seconds or more, in the primary application, with
an action at least every ten seconds and no cut-off end scores 1; an
`away` episode scores at most 0.6; a span shorter than ten seconds
scales down in proportion. The constants are in
`crates/segcap-core/src/episodes.rs` and in the manifest under
`derivation.episode_thresholds`. Shares and scores are rounded to four
decimals.

The formula is the one of schema version 3. `injected_actions`,
`off_screen_actions` and `touches_input_blind` are reported beside the
score and are not part of it: an episode made entirely of injected
input scores like the same episode made by hand. Whoever sorts by
`quality` to pick training data should filter on those fields first
(for example `injected_actions == 0`).

## The steps table

`steps.parquet` is the same actions again as a table: one row per
action, in the order of `actions.jsonl`, with the episode each one
belongs to. It exists so that a training pipeline can get to work in a
few lines without parsing anything:

```python
import pandas as pd
steps = pd.read_parquet("steps.parquet")
clicks = steps[(steps.type == "click") & steps.frame_before.notna()]
```

| Column | Parquet type | Meaning |
| --- | --- | --- |
| `episode` | INT64 | Line of `episodes.jsonl` the action starts in. |
| `action` | INT64 | Line of `actions.jsonl` (`a`). |
| `type` | UTF8 string | The action type. |
| `params` | UTF8 string | A JSON object with the action's own fields (`x`, `y`, `path`, `keys`, `on_screen`, `x_video`, ...), plus `modifiers` and, if present, `interrupted`. Keys are sorted. |
| `t_hns`, `t_end_hns` | INT64 | Start and end on the session clock. |
| `clip` | INT32, nullable | Clip of `frame_before`. |
| `frame_before` | INT64, nullable | The pre-action frame, session-wide index. |
| `frame_after` | INT64, nullable | The post-action frame. |
| `app` | UTF8 string, nullable | Focused application. |
| `injected` | UTF8 string | `none`, `some` or `all`, as in the action. |

The schema in Parquet's own notation is in the manifest
(`derivation.steps_schema`). `params` is JSON in a string column, not a
nested type, because its shape differs per action type and every reader
can parse a string. Everything in the table is also in `actions.jsonl`
and `episodes.jsonl`; a consumer that cannot read Parquet loses nothing.

The file is written without compression and without Arrow, by the
`parquet` crate's column writers, in row groups of at most 50,000 rows.
Its `created_by` is a fixed string, so like the rest of the export the
bytes depend only on the input and on the version of the exporter.

## Gaps

A gap is a run of consecutive segments that are not in the export:

```json
{"first_segment":1,"last_segment":1,"start_hns":40000000,"duration_hns":40000000,
 "segments":[{"index":1,"reason":"lost"}]}
```

| `reason` | Meaning |
| --- | --- |
| `lost` | The journal marks the segment lost (crash with nothing salvageable, or a terminal upload failure). |
| `missing_file` | The journal has it but the file is gone, for example pruned after upload. |
| `size_mismatch`, `sha256_mismatch` | The file is not the one the recorder sealed. |
| `malformed_video` | Not a parseable segment, or one that cannot be joined safely. |
| `missing_events`, `malformed_events` | The event sidecar is absent or unreadable. |
| `time_overlap` | The segment starts before the end of video already exported. |

`start_hns` and `duration_hns` come from the neighbouring exported
segments and the journal. They are `null` when neither knows (a segment
lost while recording at the very start or end of a session has no
journaled extent).

**Gaps are opt-in.** By default the export fails on the first unusable
segment, with a message naming the segment and the reason, and writes
nothing. With `--include-lost-gaps` it exports around such segments and
records them. The default is strict so that a damaged or incomplete
session cannot become a dataset by accident; whoever passes the flag has
decided that a session with holes is acceptable.

A segment the recorder has not sealed yet (state `recording`) is a
different case: it is not lost, just not finished. It is skipped without
needing the flag and listed in `skipped_recording_segments`, so a session
can be exported while it is still being recorded.

`complete` is true only if there are no gaps and no skipped segments.
It speaks of the export against the recording, not of the recording
against reality: frames the recorder dropped (`video_gap`) were never
in a segment, are not listed under `gaps`, and leave `complete` true.
They show as clips with `starts_after: "video_gap"`, as `gap` episodes
with that reason, and in `totals.events_by_type.video_gap`.

## Redacted while recording

The recorder itself leaves things out while it records. The export does
not undo or extend that; it reports it. What is redacted and when is
described in [privacy.md](privacy.md). In an export it looks like this:

- `events.jsonl` has a `redaction_started` event where a redaction
  begins and a `redaction_ended` event where it ends, each with a
  `reason` and a `scope`. At most one redaction is open at a time. A
  session that ends inside one has no `redaction_ended`. Neither event
  names an application or a window.
- A `redaction_started` with `continued: true` is not a new redaction.
  The recorder writes one as the first event of every segment that
  starts inside a redaction, so that what follows a lost segment is
  still known to be redacted. The exporter counts it as part of the
  span that is already open; if the segment with the real start was
  lost, the span begins at the first such event that survived.
- With `scope` `keys` (a password field has the keyboard focus, or the
  recorder could not tell whether one has), key events are missing,
  except the release of a key whose press is in the recording. Video,
  audio, mouse events and window titles are as usual.
- With `scope` `all` (a blocked application, an application that is not
  on the allow list, the secure desktop, or a foreground window the
  recorder could not identify), the frames are black, the audio is
  silent, there are no key or mouse events (again except the release
  of a key that was recorded going down), and the one `focus_change`
  event of the span has `[redacted]` as `app` and `title`. The video
  timeline is not cut: a clip runs through the span, and frame indices
  count the black frames like any others.
- `input_redacted` events count what was left out: `keys` key presses
  and `pointer` mouse button presses and wheel steps between
  `start_hns` and `start_hns + duration_hns`, at most about a second
  per event. They give no key codes, no positions and no order.

| `reason` | `scope` | Meaning |
| --- | --- | --- |
| `password_field` | `keys` | The keyboard focus was in a password field. |
| `unknown_focus` | `keys` | A key was pressed while the recorder could not tell whether the focus was in a password field. |
| `blocked_app` | `all` | An application on the blocklist was in the foreground. |
| `not_allowed_app` | `all` | Allow-list mode was on and the foreground application was not on the list. |
| `secure_desktop` | `all` | The workstation was locked, or a secure desktop (a UAC prompt, Ctrl+Alt+Del) had the input. |
| `unknown_app` | `all` | The foreground application could not be determined. |
| `other` | any | A reason from a newer recorder. |

The derived files follow:

- **Manifest.** `capture_redaction` counts the spans (`spans`,
  `spans_by_reason`), adds up their time by scope (`all_hns`,
  `keys_hns`; spans without an end in the export are not in these
  sums), sums the `input_redacted` counts (`keys_redacted`,
  `pointer_redacted`) and lists the spans in `listed`: `reason`,
  `scope`, `t_start_hns`, `t_end_hns` (`null` without an end),
  `start_event` and `end_event` (the `i` of the two events). At most
  10000 spans are listed; `truncated` says if there were more. They are
  all in the events and the episodes.
- **Episodes.** Every redaction is a `redacted` episode with the
  redaction's `reason`. Its `quality` is 0, and input that arrives
  inside it is neither activity nor idle time. `app_share` of a span
  of scope `all` is `{"[redacted]": 1.0}`.
- **Actions.** No action is reduced from what was not recorded: a
  press that is open when a redaction begins or ends is written with
  `"interrupted": "redacted"`, modifiers are unknown (`null`) after a
  redaction until a key event reports them, and `input_redacted`
  counts are not actions. With scope `keys` the mouse is still
  recorded, so clicks and drags inside a `password_field` episode are
  ordinary actions counted in that episode.

To train on such a session, drop the frames of `redacted` episodes
with a `scope` `all` reason (they are black) or keep them as what they
are: a stretch the person did not share.

## Redaction

Two flags remove sensitive content at export time. Both are recorded in
the manifest under `redaction`, so a consumer can tell "no key events
because nothing was typed" from "no key events because they were removed".

| Flag | Manifest | Effect |
| --- | --- | --- |
| `--no-keys` | `keys_removed` | Events of type `key` are dropped. |
| `--no-titles` | `titles_removed` | Every `title` becomes `""`. `app` (the process name) and `pid` are kept. |

**Redaction is an allowlist.** With either flag set
(`redaction.allowlist` is true), the exporter stops passing unknown
content through and keeps only what it knows to be harmless:

- Event types other than the ones in the table under Events
  (`mouse_move`, `mouse_button`, `mouse_wheel`, `key`, `focus_change`,
  `input_logging`, `display_geometry`, `pointer_monitor`,
  `session_locked`, `session_unlocked`, `input_blind`, `input_restored`,
  `audio_endpoint`, `video_gap`, `redaction_started`,
  `redaction_ended`, `input_redacted`) are dropped and counted in
  `redaction.events_dropped_unknown`.
- Within a kept event, only the fields the recorder writes for that type
  survive, and only with a value of the right kind: integers for `x`,
  `y`, `delta`, `vk`, `scan` and `pid`, booleans for `down`,
  `horizontal`, `enabled`, `injected` and `continued`, one of five words for
  `button`, the four boolean flags inside `modifiers`, and strings for
  `app` and `title`. Everything else is dropped and counted in
  `redaction.fields_dropped_unknown`.
- The context events carry no text the person wrote, and the allowlist
  holds them to that. Numbers and booleans must be numbers and
  booleans; a rectangle is an object of four integers; `state` and
  `cause` are closed sets of words; `keyboard_layout` is eight hex
  digits; an audio `format` has the recorder's shape
  (`48000 Hz 2 ch F32`). The strings that name a device (`monitor_id`,
  `monitor_name`, the `id` and `name` of a `topology` entry, the audio
  `device` tag, `capture_method`) are kept only if they look like an
  identifier: printable ASCII without a space, at most 260 bytes (32
  for the last two). A window title or a sentence does not pass that;
  like `app`, these are strings the system supplied, and a sidecar
  written to deceive could still put one word there. The same rules
  apply inside rectangles and `topology` entries, and what is removed
  there is counted as well.
- As a second line of defence `--no-titles` also blanks every field whose
  name contains "title" in any letter case, at any depth.

The reason is that a denylist ("drop `key`, blank `title`") is only as
good as the sidecar is honest. A sidecar from a newer or modified
recorder could carry a title as `window_title`, nested inside another
object, or in an event type this exporter has never heard of, and the
manifest would still claim it was removed. Both counters are zero for
sidecars written by the current recorder.

`injected` is kept under both flags: it is a fact about how an event
was produced. With `--no-keys` the key events are gone and their flags
with them; `injected` of the remaining actions then speaks of buttons
and the wheel only.

**What redaction does not cover.**

- **Video and audio are untouched.** Clips are copied bit for bit. Window
  titles, typed text, file names and anything else visible on screen or
  audible is still in them. The flags apply to the events file only.
- `app` (the executable name of the focused window) and `pid` are kept,
  and so are a window's `rect` and `monitor_id`.
- `session.started_at`, `encoder_name` and `os_version` are kept, and
  the display facts (monitor ids and names as the system reports them,
  the keyboard layout code, the offset from UTC).

Key events carry virtual-key and scan codes, never text, but an ordered
key stream can be turned back into what was typed. Window titles often
contain project and client names.

The manifest leaves out the recording machine's name (`device_name` in
the journal) and contains no file system paths.

## Keyframes

`--keyframes` adds a `frames/` directory with the pre-action frame of
the actions most often looked at by eye, as PNG at the size of the
video:

- `frames/action_NNNNNNNN.png` is the `frame_before` of the action whose
  `a` is `NNNNNNNN` (eight digits, zero padded).
- Only `click`, `double_click`, `right_click`, `middle_click`, `drag`
  and `hotkey` actions get one, and only if their `frame_before` is not
  `null`.
- At most `--max-keyframes` pictures are written (default 2000): those
  of the first qualifying actions in file order. A long session
  therefore has keyframes for its beginning only; raise the limit or
  decode the rest from the clips.
- `frames/index.jsonl` has one line per picture: `action`, `file`,
  `frame` (session-wide), `clip`, `clip_frame`, `bytes`, `sha256`.

The pictures are decoded by an `ffmpeg` binary found on `PATH`. Frames
are picked by their index in the clip's video stream (a `select` filter
on the frame count), never by seeking to a time, for the reason given
under Clips; each picture is therefore exactly frame `clip_frame` of its
clip, whatever the audio track looks like and whichever ffmpeg version
is installed. One ffmpeg run decodes up to 128 distinct frames of one
clip, and actions that share a frame share the decode. A run decodes
its clip from the start up to the last frame it wants, so the cost
grows with how far into a long clip the keyframes reach. ffmpeg is
started inside the export directory and only given relative paths the
exporter made up, so no character in `--out` (a `%`, for instance) can
be mistaken for a pattern. ffmpeg is never needed otherwise. With
`--keyframes` and no ffmpeg the export fails before it reads anything,
with a message that says so; without the flag ffmpeg is not looked for.

Keyframes are a convenience copy, not part of the dataset proper. They
are not in the manifest's `files`, do not count towards `totals.bytes`,
and everything outside `frames/` is byte for byte what the same export
without `--keyframes` contains. PNG bytes depend on the ffmpeg build
that wrote them, so `frames/` is reproducible only on one machine; the
decoded pixels are those of the clip.

They are also unredacted screen content, like the clips themselves.

## Provenance and the dataset card

`segments.jsonl` lists the source segments that went into the export,
one line each, in order:

```json
{"index":0,"clip":0,"start_hns":0,"duration_hns":40000000,"bytes":25046,"sha256":"3aef..."}
```

`sha256` is the checksum the recorder journaled when it sealed the
segment, which the exporter verified before using the file (and which
the upload server verified independently, if the segment was uploaded).
The manifest folds the list into one value, `provenance.segment_chain_sha256`:

```
chain = 32 zero bytes
for every line of segments.jsonl, in order:
    chain = sha256(chain || index as 4 bytes big endian || the 32 bytes of sha256)
```

Two exports with the same chain were made from the same recorded bytes
in the same order; an export whose chain is known can be matched to the
segments a server holds without comparing video.

`provenance` also carries three fields the exporter cannot know and
therefore never invents: `contributor_id`, `consent_version` and
`content_license`. They are `null` unless given on the command line
(one line, at most 200 characters each), and are copied as given.

`DATASET_CARD.md` is generated from the manifest and describes the one
export it sits in: schema version, hours, frames, clips and gaps, events,
actions and episodes by type, the display facts (or that there are
none), the alignment rule and what its tolerance does and does not
cover, which redaction flags were applied, the known limitations below
as far as they apply to this export, and the provenance fields. It contains nothing that
is not in the manifest or in this document.

## Known limitations

These are properties of the recordings as they are today. The card of
every export repeats those that apply to it.

- **One monitor.** The video is one monitor. Input on other monitors is
  in the events, with coordinates outside the picture; actions there
  have `on_screen: false` (see "Display geometry and coordinates").
- **A blocked application is hidden only while it is in the
  foreground.** The recorder blacks out the whole frame while a blocked
  application has the focus. A window of one that is visible beside or
  behind the focused window is in the pixels, and no event says so.
  See [privacy.md](privacy.md).
- **Sessions recorded without `display_geometry`.** Recordings made
  before the recorder wrote that event have `display: null` in the
  manifest. For those, nothing says whether the cursor is drawn into
  the frames, which monitor was recorded, how it was scaled or which
  keyboard layout was in use; a coordinate then maps exactly onto a
  video pixel only for a single monitor at the origin captured without
  scaling, and no action has `on_screen` or `x_video`.
- **Key names assume a US layout.** `vk` and `scan` are what the system
  reported and mean different characters on different layouts. The
  manifest's `keyboard_layout` says which layout was active when the
  geometry was written, but key names and `--reconstruct-text` do not
  use it, and the layout can be switched mid-session unseen.
- **Pixel thresholds are in desktop pixels.** The drag and double-click
  distances of the action reduction are measured in the pixels of the
  raw events and are not scaled for display density or for the video.
- **Injected input is flagged, not judged.** The flag is the operating
  system's. Software that drives input below that level is not flagged,
  and some assistive tools are. Nothing is removed because of it.
- **Input is not always observable.** While the workstation is locked
  or an elevated window has the focus, the recorder receives no input
  although the video continues; those stretches are `locked` and
  `input_blind` episodes. The recorder notices blind hooks only after
  the system has reported input it did not see, so an `input_blind`
  span begins a little after the input was first missed.
- **A short hole in the video is a held frame.** Where frames were
  dropped for up to two seconds, the clip shows the last frame before
  the hole for that long, and an action from that stretch has it as its
  `frame_before` although the screen may have moved on. The `video_gap`
  events say where.
- **Idle means no input**, not no activity on screen.
- **Recorder latency is not measured.** The time-to-frame mapping is
  exact up to half a tick, but how long after an input the frame showing
  its effect was captured is unknown. `frame_before` is safe against
  this by construction; `frame_after` relies on its settle time.

## manifest.json

```json
{
  "schema_version": 4,
  "format": "segcap-dataset",
  "complete": true,
  "session": {
    "session_id": "01a2479a-05d9-721e-b2fd-5d233f773197",
    "started_at": "2026-12-05T19:06:46Z",
    "state": "stopped",
    "width": 1920, "height": 1080, "fps": 30,
    "video_codec": "h264", "audio": true, "input_events": true,
    "encoder_name": "...", "hardware_encoder": true, "os_version": "..."
  },
  "display": {
    "source_event": 0, "geometry_events": 1,
    "monitor_id": "...",
    "monitor_rect": { "left": 0, "top": 0, "width": 2560, "height": 1440 },
    "output_width": 1920, "output_height": 1080,
    "content_rect": { "left": 0, "top": 0, "width": 1920, "height": 1080 },
    "native_width": 2560, "native_height": 1440,
    "dpi_scale": 1.25, "rotation_degrees": 0, "refresh_hz": 60.0,
    "hdr_active": false, "capture_method": "wgc", "cursor_in_video": true,
    "keyboard_layout": "04090409", "utc_offset_minutes": 60,
    "mapping": "..."
  },
  "clock": {
    "unit": "hns",
    "hns_per_second": 10000000,
    "origin": "session start; video, audio and events share this clock",
    "video_timescale": 90000,
    "video_timestamps": "session_absolute",
    "hns_to_seconds": "t_s = t_hns / 10000000",
    "hns_to_ticks": "tick = round_half_away_from_zero(t_hns * 9 / 1000)",
    "time_to_frame": "...",
    "frame_before": "..."
  },
  "redaction": {
    "keys_removed": false, "titles_removed": false, "allowlist": false,
    "events_dropped_unknown": 0, "fields_dropped_unknown": 0
  },
  "capture_redaction": {
    "spans": 1, "spans_by_reason": { "password_field": 1 },
    "all_hns": 0, "keys_hns": 42000000,
    "keys_redacted": 11, "pointer_redacted": 0,
    "listed": [
      { "reason": "password_field", "scope": "keys",
        "t_start_hns": 61000000, "t_end_hns": 103000000,
        "start_event": 412, "end_event": 431 }
    ],
    "truncated": false
  },
  "derivation": {
    "reconstruct_text": false,
    "action_thresholds": {
      "double_click_interval_hns": 5000000, "double_click_distance_px": 4,
      "drag_min_distance_px": 4, "drag_path_tolerance_px": 0,
      "scroll_coalesce_gap_hns": 3000000, "typing_max_gap_hns": 15000000,
      "post_action_settle_hns": 5000000, "max_action_hold_hns": 6000000000,
      "max_drag_path_points": 50000, "key_repeat_max_gap_hns": 20000000,
      "max_keys_down": 16, "max_held_actions": 4096,
      "max_held_path_points": 200000
    },
    "episode_thresholds": {
      "idle_gap_hns": 300000000, "quality_full_length_hns": 100000000,
      "quality_full_actions_per_minute": 6.0, "quality_weight_focus": 0.4,
      "quality_weight_activity": 0.3, "quality_weight_completeness": 0.3
    },
    "primary_app": "Resolve.exe",
    "steps_schema": "message steps { ... }"
  },
  "provenance": {
    "segments": 4,
    "segment_chain_sha256": "...",
    "segment_chain_rule": "...",
    "contributor_id": null, "consent_version": null, "content_license": null
  },
  "clips": [
    {
      "index": 0,
      "file": "video/clip_0000.mp4",
      "first_segment": 0, "last_segment": 3,
      "starts_after": "session_start",
      "width": 1920, "height": 1080, "has_audio": true,
      "fragments": 14,
      "first_frame": 0, "frame_count": 420,
      "start_ticks": 0, "start_hns": 0,
      "end_ticks": 1260000, "duration_hns": 140000000,
      "cfr": true, "frame_duration_ticks": 3000, "frames_file": null
    }
  ],
  "gaps": [],
  "skipped_recording_segments": [],
  "totals": {
    "clips": 1, "gaps": 0,
    "segments_exported": 4, "segments_lost": 0,
    "frames": 420, "duration_hns": 140000000,
    "source_bytes": 137292, "bytes": 149207,
    "events": 140, "events_by_type": { "mouse_move": 140 },
    "events_without_frame": 0, "duplicate_events_dropped": 0,
    "actions": 0, "actions_by_type": {},
    "episodes": 1, "episodes_by_kind": { "active": 1 },
    "steps": 0
  },
  "files": [
    { "path": "DATASET_CARD.md", "bytes": 4630, "sha256": "..." },
    { "path": "README.md", "bytes": 4301, "sha256": "..." },
    { "path": "actions.jsonl", "bytes": 0, "sha256": "..." },
    { "path": "episodes.jsonl", "bytes": 356, "sha256": "..." },
    { "path": "events.jsonl", "bytes": 15281, "sha256": "..." },
    { "path": "segments.jsonl", "bytes": 592, "sha256": "..." },
    { "path": "steps.parquet", "bytes": 1022, "sha256": "..." },
    { "path": "video/clip_0000.mp4", "bytes": 133914, "sha256": "..." }
  ]
}
```

- `display` is `null` when the export holds no `display_geometry` event.
  Its fields are explained under "Display geometry and coordinates";
  `content_rect`, `native_width`, `native_height`, `dpi_scale`,
  `refresh_hz`, `hdr_active`, `capture_method`, `keyboard_layout` and
  `utc_offset_minutes` are `null` where the event did not say.
- `session.fps` is what the recorder was configured for. The frame rate a
  clip actually has is `video_timescale / frame_duration_ticks`.
- `totals.duration_hns` is the sum of the clip durations (video actually
  present), not the span of the session.
- `totals.source_bytes` is the size of the source segments that were
  exported; `totals.bytes` is the size of the export without the manifest.
- `files` lists every file except `manifest.json` itself, sorted by path.
  Hash the manifest to get one identifier for the whole export.

`schema_version` increases on any change a reader could notice. Readers
should refuse versions they do not know.

Version 5 differs from version 4 in this: the manifest has
`capture_redaction`; the events `redaction_started`, `redaction_ended`
and `input_redacted` are known types (kept by the allowlist, used by
the derived files); episodes have the kind `redacted`, which carries a
`reason`, and it ranks between `locked` and `input_paused` when several
states hold; actions can be interrupted by `redacted`. Nothing else
changed: an export of a session without redaction events differs from
its version 4 export only in `schema_version`, the empty
`capture_redaction` object, and the dataset card.

Version 4 differs from version 3 in this: the manifest has `display`;
actions have `injected` and, where known, `on_screen`, `x_video`,
`y_video`, `x_end_video`, `y_end_video`, and can be interrupted by
`input_blind` and `session_locked`; `steps.parquet` has an `injected`
column; episodes have the kinds `input_blind` and `locked`, the fields
`injected_actions`, `off_screen_actions` and `touches_input_blind`, and
the gap reason `video_gap`; clips can start after `video_gap`, and a
clip that follows a hole in time is never labelled `init_change`; the
focused application survives a `video_gap` boundary; redaction keeps
the context event types and the `injected`, `rect` and `monitor_id`
fields. The quality formula and every threshold are unchanged.

## What the exporter guarantees

- **Sealed segments only.** A segment is read only if the journal has it
  in `sealed`, `uploading`, `uploaded` or `verified`. Sealed files are
  immutable, so exporting next to a running recorder is safe.
- **Verified input.** Size and SHA-256 of each segment are compared with
  the journal before the segment is used. Then the segment is parsed, and
  it must consist of whole fragments from its first byte to its last.
- **One handle per segment.** The segment file is opened once. The
  checksum, the parse and the copy all read through that handle, so
  replacing the file at its path in between changes nothing. The copy
  reads the file front to back, hashes every byte (including those it
  does not copy) and compares the result with the journal again when it
  is done. A difference means the file was modified in place while it
  was being exported; by then some of it is already in a clip, so this
  cannot become a gap and fails the export with "segment changed during
  export".
- **Bounded memory.** Media is copied through a 1 MiB buffer. Apart from
  that the exporter holds the sample table of one segment, eight bytes
  per frame of the clip being written (until the clip is closed and
  found to be CFR), and the events that are waiting for a later segment:
  in practice those of two segments, and never more than 400,000. The
  action reduction holds the actions that wait behind one still open:
  never more than 4,096 of them or 200,000 drag path points, and never
  for longer than ten minutes of session time (see Thresholds). Of the
  display geometry it keeps two rectangles and the frame size, not the
  event.
- **Atomic output.** The export is built in a hidden temporary directory
  next to `--out` (`.<name>.tmp-<process>-<n>-<clock>`, a name no other
  export uses, in the same process or another) and renamed into place
  after everything is written and flushed. `--out` must not exist or
  must be an empty directory; anything else is refused. A failed export
  leaves nothing behind: the temporary directory is removed, and so is
  every parent directory of `--out` that had to be created for it, as
  long as nothing else has been put there. That cleanup is tied to the
  export's scope, not to its error path, so it also runs if the exporter
  panics. Only a process that is killed outright can leave its temporary
  directory, which is then safe to delete.
- **Deterministic output.** No timestamps, paths, host names or
  iteration-order accidents reach the output.
- **Hostile input.** Segment parsing goes through the same capped,
  bounds-checked parser the server runs on uploads
  (`fmp4::probe_detailed`); event sidecars are limited in file size
  (16 MiB), line length (1 MiB) and distinct event types (256), and
  event times in range (2^53 HNS either side of zero). A display
  geometry is used only through checked arithmetic (a monitor of zero
  size or a content rectangle outside the frame maps nothing), and what
  the manifest copies from it is capped in length. Every calculation
  on a value read from a segment, a sidecar or the journal is checked or
  saturating, in the exporter, the action reducer and the episode
  segmenter alike (release builds keep overflow checks on, so an
  unchecked one would be a crash, not a wrong number). Bad bytes produce
  an error or a gap, never a panic.

### How events are merged

Each segment has its own event file, and the recorder puts an event in
the segment that covers its time. The exporter merges them into one
sorted file while holding as little as possible: when a segment is
appended, every waiting event older than that segment's first frame is
written out, because no later segment can bring an older one. Two rules
make that safe against a sidecar that does not play along, and both are
checked before any of the segment's video is written, so they cost that
segment and nothing else (`malformed_events`: a gap with
`--include-lost-gaps`, otherwise the error that stops the export):

- An event may not be stamped more than one segment length after the end
  of its own segment. Otherwise it would wait in memory for video that
  may never come, and a sidecar full of such events in every segment
  would grow the waiting set without limit. The last segment of the
  session gets more room, because the recorder flushes whatever is
  queued into it when it stops and nothing can pile up behind it: one
  hour after its end, or one segment length if that is longer. Input
  from the moments after the last frame fits easily; a time-stamp from
  another year does not.
- An event may not be stamped outside the range of the session clock at
  all (see Events). There is no further lower bound: an event from
  before the first frame of the session is exported, without a frame.
- An event may not be older than events already written from earlier
  segments. It could only be placed by rewriting the output.

A sidecar that would bring the number of distinct event types above 256,
or the number of waiting events above 400,000, is refused the same way.

Exact duplicates are removed during the same merge: an event of the new
sidecar that equals a waiting event of an earlier one in time, type and
fields is dropped, one copy per waiting event, and counted (see Events).

## Reading an export

Loading the actions and finding the pre-action frame of the first click,
with nothing but the Python standard library (the same example is in the
export's `README.md`):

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

To get the picture itself, select the frame by its index `k` in the clip
file (the number goes in place of `K`):

    ffmpeg -i <clip file> -an -vf "select=eq(n\,K)" -frames:v 1 -update 1 frame.png

or export with `--keyframes` and read `frames/action_NNNNNNNN.png`.
This decodes from the start of the clip, which is what makes it exact;
do not replace it by a time seek with `-ss` (see Clips for why that can
miss by a frame).

For training on actions, the usual loop is per episode of kind `active`,
leaving out actions with `injected` other than `"none"` or with
`on_screen: false` if they are not wanted: for each action, the model sees the frame `frame_before` (and whatever
history you give it) and predicts the action's type and fields;
`frame_after` shows the result. For training on raw input, the loop is
per clip: decode frames in order, and for frame `k` take the events with
`clip_frame == k` as the input that arrived while that frame was on
screen.

## Not in this version

- No per-clip seek index (`sidx` / `mfra`).
- Audio is carried inside the clips as recorded; there is no separate
  audio file or audio-to-frame table.
- One session per export. A multi-session dataset is a directory of
  exports.
