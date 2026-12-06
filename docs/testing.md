# Testing

segcap is tested in layers, from functions to the whole product as
processes. Every layer runs locally with the commands below and in CI
(`.github/workflows/ci.yml` on every pull request and, through
`release.yml`, on every push to main; `.github/workflows/nightly.yml` for
what is too slow for that).

| Layer | Where | CI job | Runs on |
| --- | --- | --- | --- |
| Unit tests | `#[cfg(test)]` modules in every crate | `rust` | Linux, Windows |
| Recorder pipeline and crash recovery | `crates/segcap-core/tests` | `rust` | Linux, Windows |
| Server integration (API, verification, storage, ledger, deletion) | `server/tests` | `rust` | Linux, Windows |
| Schema upgrades | `server/tests/migrations.rs`, `scripts/ci/check_migrations.py` | `rust`, `migrations` | Linux, Windows |
| Uploader against a real server | `crates/segcap-uploader/tests` | `rust` | Linux, Windows |
| Dashboard and recorder UI logic | `dashboard/test`, `app/ui/src/*.test.ts`, `app/src-tauri/engine` | `dashboard`, `app-shell`, `app-shell-windows` | Linux, Windows |
| Native capture on a real desktop | `scripts/ci-capture.ps1`, `scripts/ci-redaction.ps1` | `capture-windows` | Windows |
| System audio with a virtual output device | `scripts/ci-audio.ps1`, `scripts/ci/audio_tone.py` | `audio-windows` | Windows |
| Tray app driven through its icon, menu, window and shortcut | `scripts/ci-tray.ps1`, `scripts/ci/journal_state.py` | `tray-windows` | Windows |
| Overhead benchmark | `segcap-bench` ([benchmark.md](benchmark.md)) | `capture-windows` | Windows |
| End to end and chaos, as processes | `scripts/e2e/segcap_e2e.py`, `tools/segcap-e2e` | `e2e` (Linux), nightly `e2e-windows` | Linux, Windows |
| Load smoke test, two server instances | `segcap_e2e.py load` | `e2e`, nightly `soak-linux` | Linux |
| Soak (memory and handles over time) | `segcap_e2e.py soak` | nightly | Linux, Windows |
| Accessibility | `tests/a11y` | `accessibility` | Linux (Chromium) |
| Supply chain | `deny.toml`, `scripts/ci/supply_chain.sh` | `supply-chain`, nightly `supply-chain-strict` | Linux |
| Coverage report | `cargo llvm-cov` | nightly `coverage` | Linux |
| Release helpers and installer smoke test | `scripts/release` | `release.yml` (`plan`, `smoke`) | Linux, Windows |

## Prerequisites

- The Rust toolchain of `rust-toolchain.toml`.
- Postgres for every test that touches the server. Tests that need it read
  `TEST_DATABASE_URL` and are skipped without it, unless `CI=true` is set,
  in which case a missing database fails them instead of skipping. The
  role needs `CREATEDB` (each test creates and drops its own database):

  ```sh
  sudo -u postgres psql -c "CREATE ROLE segcap LOGIN SUPERUSER PASSWORD 'segcap'" \
                        -c "CREATE DATABASE segcap OWNER segcap"
  export TEST_DATABASE_URL=postgres://segcap:segcap@localhost/segcap
  ```

- `ffmpeg` and `ffprobe` on `PATH`. They are the independent judge of
  every segment the muxer writes; tests that need them fall back to
  checked-in fixtures or say what they did not check.
- Node 22 for the dashboard, the recorder UI and the accessibility checks.

