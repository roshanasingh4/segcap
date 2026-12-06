# segcap

Crash-resilient segmented screen capture for Windows. Work in progress.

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

## Releases

The recorder ships on three channels (canary, dev, stable) with signed
self-update, staged rollout and a halt switch. How releases are cut,
verified and rolled back: [`docs/release.md`](docs/release.md).
