# segcap dataset export

`segcap-sim export` turns one recorded session into a directory an AI lab
can train from without knowing anything about segcap's journal, segments
or upload protocol. This document specifies that directory (schema
version 1) and explains why it has this shape. The implementation is
`crates/segcap-core/src/export.rs`; the app can call
`segcap_core::export::export_session` directly.

```
segcap-sim export --data-dir <dir> --session <id> --out <dir>
                  [--include-lost-gaps] [--no-keys] [--no-titles]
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
  codes, and the focused application. They are merged into one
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
  README.md
  video/
    clip_0000.mp4
    clip_0001.mp4
    clip_0001.frames.jsonl     only if clip 1 is not constant frame rate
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
| `time_discontinuity` | The next segment does not start on the tick where the previous one ended (recording was stopped and resumed on the same session). Nothing is lost, so this is not a gap. |
| `init_change` | The init section changed (resolution or encoder parameters), so the fragments cannot share one `moov`. |

Joined clips were chosen over "one file per segment plus an ordered list"
because a decoder then sees one stream with one set of parameters: no
per-segment open cost, no decoder restarts every 4 seconds, and frame
indices that mean something inside a file.

Clips have no `sidx` or `mfra` index. ffmpeg and ffprobe decode them and
seek in them without one; the test suite checks that a time seek lands on
the same picture as counting frames from the start of the clip.

## The clock

Everything is on one clock, the session clock, which starts at zero at
session start.

- Events and manifest times are in **HNS**: 100 ns units, 10,000,000 per
  second. This is the recorder's native unit. `t_s` is the same value in
  seconds, written as an exact decimal with seven digits.
- Video frame times are in **ticks** of the video timescale, 90,000 per
  second.
- `tick = round(t_hns * 9 / 1000)`, halves away from zero. This is the
  same rounding the muxer applied to each frame's time, so an event
  stamped with exactly a frame's capture time maps to that frame and not
  its neighbour.

`session.started_at` is the wall clock at session start. It is for
display and bookkeeping; nothing is synchronized with it.

### From time to frame

The frame on screen at a time is the last frame that starts at or before
it.

1. Find the clip with `start_ticks <= tick < end_ticks`. If there is
   none, there is no frame (the time is in a gap, in a pause, or past the
   end).
2. If the clip has `cfr: true`:
   `clip_frame = floor((tick - start_ticks) / frame_duration_ticks)`.
   Otherwise `clip_frame` is the index of the last line of the clip's
   `frames_file` with `pts_ticks <= tick`.
3. `frame = first_frame + clip_frame`.

`frame` numbers the frames of the whole export consecutively across
clips; `clip_frame` is the frame's position in its clip file.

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
{"t_hns":1000000,"t_s":0.1000000,"frame":3,"clip":0,"clip_frame":3,"type":"mouse_move","x":21,"y":540}
{"t_hns":1334333,"t_s":0.1334333,"frame":4,"clip":0,"clip_frame":4,"type":"key","down":true,"modifiers":{"alt":false,"ctrl":false,"shift":true,"win":false},"scan":30,"vk":65}
```

The first five fields are added by the export and always come first, then
`type`, then the event's own fields exactly as recorded (see
`InputEventKind` in `crates/segcap-core/src/model.rs`), in key order.
Fields the exporter does not know are passed through, so a newer recorder
does not need a newer exporter.

`frame`, `clip` and `clip_frame` are `null` when no frame is on screen at
that time in the export. Events from a segment that is not exported are
not exported either: their sidecar may be torn, and half a segment's
actions with none of its video is worse than a clean hole.

`input_logging` events mark where the user paused or resumed input
logging. Between `enabled: false` and the next `enabled: true`, silence
in the event stream does not mean the user did nothing.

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

## Redaction

Two flags remove sensitive content at export time. Both are recorded in
the manifest under `redaction`, so a consumer can tell "no key events
because nothing was typed" from "no key events because they were removed".

