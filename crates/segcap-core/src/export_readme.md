# segcap dataset export

One recorded session of a video editor's screen, packaged for training:
what was on screen (video) and what the person did (input events), on one
shared clock. This file describes export schema version 1.

## Files

| File | What it is |
| --- | --- |
| `manifest.json` | Session facts, the clock, the list of clips and gaps, totals, and the size and SHA-256 of every other file. Read this first. |
| `events.jsonl` | Every input event of the session, one JSON object per line, sorted by time. |
| `video/clip_NNNN.mp4` | The screen recording. Each clip is one unbroken stretch of video as a fragmented MP4 (H.264, plus AAC audio if the session recorded it). |
| `video/clip_NNNN.frames.jsonl` | Only for a clip whose frames are not evenly spaced: the exact time of every frame. |

## Clips and gaps

The recorder writes video in short segments. Segments that follow each
other without a break are joined into one clip, without re-encoding. Where
a segment was lost (a crash, a deleted file, a failed checksum), the video
stops and a new clip starts after the hole. Each hole is listed under
`gaps` in the manifest with the segments it covers and, where known, its
start and length. `complete` is true only when there are no gaps and no
segment was still being recorded at export time.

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

To convert: `tick = round(t_hns * 9 / 1000)` (halves round away from
zero).

## From a time to a frame

The frame on screen at a time is the last frame that starts at or before
it. Find the clip with `start_ticks <= tick < end_ticks`. If the clip has
`"cfr": true`, its frames are evenly spaced:

    clip_frame = floor((tick - start_ticks) / frame_duration_ticks)
    frame      = first_frame + clip_frame

`clip_frame` counts frames from the start of the clip file; `frame` counts
them across the whole session, skipping nothing but the gaps. If `cfr` is
false, look the time up in the clip's `frames_file` instead (the last line
with `pts_ticks <= tick`).

You rarely need to do this yourself: every event already carries the
answer.

## Events

Each line of `events.jsonl` has:

| Field | Meaning |
| --- | --- |
| `t_hns`, `t_s` | When it happened, on the session clock. |
| `frame` | Session-wide index of the frame on screen at that moment. |
| `clip`, `clip_frame` | Which clip file that frame is in, and its index inside the file. |
| `type` | `mouse_move`, `mouse_button`, `mouse_wheel`, `key`, `focus_change` or `input_logging`. |
| other fields | Exactly as recorded: `x`, `y` (physical pixels on the virtual desktop), `button`, `down`, `delta`, `horizontal`, `vk`, `scan`, `modifiers`, `app`, `title`, `pid`, `enabled`. |

`frame`, `clip` and `clip_frame` are `null` for an event that falls where
there is no video (in a gap, or after the last frame). Events recorded
during a lost segment are not in the export at all.

An `input_logging` event with `"enabled": false` means the person paused
input logging: until the next one with `true`, the absence of events says
nothing about what they did.

## Redaction

`manifest.json` records what was removed at export time under `redaction`:

- `keys_removed`: keyboard events (`type` `key`) were dropped.
- `titles_removed`: window titles were replaced by empty strings. The
  application name (`app`) is kept.

Key events hold key codes, not text, but an ordered stream of key codes
can be turned back into what was typed. Treat an export with keys as
sensitive as the video itself.

## Loading it

Python, standard library plus the `ffmpeg` command. This saves the frame
that was on screen at the first mouse click:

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

`-ss` before `-i` counts from the start of the clip file, which is why the
snippet seeks by `clip_frame` and not by `t_s`. Decoders that address
frames by number can use `clip_frame` directly; decoders that address
them by timestamp can use `t_s`, since the timestamps in the file are
session times.

## Checking integrity

`files` in the manifest lists the byte size and SHA-256 of every file
except the manifest itself. The clips are plain fragmented MP4:
`ffprobe -count_frames -show_streams video/clip_0000.mp4` should report
the clip's `frame_count` as `nb_read_frames` of the video stream.