## Rust: unit, pipeline, server and uploader tests

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
CI=true TEST_DATABASE_URL=postgres://segcap:segcap@localhost/segcap cargo test --workspace
```

- **Recorder** (`crates/segcap-core/tests`): `pipeline.rs` feeds real
  encoder output through the segmenter and checks every segment with the
  project's own MP4 parser and with ffprobe; `crash.rs` kills a live
  recorder process mid-segment and checks that recovery salvages or
  tombstones the tail honestly; `export.rs` checks the dataset export.
- **Server** (`server/tests`): the HTTP API against a real Postgres and an
  in-process S3-compatible store (`s3s-fs`), started per test by
  `segcap_server::testing::TestServer`. Upload, verification, the
  watermark and its long polls, HLS playlists, limits and admission, the
  storage job, the ledger, remote configuration and deletion.
- **Uploader** (`crates/segcap-uploader/tests`): the journal-driven
  uploader against a real server in-process (`e2e.rs`), the API client
  (`client.rs`), and stalled storage (`stall.rs`, no database).
- The tray app's workspace is separate:
  `cd app/src-tauri && cargo test --locked --workspace`.

## Schema upgrades

A server runs its migrations at startup. Two checks make sure a database
of the previous release upgrades:

- `scripts/ci/check_migrations.py` compares `server/migrations` with base
  revisions: no file of the base may be changed, renamed or removed (sqlx
  records each file's checksum and refuses a database whose files changed),
  and new files must be numbered after the old ones. In CI the base is the
  pull request's target branch, or on a push the commit the branch was at
  before the push (the previous commit for a new branch), plus the newest
  stable and dev release tags other than one at HEAD. A force push that
  rewrites a migration nobody has released fails the check when the
  commit before the push is still reachable from another branch or tag
  (the clone then has it and compares with it); without such a ref the
  check falls back to the previous commit.

  ```sh
  python3 scripts/ci/check_migrations.py --self-test
  python3 scripts/ci/check_migrations.py --base origin/main --release-tags
  ```

- `server/tests/migrations.rs` brings a database in every earlier schema
  (the first N migrations, for every N, none included) to the current one
  through the server's own startup, checks the recorded checksums, runs
  the migrations a second time, and serves the API. One test writes data
  as a server of the first schema did (a device and its token, a session
  with tombstones) and checks that, after the upgrade, the token still
  works, the watermark is computed for the old session, and the session
  takes a new segment, completes and is assessed by the ledger.

The server uses no sqlx query macros, so there is no offline query data
(`.sqlx`) to keep consistent.

## UI logic

```sh
(cd dashboard && npm ci && npm run typecheck && npm test && npm run build)
(cd app && npm ci && npm test && npm run build)
```

## Native capture on Windows

`scripts/ci-capture.ps1` records the real desktop with Windows Graphics
Capture and Media Foundation, kills the recorder and checks recovery;
`scripts/ci-redaction.ps1` checks that a password box and a blocklisted
window are kept out of the recording (see [privacy.md](privacy.md)). Both
say `NOT CHECKED` on the run and in its summary for anything the machine
did not allow (a window that cannot take the foreground). Run them on a
Windows machine after `cargo build --release -p segcap-capture -p segcap-core --bins`.

## System audio on Windows

`scripts/ci-audio.ps1` records with `segcap-rec` while it plays a 997 Hz
tone through the default output device, then `scripts/ci/audio_tone.py`
checks every segment with ffprobe (one AAC audio stream) and the audio
decoded by ffmpeg: sounding in at least nine of every ten quarter
seconds, the strongest frequency within 5 Hz of the tone, most of the
energy near it. A recording made first with nothing playing must be
silent. The CI job installs the Scream virtual sound card first (hosted
runners have no audio device; the download is pinned by URL and
SHA-256 in the workflow) and starts the Windows Audio service. Locally,
on a PC whose default output device plays nothing else:

```sh
cargo build --release -p segcap-capture --bin segcap-rec
pwsh scripts/ci-audio.ps1
python3 scripts/ci/audio_tone.py self-test   # the analysis alone, any platform
```

## The tray app on Windows

`scripts/ci-tray.ps1` starts a debug build of the app and drives it
through the notification area icon, the tray menu, the window and the
pause shortcut with UI Automation and synthetic mouse and key input,
checking the journal (`scripts/ci/journal_state.py`), the segments and
`settings.json` after every step. What it covers, and how it reads the
tray menu, is listed in [app/README.md](../app/README.md) under
"Covered by CI". It starts from a fresh install, so locally it needs
`-Fresh`, which deletes `%APPDATA%\segcap` and
`%LOCALAPPDATA%\segcap-data` (settings and local recordings):

```sh
(cd app && npm ci && npx tauri build --debug --no-bundle)
cargo build --release -p segcap-core --bin segcap-sim
powershell -File scripts/ci-tray.ps1 -Fresh
```

## End to end and chaos

`scripts/e2e/segcap_e2e.py` starts every part of the product as a process
of its own and judges the result only from the outside: the server's
public HTTP API, the bytes the store hands out, the recorder's local files
and ffmpeg. Nothing is mocked and no database row is read.

| Process | Binary |
| --- | --- |
| Object store | `segcap-e2e store`: S3-compatible, over a directory, with an access log and faults armed by files |
| Server | `segcap-server`, the production binary, configured by environment |
| Recorder | `segcap-rec` capturing the desktop (Windows), or `segcap-sim`: the same segmenter, journal and recovery fed from an H.264 file (any platform) |
| Uploader | `segcap-e2e upload`: the product's uploader crate over the recorder's data directory, as the tray app runs it |

```sh
cargo build --release -p segcap-server -p segcap-core -p segcap-e2e --bins
export TEST_DATABASE_URL=postgres://segcap:segcap@localhost/segcap
python3 scripts/e2e/segcap_e2e.py all --recorder sim --out target/e2e        # happy path and chaos
python3 scripts/e2e/segcap_e2e.py kill-server --recorder sim                 # one scenario
python3 scripts/e2e/segcap_e2e.py all --recorder rec --encoder sw            # Windows, real recorder
```

Each scenario gets its own database (created with `psql` when it is on
`PATH`), store directory and ports, and writes logs, the media it fetched,
sample frames and `summary.md` under `--out`. `--bin-dir target/debug`
uses a debug build.

What every scenario checks at the end, for each session: the watermark is
complete with the right state and segment count; every segment the
recorder has on disk is verified on the server with exactly its SHA-256
and size, events included; the bytes the store serves for each segment
are the verified ones; the playlist is valid, its byte ranges tile every
file and end at its size, its durations add up, lost segments are gaps;
ffmpeg decodes every segment and the playlist with the expected number of
frames and the picture is not black; and (where the scenario says so) the
dataset export is complete. While a scenario runs, a monitor polls the
watermark and the playlist: the watermark may never go back and the
playlist may never rewrite what it has served, whatever is killed.

| Scenario | What happens | What must hold |
| --- | --- | --- |
| `happy` | Record about 20 s while the uploader runs | Everything above; the server counted one verification per segment; the uploader stops with no backlog |
| `kill-recorder` | The recorder is killed hard 1.5 s into a segment and started again | Nothing sealed is lost; the unsealed tail is salvaged (marked recovered) or tombstoned, once; both sessions complete; nothing uploaded twice |
| `kill-uploader` | The uploader is killed after the first 8 MiB part of a two part segment, and started again | The upload resumes under the same upload id; no part is stored twice; fewer bytes are sent than the files hold |
| `kill-server` | The server is killed while a recording uploads, restarted, joined by a second instance on the same database, then the first one is killed for good | The uploader, never restarted, recovers by itself; long polls on the second instance wake for changes the first one made; nothing lost |
| `network-cut` | The connection between uploader and server is cut for about 20 s while recording | Nothing reaches the server meanwhile; the backlog grows on the device and reaches the server soon after the network is back; segments sealed after that are not held behind it |
| `storage-faults` | Two part uploads fail and one completed object is truncated in the store | Failed parts are sent again; verification rejects the truncated object and the uploader uploads that segment again; intact objects are not |
| `db-outage` | Postgres goes away under the running server for at least 12 s (longer than the server waits for a connection): every connection cut through a proxy, or with `--db-stop-cmd` and `--db-start-cmd` Postgres stopped and started (CI does that) | The server stays up, `/readyz` says `postgres: unavailable`, `/healthz` stays ok; afterwards `/readyz` is ready again, long polls work, the session completes; neither server nor uploader restarted |
| `storage-outage` | The store process is killed for at least 12 s while uploading, then started again on the same directory | As for `db-outage`, with `bucket: unavailable` |
| `load` | Simulated devices (8 by 3 sessions by 5 segments by default) enrol and upload at once to two server instances on one database, through the real API client. Each device enrols from an address of its own, as behind a load balancer (the server limits enrolment per address) | No request fails; every segment verified exactly once across the two instances; p95 of every request under 2 s, of upload to verified under 15 s; each server under 512 MB resident |
| `soak` | Record and upload for `--minutes` (30 by default), sampling memory and handles of recorder, uploader and server | The recorder's memory and handle count do not keep growing (medians of the last quarter against the second quarter, limits 64 MB and 100 handles); nothing dies; every segment verified |

What these scenarios cannot show: the file-replay recorder exercises the
recorder's segmenter, journal and recovery, not screen capture or the
encoder (the Windows runs do); the store is a local directory, not a cloud
service with its own latencies and consistency; the network cut is a
clean refusal, not packet loss or a slow link (the uploader's own stall
tests cover those); and the load test runs everything on one machine, so
its numbers say that nothing breaks under concurrency, not how many
devices a deployment can carry (see "Scale" in the README).

## Accessibility

`tests/a11y` loads the built dashboard (in its sample-data mode, and the
token page a viewer sees first) and the recorder window's UI (its browser
preview, `app/ui/src/preview.ts`, in every state it can show: first run,
idle, recording, crash recovery, missing files, a taken shortcut, an
update, recent sessions, settings) in Chromium through Playwright, in the
light and the dark colour scheme, and runs axe-core against WCAG 2.0, 2.1
and 2.2 at levels A and AA. Any violation, or any error thrown by a page,
fails the run.

```sh
(cd dashboard && npm ci && npm run build)
(cd app && npm ci && npm run build)
(cd tests/a11y && npm ci && npm test)          # or: node a11y.mjs dashboard
```

Playwright needs a Chromium of its own version (CI installs it with
`npx playwright install --with-deps chromium`). No trace is recorded. The
built dashboard's Content Security Policy forbids inline scripts, so the
browser context bypasses it to inject axe; nothing else about the pages
changes. Automated checks find perhaps a third of accessibility problems:
keyboard order, focus handling and screen reader wording still need a
person.

## Supply chain

```sh
cargo install --locked cargo-deny cargo-audit
scripts/ci/supply_chain.sh            # or: rust, npm
```

- `cargo deny` with `deny.toml`, over the server workspace and over the
  app's workspace (for Windows, the only platform the app ships for):
  only permissive licenses (and MPL-2.0, used unmodified); OpenSSL is
  banned (rustls everywhere); only crates.io; RustSec advisories.
  Accepted advisories are listed in `deny.toml`, each with its reason.
- `cargo audit` over both lockfiles, with the same accepted advisories.
  It reads the whole lockfile, crates that are never built included.
  For the app it only checks vulnerabilities: whether a crate is
  unmaintained or unsound is taken from `cargo deny`, which leaves out
  the crates only the app's Linux build compiles.
- What gates: licenses, bans, sources and vulnerability advisories. What
  is reported without gating, as a warning on the run: advisories that a
  crate is unmaintained or unsound, and yanked versions. Those can appear
  in the live advisory database overnight with no change to the code, and
  must not stop a release by themselves. The nightly
  `supply-chain-strict` job runs the same script with
  `SUPPLY_CHAIN_STRICT=1`, where they fail.
- `npm audit --audit-level=high` over `dashboard`, `app` and `tests/a11y`.

## Coverage

A report, not a gate (nightly `coverage` job: summary on the run, lcov as
an artifact):

```sh
rustup component add llvm-tools-preview
cargo install --locked cargo-llvm-cov
CI=true TEST_DATABASE_URL=postgres://segcap:segcap@localhost/segcap \
  cargo llvm-cov --workspace --exclude segcap-e2e --summary-only
```

`segcap-e2e` is left out: it is exercised by the end-to-end scenarios,
not by `cargo test`.

## Nightly

`nightly.yml` runs at 03:17 UTC and by hand (with a choice of soak
length):

- `soak-linux`: a 30 minute soak with the file-replay recorder, then a
  load test with 32 devices.
- `e2e-windows`: every end-to-end and chaos scenario with the real
  recorder capturing the runner's desktop (software encoder), then a soak
  of the real recorder. The database outage is made by cutting
  connections there.
- `supply-chain-strict`: the supply-chain checks with unmaintained,
  unsound and yanked failing too.
- `coverage`.

## Benchmark

See [benchmark.md](benchmark.md). In CI it runs on a hosted Windows runner
without a GPU, never fails on a number, and does not gate (see "Is the
benchmark a gate?" there).
