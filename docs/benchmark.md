# Overhead benchmark

segcap is meant to run all day on a video editor's machine without being
noticed. `segcap-bench` measures what recording actually costs: it samples
the machine for N seconds without the recorder (the baseline), then for N
seconds with the recorder running, and prints the two side by side.

It runs on Windows only. On other platforms the binary says so and exits
with a non-zero code; the aggregation and report code is still built and
unit tested there.

## Running it on a real machine

Build once, in release mode:

```powershell
cargo build --release -p segcap-capture --bins
```

### During a real editing session (the number that matters)

Open your editor and work as you normally would (scrub the timeline, play
back, start an export), then run this from a terminal on the same machine:

```powershell
target\release\segcap-bench.exe --seconds 120 --fps 60 --encoder hw --load none --out bench-4k60-edit
```

- The recorder captures the primary monitor at its native resolution, so a
  4K display gives a 4K60 run. The report states the resolution it used.
- `--encoder hw` insists on a hardware encoder (NVENC on an NVIDIA card). If
  none can be configured the run fails instead of quietly falling back to
  the CPU. Use `--encoder auto` to accept the fallback; the report always
  names the encoder that was used and whether it is hardware.
- `--load none` records whatever is on screen. The two phases are only
  comparable if you do roughly the same thing in both: for example, play the
  same stretch of timeline during the first two minutes and again during the
  second two. A baseline taken while idle and a recording taken during an
  export measures the export, not segcap.
- Nothing is uploaded. The recording goes to `<out>\recording-<pid>` and is
  deleted at the end unless you pass `--keep`.

### Synthetic run (repeatable, for comparing machines or builds)

```powershell
target\release\segcap-bench.exe --seconds 60 --fps 60 --encoder hw --load ui --out bench-4k60-ui
target\release\segcap-bench.exe --seconds 60 --fps 60 --encoder hw --load cpu --out bench-4k60-cpu
```

- `--load ui` covers the primary monitor with a borderless animated window
  (a moving gradient, sweeping bars, scrolling text) redrawn once per
  compositor frame, so the encoder has real motion to encode and the content
  is the same in every run. Click the window to close it early.
- `--load cpu` adds worker threads (half the logical processors, busy 10 ms
  out of every 20 ms) to stand in for an export running in the background.
- The load runs in a child process during both phases. Close other
  applications first: anything else that is busy lands in both columns and
  adds noise.
- The load child ends when the benchmark tells it to. If its window loop
  does not return within 2 seconds of that (or the benchmark died and
  the child outlived its time limit), a watchdog prints one line to stderr
  and ends the process with exit code 3. The benchmark does not use the
  child's exit code, so a forced end changes no measurement.

### Options

| Option | Default | Meaning |
| --- | --- | --- |
| `--seconds N` | required | Length of each phase. The whole run takes a little over 2 N seconds. |
| `--fps N` | 60 | Recording frame rate. |
| `--encoder auto\|hw\|sw` | auto | Encoder preference, as for `segcap-rec record`. |
| `--load none\|ui\|cpu` | none | Synthetic workload, see above. |
| `--out DIR` | `segcap-bench-out` | Receives `bench.json` and `bench.md`. |
| `--json` | off | Print the JSON object on stdout instead of the table. |
| `--keep` | off | Keep the recorded segments. |
| `--interval-ms N` | 500 | Sampling interval. |
| `--no-audio`, `--no-input` | off | Turn off system audio capture or the input event log. Both are on by default because the product records them by default. |

By default the recorder logs input events (key codes, mouse activity,
window titles) into the recording, exactly as the product does. The
recording is deleted when the run ends; if you pass `--keep`, that log stays
on disk with the segments.

Exit codes: 0 on success, 2 if the recorder failed (could not start, hit an
error, or sealed no segment), 3 if more than half of the frames were
redacted (see below), 1 for anything else (bad arguments, output
directory not writable, interrupted with Ctrl+C, not Windows). There is no
performance threshold: a slow result is still a successful run.

The recorder leaves out what must not be recorded (see
[privacy.md](privacy.md)): while a program on the never-recorded list is
in front, or no window that it can name, it encodes black frames. Those
cost next to nothing, so a run that consists of them says nothing about
recording a screen. The report counts them ("Frames redacted"). When they
are more than half of the encoded frames the benchmark prints why, writes
no `bench.json` and no `bench.md`, and exits with code 3. Run it with an
ordinary window in front. (The window of `--load ui` does not count: it
is shown without being activated, so that it does not take the keyboard
away from whatever is in front.)

## Reading the table

```text
Metric                    Baseline (mean)  Recording (mean)      Delta  Recording p95  Recording max
```

Every row is sampled at a fixed interval (500 ms unless changed). Rates are
computed over each interval; mean, p95 and max are taken over the samples of
a phase. Delta is the recording mean minus the baseline mean.

