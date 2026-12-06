# segcap

segcap records a Windows PC's screen, sound and input for hours at a
time and gets every second of it to a server, intact or accounted for.
The recorder captures one monitor at its native size (up to 4096x2304,
so 4K included) at 60 fps by default, encodes H.264 and AAC, and cuts
the stream into fragmented MP4 segments of about 4 seconds. A SQLite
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
recovery and the dashboard and recorder UI logic are tested in CI on
Linux and Windows. The end-to-end and chaos scenarios run on Linux for
every change and nightly on Windows with the real recorder; native
capture also runs on a hosted Windows runner with the software encoder
for every change. Still needing a real Windows machine: recording overhead
with a hardware encoder (see "Measurements") and the tray app
behaviours listed in
[app/README.md, "To verify on Windows"](app/README.md#to-verify-on-windows).

## Interface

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

## Measurements

Only numbers that were measured are here. Recording overhead can only be
measured on Windows, on the kind of machine the recorder is for; until
such a run is recorded those rows say so. How to take them:
[`docs/benchmark.md`](docs/benchmark.md).

Recorder overhead (`segcap-bench`):

| Configuration | Recorder CPU | Recorder memory | Video encode engine | Frame rate held | Encode latency p95 |
| --- | --- | --- | --- | --- | --- |
| 4K60, hardware encoder (NVENC), during real editing | pending (Windows run) | pending (Windows run) | pending (Windows run) | pending (Windows run) | pending (Windows run) |
| 4K60, hardware encoder, synthetic UI load | pending (Windows run) | pending (Windows run) | pending (Windows run) | pending (Windows run) | pending (Windows run) |
| 1024x768 at 30 fps, software encoder (CI runner, no GPU) | pending (Windows run) | pending (Windows run) | not available | pending (Windows run) | pending (Windows run) |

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
- **Recording overhead is not measured yet** on a machine with a
  hardware encoder (see "Measurements"). The CI benchmark runs on a
  hosted runner without a GPU and never gates.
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
