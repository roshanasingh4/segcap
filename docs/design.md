# segcap interface design

This document records how the two user-facing parts of segcap were designed:
the web dashboard (`dashboard/`) and the Windows recorder window (`app/ui`).
It follows a plan, review, build, critique process. The first draft of the
plan is kept below together with the review that changed it, so reviewers can
see which choices were deliberate.

## Subject, audience, job

- **Subject.** A recorder that films the screens of professional video
  editors in fixed-length segments, survives crashes without losing more than
  a few seconds, and ships every segment with a checksum to a server that
  verifies it. The output becomes training data, so every second has to be
  accounted for.
- **Audience.** Two groups. Dataset engineers and operators who need to know,
  per session, what was captured, what is missing and why. And the editors
  themselves, who run the recorder in the background next to Premiere Pro or
  DaVinci Resolve and need to trust it without watching it.
- **Primary job of the dashboard.** Answer "is this session complete, and
  where exactly are the holes?" in one look, then let the operator play back
  any moment with the input and app context beside it.
- **Primary job of the recorder window.** Start and stop with certainty, show
  that capture is cheap (overhead meters) and that segments are leaving the
  machine (upload strip), and be explicit about what input logging records.

## The world the look comes from

The users edit video for a living. Their reference objects are the NLE
timeline, timecode (`HH:MM:SS:FF`), the tally lamp on a camera, the
transport keys of a deck, peak meters on a mixing desk, and the silkscreened
labels on rack gear. The interface borrows the *logic* of that equipment,
not its surfaces: no brushed metal, no fake screws, no glowing bevels.

What we take:

| From | Becomes |
| --- | --- |
| Tape and the NLE timeline | The segment timeline: one cell per segment at true time scale, gaps shown as gaps |
| Tally lamp | The only saturated red in the product, used only for "recording now" |
| Cue lamp (amber) | Recovery and repair, the things an operator should look at |
| Peak meter ladders | CPU and GPU overhead as discrete-step meters with a hold marker |
| Rack panel labels | Short sentence-case labels set in a condensed width, left of the thing they name |
| Timecode readers | A wide monospace used only for timecode, hashes and ids |

## Plan, first draft

Palette: studio grey `#E8EAEC`, ink `#1C2127`, verified green `#2E9E5B`,
uploading blue `#3B82F6`, lost red `#DC2626`, recovered amber `#F59E0B`.
Type: Inter for UI, JetBrains Mono for numbers. Layout: top nav, sessions as
a card grid, session view with player left and stats cards right, timeline
under the player.

## Review against the brief

Working through "dashboard for a screen recorder" from scratch lands almost
exactly on the first draft, which means it is a default, not a choice:

1. **Traffic-light state colors** (green ok, blue busy, red bad, amber warn)
   are what every status page uses. They also spend red on "lost", which
   collides with the one meaning red has in this world: on air. *Revised:*
   verified takes a tape-stock cobalt, in-flight states are the same cobalt
   at partial fill (a cell literally filling up), lost is not a color at all
   but an empty hatched gap, and red is reserved for the tally lamp.
2. **Inter + JetBrains Mono** is the generated-UI pairing. JetBrains Mono for
   small labels is one of the listed tells. *Revised:* Archivo, a grotesque
   with a real width axis, set condensed for panel labels and lane names,
   normal for reading, and wide and heavy for the one title per screen. Type
   width carries hierarchy the way silkscreen does on a rack panel. Martian
   Mono, a wide monospace that reads like a timecode display, is used only
   for timecode, SHA-256 prefixes and ids.
3. **Card grid for sessions and stats cards beside the player** is the SaaS
   kit. Sessions are a log, so they are a dense ordered table. Session facts
   are a spec sheet, so they are a definition list in a side column, not
   tiles. *Revised:* no cards anywhere; regions are separated by a change of
   panel tone, like units in a rack.
4. **Hairline rules everywhere with zero radius** would swing to the
   broadsheet default. *Revised:* radius follows hierarchy instead of being
   one value: 0 on timeline cells (they are tape), 3px on inputs and keys,
   full round only on lamps. Tone steps separate regions; rules are used
   only inside tables and on the time ruler, where they carry scale.
5. **Near-black dark mode.** *Revised:* dark mode is a blue slate
   (`#1A1F27`), the color of a dimmed control room, not tinted black.

## Final plan

### Palette