| Row | What it tells you |
| --- | --- |
| System CPU | Share of all logical processors that were busy, everything on the machine included. |
| segcap-bench process CPU | CPU used by the benchmark process, as a share of all logical processors. The recorder runs inside it and the synthetic load does not, so the delta is the recorder's CPU cost (capture, colour conversion, encoding if software, muxing, hooks). The baseline is the cost of the sampler. On a 16 thread CPU, 6.25 % is one full thread. |
| Available memory | Physical memory the system reports as available. A negative delta is memory that went away while recording. Other applications move this number too. |
| segcap-bench working set | Memory of the benchmark process; the delta is the recorder's footprint. |
| GPU, busiest engine | The most loaded GPU engine on any adapter. |
| GPU, 3D engine | The 3D engine: the compositor, the editor's viewport, and segcap's colour conversion. |
| GPU, video encode engine | The hardware encoder. This is where NVENC work normally shows up; the delta is the encoder load segcap adds. An editor exporting with NVENC uses the same engine. |
| segcap-bench writes | Bytes per second the recorder wrote (segments, event logs, journal). |
| System disk writes | Bytes per second written to all physical disks by all processes. |
| Synthetic UI frame rate | Frames per second the animated window managed to present (`--load ui` and `cpu`). If this drops while recording, a foreground application would be slowed down too. |
| Synthetic CPU work rate | Work completed by the synthetic worker threads (`--load cpu`). If this drops while recording, an export would take longer by about that fraction. |

A cell that says `unavailable` was not measured, and the "Not measured"
section gives the reason. Nothing is estimated or filled in. The GPU rows
are best effort: they need the `GPU Engine` performance counters, which
exist on Windows 10 version 1709 and later with a WDDM 2.x driver, and a
driver that reports a video encode engine. A single sample can also miss
the GPU rows when Windows reports the counter data as invalid for that
interval; the JSON gives the number of samples behind every figure.

Below the table, the recorder section reports what the recorder did during
the recording phase:

- Capture method, encoder name and whether it is hardware, resolution.
- Frame rate achieved against the target. "Slots skipped" counts frames the
  pipeline could not produce in time: on a healthy run it is 0. "Frames
  duplicated" is normal whenever the screen does not change. "Frames
  dropped" counts captured frames that were superseded by a newer one before
  their slot, which is normal when the display refreshes faster than the
  recording frame rate.
- Encode latency (p50, p95, max): the time from handing a frame to the
  encoder until its compressed frame came out. It covers the whole
  recording, and the percentiles are rounded up to 0.1 ms. It does not
  include capture or colour conversion.
- Encoded video size, average bitrate, segments sealed and bytes on disk.
  The "default target" next to the bitrate is the recorder's default for the
  recorded size and frame rate, computed by the benchmark. It is not read
  back from the encoder.

What good looks like on a machine with a hardware encoder: frame rate at the
target, zero skipped slots, a process CPU delta of a few percent of one
core, a visible but modest video encode engine load, and no measurable drop
in the synthetic frame rate or work rate. Treat differences smaller than
the run to run variation as noise: run the same command twice before
drawing conclusions.

`bench.md` contains the same tables plus the machine facts (CPU model,
logical processors, RAM, GPUs, OS build, primary display resolution and
refresh rate) and the method for every row, ready to paste into a README or
an issue. `bench.json` has every figure with min, p50, p95, max and sample
counts.

## What the CI baseline does and does not tell you

The `capture-windows` job runs

```powershell
segcap-bench --seconds 20 --fps 30 --encoder sw --load ui --out $RUNNER_TEMP/segcap-ci/bench
```

on a GitHub hosted `windows-latest` runner, appends `bench.md` to the job
summary and uploads it with the `capture-windows` artifact.

What it tells you:

- The benchmark and the whole pipeline still work end to end on a real
  Windows session, and whether the recorder holds its frame rate there.
- A rough software-encoder figure (CPU encoding at 1024x768 and 30 fps) and
  how it moves over time. A large jump between two commits is worth a look.

What it does not tell you:

- Anything about a hardware encoder. The runner has no GPU: encoding and
  colour conversion both run on the CPU, which is the worst case and not the
  configuration the product is meant for. The GPU rows are `unavailable`
  there.
- Anything about 4K60. The runner's display is 1024x768.
- Anything precise. Hosted runners are shared virtual machines with a few
  cores; the same commit can differ noticeably between runs. That is why the
  job fails only if the recorder itself fails, never on a number.
- Anything about audio capture cost: the runner has no audio device, so no
  audio track is recorded.

The promise "segcap does not slow down your editing machine" can only be
checked on that kind of machine. Run the commands at the top of this page on
it and keep the `bench.md` files.

## Is the benchmark a gate?

No, and that is a decision, not a placeholder. In `capture-windows` the
benchmark step keeps `continue-on-error`:

- A number never fails it, here or later: a hosted runner is a shared
  virtual machine without a GPU, so its figures are the software-encoder
  worst case at 1024x768 and move between identical runs. A threshold
  would fail at random or be too loose to mean anything.
- Whether it runs at all depends on a window of ours taking the
  foreground on the runner (otherwise the recorder writes black frames and
  the benchmark refuses to report, exit code 3). That is the same
  condition as for the redaction step, and outside the code's control.
- A failed run is not silent: the step after it puts a `NOT CHECKED`
  warning on the run and in the job summary, saying that nothing about
  recording overhead was measured.

Once the step has passed on ten consecutive runs on main,
`continue-on-error` goes, so that a benchmark that stops working (crashes,
refuses to sample) fails the job. The figures themselves stay
informational; the numbers that matter come from a real editing machine
(the commands at the top of this page).