| Flag | Manifest | Effect |
| --- | --- | --- |
| `--no-keys` | `keys_removed` | Events of type `key` are dropped. |
| `--no-titles` | `titles_removed` | Every `title` field becomes `""`. `app` (the process name) and `pid` are kept. |

Key events carry virtual-key and scan codes, never text, but an ordered
key stream can be turned back into what was typed. Window titles often
contain project and client names. Redaction applies to events only: the
video is copied bit for bit, and anything visible on screen is still in
it.

The manifest leaves out the recording machine's name (`device_name` in
the journal) and contains no file system paths.

## manifest.json

```json
{
  "schema_version": 1,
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
  "clock": {
    "unit": "hns",
    "hns_per_second": 10000000,
    "origin": "session start; video, audio and events share this clock",
    "video_timescale": 90000,
    "video_timestamps": "session_absolute",
    "hns_to_seconds": "t_s = t_hns / 10000000",
    "hns_to_ticks": "tick = round_half_away_from_zero(t_hns * 9 / 1000)",
    "time_to_frame": "..."
  },
  "redaction": { "keys_removed": false, "titles_removed": false },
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
    "events_without_frame": 0
  },
  "files": [
    { "path": "README.md", "bytes": 4301, "sha256": "..." },
    { "path": "events.jsonl", "bytes": 15281, "sha256": "..." },
    { "path": "video/clip_0000.mp4", "bytes": 133914, "sha256": "..." }
  ]
}
```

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

## What the exporter guarantees

- **Sealed segments only.** A segment is read only if the journal has it
  in `sealed`, `uploading`, `uploaded` or `verified`. Sealed files are
  immutable, so exporting next to a running recorder is safe.
- **Verified input.** Size and SHA-256 of each segment are compared with
  the journal before the segment is used. Then the segment is parsed, and
  it must consist of whole fragments from its first byte to its last.
- **Bounded memory.** Media is copied through a 1 MiB buffer. Apart from
  that the exporter holds the sample table of one segment, eight bytes
  per frame of the clip being written (until the clip is closed and
  found to be CFR), and the events of at most two segments.
- **Atomic output.** The export is built in a hidden temporary directory
  next to `--out` and renamed into place after everything is written and
  flushed. `--out` must not exist or must be an empty directory; anything
  else is refused. A failed export leaves nothing behind.
- **Deterministic output.** No timestamps, paths, host names or
  iteration-order accidents reach the output.
- **Hostile input.** Segment parsing goes through the same capped,
  bounds-checked parser the server runs on uploads
  (`fmp4::probe_detailed`); event sidecars are limited in file size, line
  length and distinct event types. Bad bytes produce an error or a gap,
  never a panic.

Events are merged with bounded memory by relying on the recorder's
ordering: an event may arrive up to one whole segment late and is still
sorted into place. An event older than that cannot be placed without
rewriting what is already written; the export then fails and says so
instead of producing an unsorted file.

## Reading an export

```python
import json, subprocess
m = json.load(open("manifest.json"))
events = [json.loads(line) for line in open("events.jsonl")]
e = next(e for e in events if e["type"] == "mouse_button" and e["clip"] is not None)
clip = m["clips"][e["clip"]]
step = clip["frame_duration_ticks"] / m["clock"]["video_timescale"]  # cfr clips
seek = max(0.0, (e["clip_frame"] - 0.5) * step)  # half a frame early: lands on the frame
subprocess.run(["ffmpeg", "-v", "error", "-y", "-ss", f"{seek:.6f}", "-i", clip["file"],
                "-frames:v", "1", "frame.png"], check=True)
print(f"t={e['t_s']}s is frame {e['frame']} of the session, saved as frame.png")
```

For training, the usual loop is per clip: decode frames in order, and for
frame `k` take the events with `clip_frame == k` as the actions performed
while that frame was on screen.

## Not in version 1

- No per-clip seek index (`sidx` / `mfra`).
- Audio is carried inside the clips as recorded; there is no separate
  audio file or audio-to-frame table.
- One session per export. A multi-session dataset is a directory of
  exports.