| Name | Light | Dark | Role |
| --- | --- | --- | --- |
| Rack | `#E6E8EA` | `#1A1F27` | Page ground |
| Panel | `#F4F5F6` | `#232A34` | Raised regions: player column, side panel, table |
| Silkscreen | `#1B2129` | `#DCE2EA` | Text and marks |
| Tape cobalt | `#2350C8` | `#7FA2F7` | Verified segments, playhead, primary actions, focus ring |
| Cue amber | `#B86E00` | `#F0B03C` | Recovered segments, crash markers, repair notices |
| Tally red | `#D42A20` | `#FF5A4E` | Recording now. Nothing else. |

Support tones are derived, not new hues: muted text is Silkscreen at 64%,
rules at 14%, hatch at 30%. Red text (the "Recording" state, the Stop key
while on air, error lines) uses `--tally-text`: in light mode `#B32118`,
a darker tally, because the lamp red reaches only 4.1:1 on the rack; in
dark mode the lamp red itself. Soft fills (`--cobalt-soft` and friends)
are the hue at 10 to 14%, so that the hue as text on them keeps 4.5:1.
Every page of both interfaces is checked for WCAG 2 AA contrast in both
schemes (`tests/a11y`, see `docs/testing.md`). Focused-app bands use six low-chroma tints
derived from cobalt and amber rotated around the wheel at equal lightness,
so app names stay legible in black or white text and never compete with the
segment states.

### Segment state language

| State | Mark | Label |
| --- | --- | --- |
| Verified | Solid cobalt cell | Verified |
| Uploaded | Cobalt outline, 70% fill | Uploaded, verifying |
| Uploading / pending | Cobalt outline, 30% fill | Uploading |
| Failed verification | Silkscreen outline, crossed | Failed verification |
| Lost | No cell; hatched gap the width of the lost time | Lost |
| Verified, video deleted by retention | Cobalt outline around a hatched cell | Verified, video deleted by retention |
| Unknown (a state this build does not recognise) | Faint silkscreen outline, empty | Unknown |
| Recovered | Any state, plus an amber cue notch on top and amber base line | Recovered after crash |
| Recording | Tally red cell at the live edge | Recording |

Every state also differs in shape (fill level, outline, hatch, notch), so
the timeline reads in grayscale and for color-blind viewers.

### Type

- **Archivo Variable** (OFL). Body 15px/1.45 at width 100. Panel labels and
  lane names 13px at width 78, weight 560. Screen title 28px at width 118,
  weight 760, tight tracking. Numbers in tables use tabular figures.
- **Martian Mono Variable** (OFL). Timecode only (plus hashes and ids).
  The recorder's elapsed timecode is 40px at width 87; the dashboard's
  playhead readout is 22px.
- Scale steps: 12, 13, 15, 18, 22, 28, 40. Line length capped at 72ch for
  any prose (empty states, errors).

### Layout

Left aligned throughout. Labels sit in a fixed left gutter, the way rack
gear labels sit beside their controls, so the eye runs down one edge.

Dashboard, session view at 1280px:

```
+--------------------------------------------------------------------------+
| [mark] segcap   Sessions  Devices                    Sample data  Token  |
+--------------------------------------------------------------------------+
| < Sessions                                                               |
| EDIT-BAY-04  (wide title)          Recording   00:24:13:08               |
+----------------------------------------------------+---------------------+
|                                                    | Capture             |
|                 video 16:9                         |  Encoder   NVENC hw |
|                                                    |  Frame     2560x1440|
|                                                    |  Rate      30 fps   |
|                                                    | Segments            |
|                                                    |  148 verified ...   |
|                                                    | Client events       |
|                                                    |  00:14:02 recovered |
+----------------------------------------------------+---------------------+
| View  [Whole session] [5 min] [1 min]                 00:12:31:04 / ...  |
| ruler   |00:00      |05:00      |10:00      |15:00      |20:00           |
| Segments ######## ##### #/////# ###^## ######### ###### ##::::  [rec]    |
| Input    ..||.|||||.|..  .|||.....||||||.||..|.  ....||||                |
| App      [Premiere Pro        ][Chrome ][Premiere Pro          ][Expl]   |
+--------------------------------------------------------------------------+
```

At 420px the side panel drops below the timeline, lane labels move above
their lanes, and the zoom defaults to 5 minutes so cells stay wider than
2px.

Sessions list: a dense table (device, started, duration, state, segment
health as four counts with a 120px proportional health bar drawn in the
same state language, size). At 420px rows become two-line entries: device
and state on the first line, health bar and counts on the second.

Recorder window, 420x640:

