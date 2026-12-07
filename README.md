# segcap

segcap records a Windows PC's screen, sound and input for hours at a
time and gets every second of it to a server, intact or accounted for.
The recorder captures one monitor at its native size, reduced only to
fit 4096x2304 and the H.264 level 5.2 rate (3840x2160 at 60 fps fits),
at 30 fps by default in the tray app (15, 24, 30 or 60 can be chosen;
with only a software encoder it limits itself to 1080p30), encodes
H.264 and AAC, and cuts
the stream into fragmented MP4 segments of about 4 seconds by default
(the length is a setting). A SQLite
journal records every segment's state, so after a crash or power loss
the unsealed tail is salvaged to its last whole fragment or marked lost,
never dropped silently. The uploader sends each segment straight to
S3-compatible object storage through presigned multipart URLs and
resumes an interrupted upload under the same upload id. The server
verifies every segment (size, SHA-256, a full MP4 scan, the events
file), advances the session's processed watermark (the number of
leading segments that are final) and serves that prefix as an
append-only HLS playlist to the dashboard. A storage job removes what
nothing needs any more and applies retention, and `segcap-sim export`
packages a session as a training dataset.

**Status.** The server, the uploader, the segmenter, journal and crash
recovery and the recorder engine are tested in CI on Linux and Windows;
the dashboard and recorder UI unit tests run on Linux. The end-to-end and chaos scenarios run on Linux for
every change and nightly on Windows with the real recorder; native
capture also runs on a hosted Windows runner with the software encoder
for every change. The installed app was also run on a Windows 11 laptop
(see "Checked on a Windows PC"). Not measured or not run yet: recording
overhead with a hardware encoder (see "Measurements") and the rest of
the tray app behaviours listed in
[app/README.md, "To verify on Windows"](app/README.md#to-verify-on-windows).

## Interface

[![Demo: the recorder window and the dashboard on simulated data](docs/media/segcap-demo.gif)](docs/media/segcap-demo.mp4)

A demo on simulated data: the recorder window and the dashboard running
in a browser on their built-in sample data, not a recording of a real
Windows session. The loop above is a highlight; the full walkthrough
(79 s) is [docs/media/segcap-demo.mp4](docs/media/segcap-demo.mp4), and
[docs/media/README.md](docs/media/README.md) says how to record it again.

The web dashboard (`dashboard/`) shows every session at true time scale:
one cell per segment, lost time as a hatched gap, crash recovery marked in
amber, with input activity and the focused app in lanes underneath. Open it
with `?demo=1` to explore a sample dataset without a server.

![Session view with a lost segment and a crash-recovered final segment](docs/screenshots/dashboard-session.png)

The recorder (`app/`) is a small Tauri window and tray icon.

![Recorder window while recording, after a crash recovery](docs/screenshots/recorder-dark.png)

Design notes: [`docs/design.md`](docs/design.md). What the server keeps in
object storage, how it is cleaned up and what it costs:
[`docs/storage.md`](docs/storage.md).

What the recorder leaves out while it records (keys typed into password
fields, programs on a never-recorded list, the lock screen), and where
that falls short: [`docs/privacy.md`](docs/privacy.md).

Which recorded time is accepted, which is not and why, and what those
signals can and cannot show: [`docs/ledger.md`](docs/ledger.md).
Deleting a session or a device's data on request is described in
`docs/storage.md` ("Deletion").

## Architecture

```
Windows PC                                         Server (any number of instances)
+----------------------------------------+         +--------------------------------+
| tray app (app/, Tauri v2)              |  HTTPS  | segcap-server (server/, Axum)  |
|  recorder (crates/segcap-capture)      | ------> |  ingest API, presigned URLs    |
|   WGC capture, Media Foundation H.264, |  JSON   |  verification workers          |
|   WASAPI audio, input hooks, redaction |         |  watermark, HLS playlists      |
|  segmenter + journal (segcap-core)     |         |  storage job, ledger, deletion |
|   fMP4 segments of about 4 s, SQLite   |         +---------------+----------------+
|   journal, crash recovery              |                         |
|  uploader (crates/segcap-uploader)     |   presigned PUTs        | Postgres: rows, job queue,
|   resumable multipart, two lanes,      | ------------------+     | LISTEN/NOTIFY for long polls
|   follows the server's watermark       |                   v     v
+----------------------------------------+         +--------------------------------+
                                                   | S3-compatible object storage   |
Dashboard (dashboard/, TypeScript, Vite)  <------  | uploads/, verified/            |
 sessions at true time scale, HLS player   viewer  +--------------------------------+
```

1. The recorder captures one monitor, encodes H.264 and AAC, and cuts the
   stream into fragmented MP4 segments that each start on a keyframe and
   carry their own init section, about 4 seconds long by default
   ([capture.md](docs/capture.md)). Each segment's input events go to a
   sibling `.events.jsonl` file. A SQLite journal records every segment's
   state; after a crash, recovery salvages the unsealed tail to its last
   whole fragment or marks it lost, never both and never silently.
2. The uploader reads the journal, registers the session, and uploads each
   segment straight to object storage through presigned multipart URLs,
   resuming an interrupted upload under the same upload id. The session
   being recorded has a lane of its own, newest segment first, so a
   backlog never delays it.
3. The server verifies every uploaded segment (size, SHA-256, a full MP4
   scan, the events file), copies it to `verified/`, and advances the
   session's processed watermark: the number of leading segments that are
   final. Long polls on the watermark wake through Postgres `NOTIFY`, on
   any instance. The HLS playlist lists exactly that prefix, append-only,
   with lost segments as gaps ([api.md](docs/api.md)).
4. The dashboard shows sessions, devices and the ledger of accepted time,
   and plays a session from its playlist. A storage job reconciles the
   bucket with the rows and applies retention ([storage.md](docs/storage.md)).

How it is tested, layer by layer, and how to run each layer:
[`docs/testing.md`](docs/testing.md).

## Getting started

### Prerequisites

- Rust: `rustup` installs the toolchain pinned in `rust-toolchain.toml`
  on the first `cargo` command.
- Postgres 13 or newer, with a role that may create databases (the tests
  create one per test). For example:

  ```sh
  sudo -u postgres psql -c "CREATE ROLE segcap LOGIN SUPERUSER PASSWORD 'segcap'" \
                        -c "CREATE DATABASE segcap OWNER segcap"
  ```

- Node 22 for the dashboard and the recorder UI (the recorder UI tests
  need 22.18 or newer).
- Python 3 for the end-to-end harness, and `ffmpeg` and `ffprobe` on
  `PATH`: tests that need them fall back to checked-in fixtures or say
  what they did not check.
- Windows 10 version 1903 or newer for the real recorder and the
  installer. Everything else builds and runs on Linux.

### Run the server locally

The server needs Postgres and an S3-compatible bucket. For local work,
`segcap-e2e store` serves one over a directory (it is the store the
end-to-end tests use, not something to deploy). Migrations run when the
server starts.

```sh
cargo build --release -p segcap-server -p segcap-core -p segcap-e2e --bins
(cd dashboard && npm ci && npm run build)    # so the server can serve it at /

# terminal 1: local object store on 127.0.0.1:9100
target/release/segcap-e2e store --dir target/local-store --bucket segcap

# terminal 2: the server on 127.0.0.1:8080
export DATABASE_URL=postgres://segcap:segcap@localhost/segcap
export S3_ENDPOINT=http://127.0.0.1:9100 S3_BUCKET=segcap S3_REGION=us-east-1 S3_FORCE_PATH_STYLE=true
export S3_ACCESS_KEY_ID=segcap-e2e-access S3_SECRET_ACCESS_KEY=segcap-e2e-secret
export SEGCAP_ENROLL_KEY=local-enroll-key-0123456789 SEGCAP_VIEWER_TOKEN=local-viewer-token-0123456789
export SEGCAP_BIND=127.0.0.1:8080 SEGCAP_DASHBOARD_DIR=dashboard/dist
target/release/segcap-server

curl http://127.0.0.1:8080/readyz    # {"bucket":"ok","postgres":"ok","ready":true}
```

Every setting, and a real deployment on a cloud bucket and a managed
Postgres: [`docs/deploy.md`](docs/deploy.md) and
[`.env.example`](.env.example).

### Record and upload without Windows

`segcap-sim` is the recorder without capture hardware: it runs an H.264
(and optional AAC) file through the real segmenter, journal and
recovery. `segcap-e2e upload` runs the product's uploader over the
recorder's data directory, as the tray app does. With the server above
running:

```sh
# enrol a device; the answer carries its token
curl -s -X POST http://127.0.0.1:8080/v1/devices \
  -H "Authorization: Bearer local-enroll-key-0123456789" \
  -H "Content-Type: application/json" -d '{"name":"dev-pc","os_version":"linux"}'
export SEGCAP_E2E_DEVICE_TOKEN=<token from the answer>

target/release/segcap-sim record --data-dir target/local-rec --segment-secs 2 \
  --h264 crates/segcap-core/tests/fixtures/testsrc2_160x90_30fps_10s.h264 \
  --aac crates/segcap-core/tests/fixtures/sine440_22050_mono_10s.aac
target/release/segcap-e2e upload --data-dir target/local-rec --server http://127.0.0.1:8080
```

The uploader prints a JSON line of statistics as it goes; stop it with
Ctrl-C once `verified_segments` reaches the number of segments. Then
open http://127.0.0.1:8080/ and sign in with the viewer token to watch
the session. `segcap-sim record --realtime --loop-secs 60` paces the
file like a live encoder, so the session grows while you watch, and
`segcap-sim export` turns a session into a dataset
([`docs/dataset.md`](docs/dataset.md)).

### Run the dashboard

```sh
cd dashboard
npm ci
npm run dev      # http://localhost:5173, proxies /v1 to the server on 127.0.0.1:8080
```

Open http://localhost:5173/?demo=1 to use the in-repo sample dataset
with no server. More in [`dashboard/README.md`](dashboard/README.md).

### Build the recorder app

```sh
cd app
npm ci
npm run dev                                   # window UI in a browser, simulated recorder: http://localhost:1420/?demo=1
npm run tauri dev -- --features mock-engine   # the app with the simulated recorder
npm run tauri build                           # Windows: NSIS installer
```

The app's own Cargo workspace is `app/src-tauri`; on Linux it needs the
WebView libraries listed in [`app/README.md`](app/README.md), which
describes the engine, every behaviour and what is left to check on
Windows. On Windows, `segcap-rec` records the desktop from the command
line: `cargo build --release -p segcap-capture --bins`, then
`target\release\segcap-rec.exe record --data-dir <dir> --seconds 20`.

### End-to-end harness

`scripts/e2e/segcap_e2e.py` starts the store, the server, a recorder
and the uploader as separate processes, kills them in various ways and
judges the result from the outside only:

```sh
cargo build --release -p segcap-server -p segcap-core -p segcap-e2e --bins
export TEST_DATABASE_URL=postgres://segcap:segcap@localhost/segcap
python3 scripts/e2e/segcap_e2e.py happy --recorder sim     # one scenario
python3 scripts/e2e/segcap_e2e.py all --recorder sim       # happy path and chaos
```

Logs, fetched media and `summary.md` go to `target/e2e`. The scenarios
and what each one proves are in [`docs/testing.md`](docs/testing.md).

### Run the tests

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
CI=true TEST_DATABASE_URL=postgres://segcap:segcap@localhost/segcap cargo test --workspace
(cd app/src-tauri && cargo test --locked --workspace)
(cd dashboard && npm ci && npm run typecheck && npm test && npm run build)
(cd app && npm ci && npm test && npm run build)
```

Without `TEST_DATABASE_URL` the tests that need Postgres are skipped;
with `CI=true` a missing database fails them instead. Every test layer,
the CI job that runs it and how to run it locally:
[`docs/testing.md`](docs/testing.md).

## Repository layout

| Path | What it is |
| --- | --- |
| `crates/segcap-capture` | The Windows recording pipeline (screen, audio, input, redaction) and the `segcap-rec` and `segcap-bench` binaries |
| `crates/segcap-core` | Platform-neutral core: segmenter, fMP4 writer and parser, SQLite journal, crash recovery, dataset export, and the `segcap-sim` binary |
| `crates/segcap-uploader` | The resumable uploader and the API client the recorder uses |
| `server/` | `segcap-server` (Axum, Postgres, S3): ingest API, verification, watermark, playlists, storage job, ledger, deletion; migrations in `server/migrations` |
| `dashboard/` | The web dashboard (TypeScript, Vite, hls.js), served by the server at `/` |
| `app/` | The Tauri v2 tray app: window UI in `app/ui`, Rust shell in `app/src-tauri` (`segcap-app`), engine in `app/src-tauri/engine` (`segcap-app-engine`) |
| `tools/segcap-e2e` | Test helpers, never shipped: a local S3-compatible store with faults, an uploader process and a load generator |
| `scripts/` | The end-to-end harness (`e2e/`), CI checks (`ci/`), release helpers (`release/`), the Windows capture checks (`ci-*.ps1`) and the ledger's fraud run |
| `tests/a11y` | Accessibility checks of the built dashboard and recorder UI (axe-core in Chromium) |
| `design/` | `tokens.css`, the design tokens the dashboard and the recorder UI share |
| `docs/` | Reference documents, listed below |
| `.github/workflows` | `ci.yml` (every pull request, and every push to main through `release.yml`), `nightly.yml`, `release.yml`, `rollout.yml` (rollout percentage, halt and supported floor), `runner-probe.yml` (what a hosted Windows runner can capture) |

## Documentation

| Document | What it covers |
| --- | --- |
| [`docs/api.md`](docs/api.md) | The HTTP API between recorder, server and dashboard: auth, endpoints, segment states, limits, response shapes |
| [`docs/capture.md`](docs/capture.md) | What a session contains, how it ends, gaps in the video, automatic restart and encoder selection |
| [`docs/privacy.md`](docs/privacy.md) | What the recorder leaves out (password fields, blocked programs, the lock screen) and the limits of that |
| [`docs/storage.md`](docs/storage.md) | What is kept in object storage, the storage job, retention, deletion and cost |
| [`docs/ledger.md`](docs/ledger.md) | Which recorded time is accepted, the signals behind it and their limits |
| [`docs/dataset.md`](docs/dataset.md) | The dataset export format (`segcap-sim export`) |
| [`docs/deploy.md`](docs/deploy.md) | Deploying the server: storage, Postgres, secrets, limits, upgrades, scaling |
| [`docs/testing.md`](docs/testing.md) | Every test layer, its CI job and how to run it |
| [`docs/benchmark.md`](docs/benchmark.md) | How recording overhead is measured with `segcap-bench` |
| [`docs/release.md`](docs/release.md) | Release channels, signing, self-update, staged rollout and rollback |
| [`docs/design.md`](docs/design.md) | Interface design of the dashboard and the recorder window |

Component guides: [`app/README.md`](app/README.md) (the recorder app)
and [`dashboard/README.md`](dashboard/README.md).

## Measurements

Only numbers that were measured are here. Recording overhead can only be
measured on Windows, on the kind of machine the recorder is for. No run
with a hardware encoder has been recorded, so those rows say "not
measured"; the CI runner row is the only overhead measurement. How to
take the others: [`docs/benchmark.md`](docs/benchmark.md).

Recorder overhead (`segcap-bench`):

| Configuration | Recorder CPU | Recorder memory | Video encode engine | Frame rate held | Encode latency p95 |
| --- | --- | --- | --- | --- | --- |
| 4K60, hardware encoder (NVENC), during real editing | not measured | not measured | not measured | not measured | not measured |
| 4K60, hardware encoder, synthetic UI load | not measured | not measured | not measured | not measured | not measured |
| 1024x768 at 30 fps, software encoder (CI runner, no GPU) | 13.8 % mean (+13.8 % over baseline), 18.7 % p95, of 4 logical processors | +75 MB working set (95 MB recording, 20 MB baseline) | not available | 29.95 of 30 fps | 5.8 ms |

The CI runner row is from the `capture-windows` job's overhead
benchmark at commit `bf250b7` (`segcap-bench --seconds 20 --fps 30
--encoder sw --load ui`, on a hosted runner with an AMD EPYC 9V74, 4
logical processors, 16 GB, no GPU, display 1024x768 at 64 Hz). Shared runners
vary from run to run, so it shows the order of magnitude of a software
run, not what the hardware encoder costs; every CI run's numbers are in
its summary.

Server ingest (`scripts/e2e/segcap_e2e.py load`, measured at commit
`a8a43dc`, release build, two server instances on one Postgres, the
store a local directory, all on one Linux machine with 4 virtual CPUs and
15 GB of memory; segments of 2 s at 640x360, about 230 KB each):

| Load | Segments verified | Throughput | Upload to verified, p50 / p95 | Slowest API request, p95 | Server memory, peak |
| --- | --- | --- | --- | --- | --- |
| 8 devices, 3 sessions each, 5 segments each | 120 of 120 | 46 segments/s | 0.41 s / 0.59 s | 26 ms (start upload) | 22 MB per instance |
| 32 devices, 4 sessions each, 6 segments each | 768 of 768 | 51 segments/s (12 MB/s) | 1.9 s / 3.3 s | 78 ms (complete upload) | 25 MB per instance |

No request failed in either run. The figures vary from run to run on
the same machine, the latencies most, since they depend on what else the
machine is doing; rerun the command for numbers of your own. These say
that nothing breaks under concurrency and how the pieces behave relative
to each other, not what a deployment can carry: the uploads, the store,
both servers, Postgres and the load generator shared four CPUs. The
server's API answers stayed fast; the time to verified grew with the
queue, because verification reads and checks every byte (2 workers per
instance here).

## Checked on a Windows PC

The installed app was run by hand on one laptop: Windows 11 (build
26200), an Intel Core i7-13620H with 16 logical processors, the
integrated Intel GPU driving a 1080p 144 Hz panel, recording 1080p at
60 fps with the Intel hardware encoder. These were builds of `main`
from before the fixes listed below. What passed:

- Building, the test suites and the NSIS installer; installing a newer
  build over an older one, with the settings kept.
- Recording with system audio; the segcap window is left out of the
  video.
- Closing and reopening the window while recording, and launching
  segcap a second time while it runs.
- A blocked program (Calculator) is blacked out while it is in front.
- A Windows restart while recording: every segment (15 of 15) was
  sealed, segcap started by itself after sign-in and resumed recording.
- Standby while recording: every segment (220 of 220) was sealed with
  the reason "suspend", and a new session started about two seconds
  after waking, linked to the one before.

What it found, each fixed since with a test: the restart was recorded
as a stop by the user; the session after a restart was not linked to
the one before; short holes in the video timeline (0.03 to 0.1 s) were
not declared; and the "Record without a server" choice was not kept, so
a reinstall asked again. Still open: opening the segcap window can stall
capture for about 2.3 s.

Not run on that laptop: the overhead benchmark, a 4K display, the
NVIDIA encoder (its GPU drives no display there), and a full shutdown.
Switching between windows and Store apps is checked by the
`capture-windows` CI job instead.

## Scale

- **Uploads do not pass through the server.** The recorder sends segment
  bytes straight to object storage with presigned URLs; the server handles
  a few small requests per segment (start, complete, a heartbeat, long
  polls), so its request load grows with segments per second, not bytes.
  One recording device produces one segment every 4 s by default.
- **Verification is where the bytes are.** Each segment is read back from
  storage, hashed and scanned in full, so verification bandwidth equals
  ingest bandwidth: a 4K60 device at the default bitrate is about
  4.35 MB/s ([storage.md](docs/storage.md), "Worked example: 4K60"), and
  a hundred such devices need about 435 MB/s of reading and hashing.
  Add instances, or raise `SEGCAP_VERIFY_WORKERS` (default 2 per
  instance); the queue is shared through Postgres with
  `FOR UPDATE SKIP LOCKED` and leases, so any number of instances work it
  without doing a segment twice (`docs/deploy.md`, "Scaling and
  operations").
- **Instances are interchangeable.** Long polls wake through Postgres
  `NOTIFY` on whichever instance holds them; the end-to-end tests kill an
  instance mid-recording and add another on the same database.
- **Postgres** holds one row per segment and the job queue; each instance
  keeps at most 16 connections, and a waiting long poll holds none. The
  storage job's lock needs a session-mode connection
  ([storage.md](docs/storage.md), "Limitations").
- **Storage grows fast.** At the 4K60 default bitrate a device records
  about 125 GB per 8 hour day; retention (`SEGCAP_RETENTION_VIDEO_DAYS`)
  is what bounds the bucket.

## Known limitations

- **The recorder is Windows only** (Windows Graphics Capture, Media
  Foundation, WASAPI). Other platforms run the server, the dashboard and
  `segcap-sim`, which feeds the same segmenter, journal and recovery from
  a file.
- **Recording overhead is not measured** on a machine with a
  hardware encoder (see "Measurements"). The CI benchmark runs on a
  hosted runner without a GPU and never gates.
- **Opening the segcap window can stall capture for about 2.3 s** (seen
  on a laptop; see "Checked on a Windows PC").
- **Redaction has limits.** A blocked program is hidden only while it
  is the foreground window (the recorder does not mask single windows),
  the audio track is the system mix and cannot leave out one program,
  and rules go by file name. All of them are listed in
  [`docs/privacy.md`](docs/privacy.md), "Known limitations".
- **Not tested against a cloud object store or a managed Postgres.**
  Every test runs against a local S3-compatible store and a local
  Postgres; listing pagination and timestamps of a real service are not
  exercised ([`docs/storage.md`](docs/storage.md), "Limitations").
- **The end-to-end runs on Linux use a file in place of the screen.**
  Screen capture and encoding are covered by the Windows capture job and
  the nightly runs with the real recorder, which report anything the
  hosted runner does not allow (a window that cannot take the
  foreground) as not checked.
- **One dependency advisory is accepted**, with its reason in
  `deny.toml`: chrono is unmaintained.
- **The load test is a smoke test** on one machine, not a capacity
  figure.

## Releases

The recorder ships on three channels (canary, dev, stable) with signed
self-update, staged rollout and a halt switch. How releases are cut,
verified and rolled back: [`docs/release.md`](docs/release.md).
