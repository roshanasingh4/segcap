# Demo video

`segcap-demo.mp4` (about 79 s, 1280x800, H.264) and `segcap-demo.gif`
(a 17 s highlight loop, 800 px wide, 10 fps) show the recorder window
and the web dashboard running in a browser on simulated data. They are
not a recording of a real Windows session: the recorder is the browser
preview of `app/ui` (`app/ui/src/preview.ts`, which mirrors the
simulated engine and says "Simulated recorder" in the window), and the
dashboard runs with `?demo=1` on its in-repo sample dataset
(`dashboard/src/api/demo.ts`). Dataset export (`segcap-sim export`) is
a command-line step, so the video names it on a card instead of
showing it.

What is shown, in order: first-run enrollment, starting a recording
with segments sealing and uploading, a recording with a program from
the never-recorded list in front, settings (frame rate, the
never-recorded list, start with Windows, resume after a restart),
stopping, the sessions list, a crash-interrupted session on the
timeline (lost segment, recovered segment), a session still recording
(verification and upload counts), and the devices table.

## Regenerating

The video is recorded by `scripts/demo/record-demo.mjs`, which drives
both UIs with Playwright inside `scripts/demo/stage.html` (title cards
and captions, styled with `design/tokens.css` as described in
`docs/design.md`), captures frames in real time and encodes them with
ffmpeg.

```sh
(cd app && npm ci)
(cd dashboard && npm ci)
node scripts/demo/record-demo.mjs        # writes docs/media/segcap-demo.{mp4,gif}
node scripts/demo/record-demo.mjs --out /tmp/demo   # elsewhere (relative to the current directory)
```

Needs Node 22, Playwright with Chromium (`require("playwright")` must
resolve, for example with `NODE_PATH` pointing at a global install),
and `ffmpeg` on `PATH`. The script starts the two Vite dev servers on
ports 1420 and 5173 if they are not running, and serves the stage page
on 127.0.0.1:4317. Set `KEEP_FRAMES=1` to keep the captured frames.
Times and dates in the sample data follow the clock of the machine
that records, so each run differs slightly.