```
+--------------------------------------+
| [mark] segcap      EDIT-BAY-04   Set |
+--------------------------------------+
| Recovered after an unexpected        |  amber, only after a crash
| shutdown: 6 kept, 1 repaired   Hide  |
+--------------------------------------+
|  +-----------+                       |
|  |  o Record |   00:24:13:08         |  transport key + timecode
|  +-----------+   Segment 145         |
+--------------------------------------+
| CPU  [|||||||||.........:...] 4.2 %  |  step meters with hold mark
| GPU  [|||||||||||||.....:...] 7.0 %  |
| Encoder  NVIDIA H.264 MFT [Hardware] |
+--------------------------------------+
| Segments  [#][#][#][#][#][/][/][ ][r]|  last 12, same state language
| Backlog   3 segments, 48.8 MB        |
| Rate      6.2 MB/s                   |
+--------------------------------------+
| Input logging                        |
| On. Keys, mouse and the focused      |
| window are saved while recording.    |
| Logs key codes, mouse activity and   |
| the focused window with the video.   |
| Pausing stops all of it: keys,       |
| mouse, focus and window titles.      |
| [ Pause input logging  Ctrl+Shift+F9]|
+--------------------------------------+
| Recent sessions             Open dash|
+--------------------------------------+
```

### Principles

1. **The timeline is the one loud thing.** Everything else is quiet,
   ordered and dense. The boldness budget is spent on the tape strip.
2. **Show gaps honestly.** Missing time occupies its true width. Nothing is
   collapsed or interpolated.
3. **Red means recording.** One color, one meaning, everywhere.
4. **Shape before color.** Every state is distinguishable without color.
5. **Labels are silkscreen.** Short, sentence case, condensed, beside the
   thing. No eyebrows above headings, no all caps, no decorative numbering.
6. **Directions, not moods.** Empty and error states say what happened and
   what to do next.
7. **Say exactly what is recorded.** Key codes are logged, and an ordered
   key stream can reveal what was typed, so the recorder never claims that
   typed text is safe. It says what is logged, tells the user to pause
   before typing anything private, and makes pausing a full-width control
   with a global shortcut (default Ctrl+Shift+F9). Window titles, which
   often contain document names, can be turned off.
8. **Motion only answers.** The single ambient motion is the tally lamp's
   slow pulse while recording (off with reduced motion). Everything else
   moves only in response to the user or to new data.

## Implementation notes

- **Dashboard stack: vanilla TypeScript + Vite + hls.js.** Three screens, one
  canvas-drawn centerpiece and a polling loop do not need a component
  framework. A 40-line `h()` element helper and a hash router keep the
  bundle small (the server serves it as static files) and leave nothing to
  upgrade. hls.js is lazy-loaded only on the session view.
- **Timeline on canvas.** A one-hour session has 360 segments and 3600
  one-second input bins; canvas keeps redraws under a frame while the
  playhead moves. It is exposed to keyboard and assistive tech as a slider
  (`role="slider"`, arrow keys seek one second, Page keys seek one segment,
  Home/End jump to the edges), with a text summary of gaps beside it.
- **Lazy events.** Input events are fetched per segment only for segments
  inside the visible time window, at most four requests at a time, cached.
- **Demo mode.** `?demo=1` swaps the API client for an in-repo sample
  dataset and replaces the video with a simulated clock, labelled as sample
  data in one line.
- **Recorder window.** Same tokens (`design/tokens.css` is shared by both
  packages), same state language. Tauri v2 with a tray.

## Critique log

Each line is a change made after looking at screenshots (light and dark,
1280px and 420px for the dashboard, 420 x 640 for the recorder).

Pass 1, dashboard:
- The `hidden` attribute lost to `.key { display: inline-flex }`, so "Go to
  live edge" and "Unmute" showed on a finished sample session. Added a global
  `[hidden] { display: none !important }`.
- The facts column was taller than the player, leaving a hole under the
  transport. Merged frame, codec and tracks into fewer rows and moved the
  session id and OS into the header line.
- At 420px the timeline sat below the whole facts panel. The session view is
  now one grid with named areas: stage, facts, timeline on wide screens;
  stage, timeline, facts on narrow ones, as the plan said.
- The simulated picture said "Waiting for input events" after events had
  arrived; the timeline now notifies the player when a segment's events load.
- The sample-data caption overlapped the burned-in timecode at 420px. It now
  sits under the picture.
- Event times mixed session timecode and wall-clock times in one monospace
  column. Only session timecode is monospace now; wall-clock times are set
  in the UI face and titled "Received by the server".
- The device list used the cobalt lamp for a recording device. Red means
  recording, so it is the tally lamp now; offline devices' meters are dimmed
  and labelled "Last reported".
- The mark's dark ground vanished into the dark header; it gets a lighter
  slate ground in dark mode.
- The end of a session touched the right edge, hiding the crash marker.
  "Whole session" adds 1.5% of room after the end.

Pass 2, dashboard:
- The legend listed states the session did not have (uploading, recording
  on a finished session). It now shows only what the timeline shows.

Pass 1, recorder:
- With the recovery banner the window overflowed 640px and hid the pause
  control, the one control that must always be visible. Tightened unit
  padding, made the banner actions inline links, and folded the upload rate
  into the backlog line.
- The first view focused the record key on launch, drawing a focus ring
  nobody asked for. Focus now moves only on navigation.
- Settings showed "Server" twice (legend and field label); the field is
  "Address".

Pass 3, after the pre-merge review:
- Event times now use one clock: local time of day in a fixed-width column,
  with the session timecode in the tooltip. Monospace stays reserved for
  timecode and hashes.
- Ruler labels that would collide with a crash flag or run off the right
  edge are skipped; the hover tooltip flips left and above near the edge.
- At 1280px the facts column scrolls inside the player's height, removing
  the hole under the transport.
- The recorder could look like it was recording in a build that captures
  nothing. A simulated engine now shows a permanent strip under the header.
  It is neutral with an amber edge: an all-amber strip merged with the amber
  recovery banner directly below it.
- The pause button advertised a shortcut that might not be registered. The
  key cap appears only when the shortcut works; otherwise an amber-edged
  note under the button says so and links to Settings.
- Privacy copy names everything that is logged (key codes, mouse activity,
  the focused window) and says that pausing stops all of it.
- Errors no longer fade after six seconds; they stay with a Dismiss button.
- The idle timecode used the faint ink, below text contrast; it uses the
  muted ink.

Pass 4, processed watermark:
- The session view says how far processing has got in one sentence under
  Segments ("Processed through 01:23:40, segment 1255 of 1260, waiting on
  1256 (uploaded 40 s ago)"). It is prose in the facts column, not a new
  widget: the timecode is monospace like every other timecode, the rest is
  body text.
- The timeline marks the same point with a thin ink tick with a foot, and
  one legend entry. It reuses the ink colour rather than adding a hue, and
  differs from the playhead by its foot and by not moving with playback.
- The devices table gained a "Processing lag" column, right aligned with
  tabular figures, between Backlog and Overhead. The figure is the recorded
  but unprocessed time of the session being recorded; a muted second line
  says what it is waiting on and how many sessions are behind. It has no
  colour of its own: a plain number is not a warning.
- Sessions the server refuses are noted in the backlog cell in the same
  muted second line, with the full reasons in its tooltip.

Pass 5, retention:
- A verified segment whose video the server deleted at the end of its
  retention period is still a verified segment, and nothing plays there.
  It keeps the cobalt outline of its cell (it was verified) around the
  hatch that already means "no picture for this time" (as for a lost
  segment, which has the hatch and no cell). No new colour, and it reads
  in grayscale: outline plus hatch is a shape no other state has.
- The legend entry, the count under Segments and the sentence under the
  timeline appear only when the session has such segments. Seeking into
  one says what happened and where playback continues, like seeking into
  a lost segment.
- The "Stored" figure no longer counts video that was deleted.
- If a file is deleted while a playlist loaded earlier is playing, the
  player says so once and reloads the playlist, which lists the segment
  as a gap; it is not reported as a playback failure.

Pass 6, ledger and deletion:
- The ledger is a third screen, two plain tables: devices, then
  sessions. Figures are right-hand columns of tabular numerals; the
  reason for a rejection sits under its figure in the muted second line
  the devices table already uses. At 420px each row becomes a labelled
  list, since six unlabelled figures in a column say nothing.
- A signal is named by what was measured ("Idle", "Injected input"),
  never by a verdict. The sentence under it gives the numbers. The
  footnote says once that a signal is evidence for a person to weigh.
  No colour says "bad": time that was not accepted is an ink outline
  around the hatch (the mark for "this time does not count as picture"),
  and a signal that rejects nothing is an empty amber outline. Both
  differ in shape, so they read in grayscale.
- The session timeline gains a fourth lane, "Ledger", drawn only when
  the session has spans to show. Each signal lists its spans as small
  keys that move the playhead there, so the claim can be checked
  against the picture and the input lane above it.
- Deleting is a quiet key at the foot of the ledger panel, not a red
  one: red stays the recording lamp. The dialog asks for the admin
  token (kept only for that request), a name and a reason, shows a dry
  run first with what would go and what stays, and only then offers the
  delete key, which needs the last eight characters of the id typed
  (ids are time-ordered: two made close together share their start,
  not their end). The token field is marked `autocomplete="new-password"`
  so that browsers neither fill it nor offer to save it. The backdrop
  is the sunk panel colour at part opacity; weights and spacing are the
  tokens'. Sample data offers no delete.
