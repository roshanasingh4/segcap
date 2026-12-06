# segcap HTTP API (v1)

Contract between `segcap-uploader` (client) and `segcap-server`. JSON bodies,
UTF-8. All timestamps on the session clock are integers in HNS (100 ns).
Wall-clock times are RFC 3339 UTC strings.

## Auth

Every `/v1` request carries `Authorization: Bearer <token>`.

- **Device token**: issued by `POST /v1/devices` using the enrollment key
  (`SEGCAP_ENROLL_KEY` on the server). Stored by the client in its config.
  Device tokens are write-scoped: a device can only write to sessions it
  created (`403 forbidden` otherwise) and cannot use the read routes below.
  The only GET a device may call is the segment status route, for its own
  sessions.
  The server stores only SHA-256 hashes of tokens and compares in constant
  time.
- **Viewer token** (`SEGCAP_VIEWER_TOKEN`): read-only routes only. This is
  what the dashboard uses. Recordings and input events are sensitive, so no
  device token can read another device's data.

- **Admin token** (`SEGCAP_ADMIN_TOKEN`, optional): the routes under
  `/v1/admin` only: remote configuration and the kill switch, ledger
  adjustments, deletion. It is not a viewer token: an administrator
  reads with the viewer token like everybody. Without
  `SEGCAP_ADMIN_TOKEN` on the server every admin route answers
  `403 forbidden`. There is one admin token, so the `actor` an admin
  request names is a declared name, not an authenticated identity; the
  audit trails record it as given.

The client never sees storage credentials. All object access goes through
short-lived presigned URLs (default 15 minutes).

## Errors

Non-2xx responses have body `{"error": "<code>", "message": "<human text>"}`.
Clients branch on `error`, falling back to the HTTP status when the body is
not JSON (proxy errors, storage PUT failures).
Codes: `unauthorized`, `forbidden`, `not_found`, `conflict`, `invalid`, `upload_expired`,
`checksum_mismatch`, `internal`, and `gone` (`410`: a file that existed and
was deleted after its retention window; see `docs/storage.md`).

Five codes tell a recorder that the server will not take what it sends
until someone changes something on the server. All are `403`, so that a
client of any age stops sending for the session and keeps its files (see
"Parked sessions and refused segments"); a client that knows the codes
shows the reason:

| Code | Meaning | Refused |
|---|---|---|
| `device_disabled` | the kill switch is on for this device or for all devices | new sessions, upload starts |
| `capture_not_allowed` | the device's remote configuration has `capture_allowed: false` | new sessions |
| `upload_not_allowed` | the device's remote configuration has `upload_allowed: false` | upload starts |
| `client_too_old` | the device's last heartbeat reported an `app_version` below `min_client_version` | new sessions |
| `session_deleted` | an administrator deleted the session (or the device's data) | everything about that session, for good |

See "Remote configuration and the kill switch" and "Deletion".

## Endpoints

### `POST /v1/devices`
Header `Authorization: Bearer <enroll key>`.
Body `{"name": "DESKTOP-ABC", "os_version": "Windows 11 26100"}`
→ `201 {"device_id": "<uuid>", "token": "<opaque>", "reenrolled": false}`

#### Enrolling again

A body may also carry `"installation_secret"`: a secret the
installation made for itself and keeps beside its token (32 to 256
printable ASCII characters without spaces; `400` otherwise). The
server stores only its SHA-256 hash. An enrolment with a secret the
server has seen before is the same installation enrolling again (its
token was lost, the app was reinstalled over its data): it gets the
**same `device_id`** with a new token, `200` and `"reenrolled": true`,
and the device's name and OS version are updated. The old token stops
working at once. The device keeps its sessions, its remote
configuration (a kill switch included), its ledger and its enrolment
time. Without a secret, or with another one, an enrolment is a new
device, as before. From the moment a deletion of the device's data is
requested (not a dry run) until the device's rows are removed (the end
of the deletion's first step, when its state becomes `sweeping`), the
answer is `409 conflict`; an enrolment that races the deletion's
lock-out of the device waits for it and then answers `409` too, so it
never hands out a token that works for a device being deleted. Once
the rows are removed the device is gone: the same secret then enrols a
new device (`201`, a new `device_id`), also while the deleted
sessions' objects are still being swept, which touches only those
sessions' keys.

Whoever holds the enrolment key and an installation's secret can take
over that device id (the old token stops working), so the secret is
kept like the token: in the client's own configuration, readable only
by the account it runs as.

**Client side: not yet wired.** The server side above is in place. The
uploader (`crates/segcap-uploader/src/client.rs`, `enroll`) does not
make or send a secret yet, and accepts only `201`. The contract for
the client, when it is done:

1. On first start, make a secret of at least 32 characters from a
   cryptographic random source and store it with the client
   configuration before the first enrolment. Keep it when the token is
   cleared or replaced; make a new one only for a deliberately new
   device.
2. Send it as `installation_secret` with every enrolment.
3. Accept `201` (new device) and `200` with `"reenrolled": true` (the
   same device, new token) as success, and replace the stored device id
   and token with the answer.
4. On `409 conflict`, do not retry until an administrator says the
   device's data is deleted; enrolling then makes a new device.

### `PUT /v1/sessions/{session_id}`
Idempotent register. Body: `SessionMeta` (see `crates/segcap-core/src/model.rs`).
The session is bound to the calling device. The path id must equal
`session_id` in the body. Ids are canonical lowercase hyphenated UUIDs; the
server parses and re-formats them before using them in keys or queries.
`started_at` must be an RFC 3339 time no more than 24 h in the future
(`400` otherwise): the ledger places the session in time by it.
→ `200 {"session_id": "...", "created": true|false}`

### `POST /v1/sessions/{session_id}/state`
Body `{"state": "recording" | "stopped" | "interrupted"}` → `204`

### `POST /v1/sessions/{session_id}/segments/{index}/uploads`
Start (or resume) the multipart upload for one segment and its events file.
Body:
```json
{
  "info": SegmentInfo,
  "events_size_bytes": 1234,
  "events_sha256": "<lowercase hex>",
  "part_size": 8388608,
  "events_count": 212,
  "events_status": "ok"
}
```
`events_count` and `events_status` are optional (older clients send
neither). `events_count` is the number of events (lines that are JSON
objects) the recorder counted when it sealed the segment. `events_status`
says what the recorder knows about the file: `ok`, `missing` (input logging
was on, yet there certainly is no file and the recorder knows of no events
in it; an empty one is uploaded in its place, see "Events files that are
not there"), `paused` (input logging was off) or `dropped:<n>` (the
recorder discarded `n` events). Anything else is `400 invalid`. See
"Events integrity".

→ `200`
```json
{
  "upload_id": "opaque",
  "video_parts": [{"part_number": 1, "url": "https://...", "offset": 0, "size": 8388608}],
  "events_url": "https://... (single presigned PUT)",
  "already_uploaded": false
}
```
- Segments are uploaded as `sessions/{session_id}/seg_{index:06}.mp4` and
  `sessions/{session_id}/seg_{index:06}.events.jsonl`.
- Calling again with the same `info.sha256` returns the existing upload id
  and fresh URLs (resume). If the segment is already `uploaded`/`verified`
  the response has `already_uploaded: true` and empty URLs.
- A different `sha256` or `events_sha256` for an existing index is
  `409 conflict`.
- `info.session_id` and `info.index` must match the path (`400 invalid`).
- `part_size` must be at least 5 MiB (`400 invalid`). The server stores the
  part size with the upload; on resume it returns the stored layout and
  ignores the request's `part_size`. A segment smaller than one part is a
  one-part multipart upload, so there is a single code path.
- If the server's verification of an earlier upload `failed`, calling this
  again starts a fresh upload for the same index.
- Starting or resuming asks object storage for the multipart upload. If
  storage cannot be reached, does not answer in time or says it is
  unavailable, the answer is `503 unavailable` with a `Retry-After` header
  (in seconds), never `500`: the request changed nothing, and the client
  tries again later with the same body. A misconfigured storage endpoint
  (a host name that does not resolve, a wrong port) cannot be told apart
  from one that is down and is answered the same; `GET /readyz` then
  reports the bucket as unavailable, and the server's log names the
  cause.

### `POST /v1/sessions/{session_id}/segments/{index}/complete`
Body `{"upload_id": "...", "parts": [{"part_number": 1, "etag": "\"abc\""}]}`
→ `202 {"state": "uploaded"}`. The server completes the multipart upload and
queues verification. Idempotent: if the segment is already `uploaded` or
`verified`, the response is `202` with the current state, whatever the
`upload_id`. `404 upload_expired` means the upload is gone and the segment is
not stored: the client must start over.

### `GET /v1/sessions/{session_id}/segments/{index}`
→ `200 {"index": 3, "state": "pending" | "uploaded" | "verified" | "failed" | "lost", "error": null}`
On `failed` the client re-uploads (journal `Uploaded -> Sealed`); after its
retry budget it marks the segment `Lost` locally and reports `segment_lost`.
Device tokens may call this for their own sessions. A client does not need
to poll this for every segment: the session's watermark (below) says in one
request that every index below `final_through` is final. The per-segment
status remains the way to ask about one index at or after `final_through`.

### `GET /v1/sessions/{session_id}/segments?from=<index>&limit=<n>`
The session's segment rows in index order, starting at `from` (default 0).
`limit` is 1 to 1000 (default 200; anything else is `400 invalid`).
Readable with the viewer token and by the device that owns the session
(another device gets `403 forbidden`).

→ `200`
```json
{"session_id": "uuid", "device_id": "uuid",
 "segments": [ /* as "segments" of SessionDetail */ ],
 "next_from": 1200}
```
`next_from` is the index to pass as `from` for the next page, `null` when
there are no more rows. One request reads at most `limit` rows through the
primary key, whatever the session's length.

Each row says which bytes it is about, for both files of the segment:

| Field | Meaning |
|---|---|
| `sha256`, `size_bytes` | SHA-256 (lowercase hex) and size of the video file |
| `events_sha256`, `events_size` | SHA-256 (lowercase hex) and size of the events file. An empty file has size 0 and the SHA-256 of no bytes |
| `video_expired_at`, `events_expired_at` | when retention deleted the verified segment file or events file; `null` while it is stored (always, unless a retention window is configured; see `docs/storage.md`) |
| `events_status`, `events_count` | see "Events integrity" |

All four checksum and size fields are the values the client registered
with the upload. Once the row is `verified` the verifier has read the
stored bytes of both files and found exactly these sizes and checksums
(a segment whose events file does not match its registration is `failed`,
not `verified`), and they do not change afterwards: a later upload of
other bytes for a `verified` index is `409 conflict`. They are `null` on a
row that has none (a `lost` tombstone for a segment that was never
uploaded).

This is the bounded read a recorder uses before it deletes local files: for
exactly the indexes it is about to delete it checks that the row is
`verified`, that `sha256` and `size_bytes` are those of its own video file,
and that `events_sha256` and `events_size` are those of its own events
file (see "Local pruning"). It is also how the dashboard reads the rows of
a session past the first 500.

### `GET /v1/sessions/{session_id}/watermark`
How far the server has processed a session. Readable with the viewer token
and by the device that owns the session (another device gets
`403 forbidden`).

A segment is *final* once it is `verified` or `lost`. `final_through` is
the number of leading indexes that are all final: every index in
`0..final_through` is final, and index `final_through` is not. It only ever
grows. It is stored with the session and advanced in the same database
transaction as the change that made a segment final, so it is never ahead
of or behind the segment rows.

→ `200`, with an `ETag` header
```json
{
  "session_id": "uuid", "device_id": "uuid",
  "state": "recording | stopped | interrupted",
  "segment_count": null,
  "final_through": 1256,
  "lost_in_prefix": 2,
  "watermark_hns": 50200000000,
  "advanced_at": "2026-12-05T11:23:41.120394Z",
  "complete": false,
  "stale": false,
  "blocked_on": {"index": 1256, "state": "uploaded",
                 "since": "2026-12-05T11:23:44Z", "error_code": null}
}
```
- `lost_in_prefix`: how many of the indexes below `final_through` are
  `lost`.
- `watermark_hns`: session time at which the last `verified` segment below
  `final_through` ends (0 if there is none). The playlist is playable up to
  here.
- `advanced_at`: when `final_through` last grew; `null` if it never has.
- `complete`: the session is `stopped` or `interrupted`, has declared its
  `segment_count`, and `final_through` has reached it. Nothing more will
  happen to a complete session.
- `stale`: the session is `recording` but the server has had no heartbeat
  for it and no change to it for `SEGCAP_STALE_AFTER_SECS` (default 600).
  Informational only: the server never closes a session on its own.
- `blocked_on`: the first index that is not final, and why. `null` when
  `complete`. `state` is `pending`, `uploaded`, `failed` (then `error_code`
  is set; a `failed` segment is not final, the client is expected to upload
  it again or give it up with a `segment_lost` event) or `absent` (the
  server has never heard of the index). `since` is when the segment entered
  that state, `null` for `absent`.

Long polling: `?after=<final_through>&wait=<seconds>` holds the request
until `final_through` is greater than `after`, the session is `complete`,
anything else in the response changes (the blocking segment fails, the
session ends), or `wait` seconds have passed, whichever is first. The
answer is always the current view. `wait` is at most 25 (more is
`400 invalid`) and is cut to two seconds less than the server's request
deadline; without `after` the request never waits. A waiting request holds
no database connection, and works across server instances (advances are
announced with Postgres `NOTIFY`; as a safety net each waiting request
also looks again every 5 to 7.5 s, at an interval drawn at random for each
look, so requests that began to wait together do not come back together).
When a server process falls behind on announcements, its waiting requests
may have missed theirs: each then looks again after a random delay of up
to 2 s, not all at the same instant.
A waiting request also gives back its place under the concurrent request
limit for the time it waits, so held long polls never keep heartbeats or
uploads out.

Waiting has its own caps instead: 8 long polls per device, 256 for the
viewer token, 4096 per process (`SEGCAP_MAX_LONG_POLLS_PER_DEVICE`,
`SEGCAP_MAX_LONG_POLLS_PER_VIEWER`, `SEGCAP_MAX_LONG_POLLS`). A long poll
over a cap is not an error: it is answered at once with the current view,
exactly as if `wait` had run out. A client must therefore not assume that
an answer without news took `wait` seconds, and should pause briefly
before asking again (the recorder waits 2 s).

A long poll does not fail because the database is busy. If a waiting
request cannot get a database connection for one of its looks, it is
answered with the view of its last look, again as if `wait` had run out.
If the request finds no connection before it has any view to give, the
answer is `503 unavailable` with a `Retry-After` header (in seconds), as
for every other route in that situation; it is never `500`.

A long poll is woken by every change to the view, not only by an advance:
the blocking segment going from `pending` to `uploaded` (which changes
`blocked_on`) is announced too.

Clients must check `session_id` and `device_id` of an answer against what
they asked for and drop an answer that is about anything else. The
recorder does, and never acts on such an answer.

`If-None-Match: <etag>` answers `304 Not Modified` with no body when the
view is still that version. Combined with `after` and `wait`, the request
is held while the view is the named version and answered as soon as it is
not, so a change between two requests is never waited out.

### `GET /v1/watermarks` (viewer token)
A feed of sessions in the order their watermark last advanced, for
consumers that process recordings as they become final.
`?advanced_after=<cursor>&limit=<1..1000, default 100>&device_id=<uuid>`,
all optional.

→ `200`
```json
{"watermarks": [ /* as GET /v1/sessions/{id}/watermark */ ],
 "next_cursor": "1796469821120394.0193f1c2...", "has_more": false}
```
Ordered by `(advanced_at, session_id)`, oldest first, keyset-paged: pass
`next_cursor` as `advanced_after` to get everything that advanced after the
last element. `next_cursor` is `null` only when the feed is empty and no
cursor was given; an empty page hands the given cursor back. Cursors are
opaque. A session appears once, at the position of its latest advance: a
session that advances again moves to the end of the feed with its new
values. No two advances share an `advanced_at`, and they are stamped in
commit order, so a reader that follows the cursor sees every advance (its
latest state) without gaps or repeats, whatever is being written
meanwhile. Sessions that never advanced are not in the feed.

### `GET /v1/devices/{device_id}/watermark`
Where processing stands for one device. Viewer token, or the device itself
(another device gets `403 forbidden`).

→ `200`
```json
{
  "device_id": "uuid",
  "oldest_incomplete": { /* as GET /v1/sessions/{id}/watermark */ },
  "sessions_behind": 1,
  "recorded_head": {"session_id": "uuid", "last_sealed_index": 1260,
                    "sealed_hns": 50440000000, "reported_at": "..."},
  "lag_seconds": 24.0,
  "blocked_on": {"index": 1256, "state": "uploaded", "since": "...", "error_code": null}
}
```
- `oldest_incomplete`: the watermark of the device's oldest session that is
  not `complete`; `null` when every session is.
- `sessions_behind`: how many of the device's sessions are not complete.
- `recorded_head`: how far the recorder has got, from its last heartbeat
  (`null` when it reported no session).
- `lag_seconds`: recorded but not yet processed media of the session being
  recorded: `(recorded_head.sealed_hns - that session's watermark_hns)` in
  seconds, never negative. `0` when nothing is being recorded and no
  session is behind. `null` when it cannot be told: the recorder did not
  report a head, or only ended sessions are behind.
- `blocked_on`: `oldest_incomplete.blocked_on`, repeated for convenience.

### `POST /v1/sessions/{session_id}/events`
Client-side lifecycle events (crash recovered, encoder fallback, logging paused).
Body `{"kind": "crash_recovered", "detail": {...}, "client_event_id": 42}` → `204`.
Idempotent on `(session_id, client_event_id)`.

The server stores every kind and acts on one. The reference recorder
sends, besides its lifecycle events: `segment_refused`,
`prune_unconfirmed`, `events_lost`, `events_found`, `events_mismatch`,
`segment_recovered` and `lost_file_kept`, each with the segment's `index` in its detail (see
"Recorder behaviour").

Kind `segment_lost` with detail `{"index": 7, "reason": "..."}` is a
tombstone: the server records segment 7 as `lost` (creating the row if
needed) so the dashboard and playlist show the gap. The response is always
`204`; server state is authoritative. A tombstone is exempt from the
per-session events quota: over the quota the segment is still recorded as
`lost` (only the event itself is not kept in the log), because a refused
tombstone would leave the session's watermark waiting forever. The tombstone is ignored
if the server state is `uploaded` or `verified`: the server holds the bytes,
so its own verification decides. A client only gives up on an uploaded
segment after the server reported `failed`, never after a poll timeout.
A lost segment's time span is the gap between its nearest non-lost
neighbours (starting at 0 if there is none earlier), split evenly across
consecutive tombstones; when there is no later neighbour, the session's
`segment_target_hns` is used.

### `POST /v1/heartbeat`
Body:
```json
{"session_id": "... or null", "backlog_segments": 3, "backlog_bytes": 51200000,
 "cpu_percent": 4.2, "gpu_percent": 7.0, "encoder": "NVIDIA H.264 Encoder MFT",
 "app_version": "0.1.0",
 "last_sealed_index": 1260, "sealed_hns": 50440000000,
 "parked": [{"session_id": "uuid", "reason": "server returned 403: forbidden: ..."}],
 "refused": [{"session_id": "uuid", "index": 7, "reason": "server returned 413: limit_exceeded: ..."}],
 "waiting_for_files": 1,
 "events_lost": [{"session_id": "uuid", "index": 7, "sealed_count": 212,
                  "sealed_size": 18044, "file_returned": false}],
 "lost_files_kept": [{"session_id": "uuid", "index": 9}]}
```
→ `204`, or `200` with the remote configuration when the body carries
`config_etag` (see "Remote configuration and the kill switch").

`last_sealed_index`, `sealed_hns`, `parked`, `refused`,
`waiting_for_files`, `events_lost` and `lost_files_kept` are optional.
`last_sealed_index` is the highest segment index of `session_id` the
recorder has sealed and `sealed_hns` the session time that segment ends at;
together they are the recorded head the device watermark measures lag
against. `parked` (at most 16 entries, reasons cut to 300 characters) lists
sessions the uploader has stopped sending because the server refuses the
device or the session as a whole. `refused` (same bounds) lists single
segments the server will not take as they are (too large, over a quota,
invalid), while the rest of their session uploads normally. See "Parked
sessions and refused segments". `waiting_for_files` counts sealed
segments with a file that is gone and not yet given up; `events_lost`
(at most 16 entries) lists segments that went up without the input
events recorded for them, with what was recorded and whether an events
file has turned up on the device since; `lost_files_kept` (at most 16)
lists lost segments whose file is back on the device after the server
recorded the loss. See "Files that are not there".
A heartbeat that names a session also keeps that session from being
flagged `stale`.

### Remote configuration and the kill switch

The server holds a configuration for all devices (the default) and,
optionally, one per device. Both are sets of optional fields; what a
device is served is its own value where it has one, else the default's,
else the built-in value:

| Field | Built-in | Meaning | Enforced by |
|---|---|---|---|
| `capture_allowed` | `true` | the device may record | server: no new session (`capture_not_allowed`). Client: stop or do not start capture |
| `upload_allowed` | `true` | the device may upload | server: no upload start (`upload_not_allowed`). Client: keep files, do not upload |
| `killed` | `false` | the kill switch | server: no new session and no upload start (`device_disabled`). Client: stop capture and uploads, say why |
| `apps` | `{"mode": "any", "list": []}` | `allow`: only the listed apps may be in the foreground; `block`: the listed apps may not. Names are process names as in `focus_change` events (`chrome.exe`), compared without regard to case | server: the ledger does not accept time with a refused app in the foreground (`docs/ledger.md`). Client: pause capture while such an app is in the foreground |
| `max_bitrate_kbps` | `null` (no cap) | highest video bitrate to encode at | client only; the server stores and serves it |
| `min_client_version` | `null` | lowest client version that may record, dotted numbers | server: no new session from a device whose last heartbeat reported a lower `app_version` (`client_too_old`); a device that reported none is not refused. Client: tell the user to update |
| `injected_input_exempt` | `false` | the ledger does not reject this device's time for injected input (`docs/ledger.md`, "Exempting a device") | server: the ledger. Set in a device's own document only; the default document refuses it (`400`) |

**The kill switch for all devices wins.** `killed: true` in the default
document stops every device, whatever its own document says: a device
document can add a kill (`killed: true` for that device alone), it
cannot lift the one that is on for everyone. `killed: false` in a
device document therefore only means "no kill of its own". Every other
field follows the rule above (the device's value where it has one).

**What stops uploads, and what only stops new sessions.**
`capture_allowed: false` and `min_client_version` refuse **new
sessions only**. A session the server already has keeps uploading:
what was recorded before the change must still be able to go up, and
the server cannot tell a segment recorded before the change from one
recorded after it. A client that ignores its configuration can
therefore keep recording into a session it already has. To stop
uploads from a device, set `upload_allowed: false` or `killed: true`:
both refuse every upload start, in sessions old and new, from the
moment the change is stored.

**A stored document the server cannot read.** Documents are checked
when they are written: an unknown field or a wrong type is `400`. When
they are read, unknown fields are ignored (a document written by a
newer version still applies as far as this version understands it). A
stored document with a known field of the wrong type cannot be applied
at all. It is not treated as "nothing set", which could lift a kill:
every device it bears on (one device, or all of them for the default
document) is refused new sessions and upload starts with
`403 device_disabled` and a message that says so, `GET /v1/config`
shows `"unreadable": true`, the ledger does not assess the device's
sessions until the document is stored again, and the server logs an
error on each read. It is never a `5xx`, which a recorder would retry
as a passing fault. Storing the document again through the admin route
ends it.

Server-side enforcement does not depend on the client fetching
anything: the routes refuse from the moment the change is stored. It
covers new sessions (`PUT /v1/sessions/{id}` for an id the server does
not have) and upload starts (`POST .../uploads`, resumes included). It
does not refuse: registering a session the server already has, state
changes, client events, heartbeats, status reads, and
`POST .../complete` for an upload whose bytes are already in storage.
What a device sent before the switch stays and is verified.

#### `GET /v1/config` (device token)

→ `200` with header `ETag: "<tag>"` and body
```json
{"config_etag": "\"cfg-3-1-9f2c41aa07b2\"",
 "config": {"capture_allowed": true, "upload_allowed": true, "killed": false,
            "killed_for_all": false,
            "apps": {"mode": "block", "list": ["steam.exe"]},
            "max_bitrate_kbps": 8000, "min_client_version": "0.2.0",
            "default_version": 3, "device_version": 1}}
```
`config_etag` is the `ETag` value, quotes included. With
`If-None-Match: <tag>` the answer is `304` with no body while nothing
changed. `default_version` and `device_version` are the versions of the
two stored documents (0: none stored); `killed_for_all` says the kill
switch comes from the default.

#### In the heartbeat

A heartbeat whose body carries `"config_etag": "<the tag the client
holds, or \"\" for none>"` is answered `200`:
```json
{"config_etag": "<current tag>", "config": { ... } }
```
`config` is `null` when the client's tag is current. A heartbeat
without `config_etag` is answered `204` as before, so clients that
predate this are not affected. The reference recorder sends a heartbeat
every few seconds, so a change reaches it within one heartbeat interval
without polling `GET /v1/config`.

#### Client contract

A client that implements remote configuration must:

1. Fetch the configuration at start (`GET /v1/config`) and send
   `config_etag` in every heartbeat; apply a new configuration as soon as
   one arrives.
2. Keep the last configuration it was served across restarts and apply
   it while the server cannot be reached. With none ever served, the
   built-in values apply.
3. Treat `killed`, `capture_allowed: false` and the five error codes
   above as "stop and say why", never as a reason to delete anything:
   files stay on the device.
4. Ignore fields it does not know.

**Status of the reference client.** The recorder is **not yet wired**
to any of this: it does not fetch or apply a configuration, does not
send `config_etag`, does not pause capture for a refused app and does
not cap its bitrate. Until it is, the server-side refusals are what
stop a device: the uploader parks the session on any `403` (files stay
on the device, and the session shows in the heartbeat's `parked` list
and in the dashboard). `apps` is enforced after the fact by the ledger,
and `max_bitrate_kbps` by nothing.

#### Admin routes (admin token)

- `GET /v1/admin/config?limit=<1..1000, default 100>&after=<device id>` →
  `{"default": Stored | null, "default_effective": {...}, "devices":
  [Stored], "next_after"}`: the default document and the per-device
  documents, by device id. `Stored` is `{"scope": "default" | "<device
  id>", "device_id", "version", "config", "updated_at"}`.
- `GET /v1/admin/config/devices/{device_id}` → `{"device_id", "stored":
  Stored | null, "effective": {...}, "config_etag"}`.
- `PUT /v1/admin/config/default` and
  `PUT /v1/admin/config/devices/{device_id}`, body
  ```json
  {"config": {"killed": true}, "actor": "maria", "reason": "replayed uploads, see ledger",
   "expected_version": 4}
  ```
  → `200 Stored`. `config` replaces the scope's document as a whole;
  fields left out are inherited. `{}` clears the scope. `actor` (1 to
  128 characters) and `reason` (1 to 1000) are required. A field the
  server does not know is `400 invalid`, so a misspelt `killed` cannot
  look like a change that took. `expected_version` is optional: if given
  and the stored version differs (0 for a scope never written), the
  answer is `409 conflict`. A device document can be written before the
  device enrolls.
- `GET /v1/admin/config/audit?scope=<default | device id>&before=<id>&limit=<n>`
  → `{"entries": [{"id", "created_at", "scope", "device_id", "version",
  "action": "set" | "clear", "actor", "reason", "before", "after"}],
  "next_before"}`, newest first. Every change writes one row in the
  transaction that stores it; the server never updates or deletes them.

The kill switch is the `killed` field: `PUT /v1/admin/config/default`
with `{"config": {"killed": true, ...}}` switches every device off (a
device document with `"killed": false` exempts that device), and
`PUT /v1/admin/config/devices/{id}` with `{"config": {"killed": true}}`
one device. Remember that the body replaces the document: send the
fields that should stay.

Metrics: `segcap_config_kill_switch_all` (1 while the default has the
switch on), `segcap_config_kill_switch_devices` (devices whose own
document has it on), `segcap_config_refusals_total{code}` (requests
refused, by the four codes above).

### Read routes (viewer token only)
- `GET /v1/sessions?limit=50` → `{"sessions": [SessionSummary]}`
- `GET /v1/sessions/{id}` → `SessionDetail` (meta, state, the first 500
  segments with states, the newest 1000 events, last heartbeat)
- `GET /v1/sessions/{id}/segments?from=<index>&limit=<1..1000, default 200>`
  → segment rows in index order, paged (see above; also open to the owning
  device)
- `GET /v1/sessions/{id}/events?before=<id>&limit=<1..1000, default 200>` →
  the session's client events, newest first, paged
- `GET /v1/watermarks` → feed of watermark advances (see above)
- `GET /v1/sessions/{id}/playlist.m3u8` → HLS media playlist over verified
  segments. Each segment is self-contained fMP4: the playlist uses
  `#EXT-X-MAP:URI="segments/<index>/media",BYTERANGE="<init_len>@0"` per
  segment and `#EXT-X-BYTERANGE` for its fragments, `#EXT-X-GAP` for `lost`
  segments and for segments whose file retention deleted, and is always
  `#EXT-X-PLAYLIST-TYPE:EVENT`. Media URIs are
  stable paths relative to the playlist, never presigned URLs, so the
  playlist text does not change between requests and its links do not
  expire. `#EXT-X-ENDLIST` is added once the session is stopped or
  interrupted, the client has reported its `segment_count`, and all of
  those segments are final.
  An EVENT playlist is append-only, so it lists only the contiguous prefix
  of final (`verified` or `lost`) segments: if segment 5 verifies before 4,
  neither 5 nor anything after it appears until 4 is final. Every segment
  file has its own init section, so each one after the first is preceded by
  `#EXT-X-DISCONTINUITY`. Full rules are under "Response shapes".
- `GET /v1/sessions/{id}/segments/{index}/media` → `302 Found` to a
  short-lived presigned GET of the verified copy (`Cache-Control:
  no-store`). This is the route the playlist's media URIs point to; players
  send `Range` requests, which the redirect and the storage host honour.
- `GET /v1/sessions/{id}/segments/{index}/events` → JSON array of `InputEvent`
- `GET /v1/devices?limit=<1..500, default 100>&after=<cursor>` → devices
  with last heartbeat and watermark, paged
- `GET /v1/ledger/sessions`, `GET /v1/ledger/sessions/{id}`,
  `GET /v1/ledger/devices`, `GET /v1/ledger/devices/{id}`,
  `GET /v1/ledger/totals` → accepted, rejected and pending time with
  the signals behind it (shapes under "Ledger routes")
- `GET /v1/deletions`, `GET /v1/deletions/{id}` → what was deleted on
  request, by whom and why (under "Deletion")
- `GET /v1/storage`, `GET /v1/storage/devices`, `GET /v1/storage/sessions`,
  `GET /v1/storage/audit` → stored bytes in total, per device and per
  session, a cost estimate, and what the storage job removed (shapes under
  "Storage routes")

### Ledger routes

What the numbers mean is in [`docs/ledger.md`](ledger.md). Viewer token
unless noted. Times are seconds as numbers, rounded to the millisecond.

`GET /v1/ledger/sessions?limit=<1..200, default 50>&device_id=<uuid>&from=<time>&to=<time>&signal=<kind>&below_zero=<bool>&cursor=<next_cursor>` → `200`
`{"sessions": [SessionLedger], "next_cursor"}`, newest start first.
`from` and `to` filter on when the session started (`from` inclusive,
`to` exclusive, RFC 3339). `signal` keeps sessions that show that
signal; an unknown kind is `400`. `below_zero=true` keeps sessions
whose `payable_seconds` is negative (`docs/ledger.md`, "Adjustments"). `next_cursor` is `null` on the last
page.

```json
{
  "session_id": "0193a8f2-6c1e-7b3a-9d40-2f6e8c1a7b55",
  "device_id": "5f0c2a9e-0d7b-4c6e-9a53-1b2f8e7d6c40",
  "started_at": "2026-01-10T10:00:00Z",
  "accepted_seconds": 179.2,
  "adjusted_seconds": 0.0,
  "payable_seconds": 179.2,
  "rejected_seconds": 120.8,
  "rejected_by_reason": {"idle": 120.8},
  "pending_seconds": 0.0,
  "rule_key": "2:3f9a1c0b7d2e",
  "assessed_through": 5,
  "assessed_at": "2026-01-10T10:07:02Z",
  "entries": 2,
  "deleted_at": null,
  "signals": [
    {"kind": "idle", "rejects": true, "seconds": 120.8,
     "spans": [[179.2, 300.0]], "spans_truncated": false,
     "evidence": {"stretches": 1, "longest_seconds": 120.8,
                  "allowed_seconds": 120}}
  ]
}
```

`payable_seconds` is `accepted_seconds + adjusted_seconds`.
`assessed_through` is the watermark the assessment saw: segments below
it were final. `spans` are `[start, end)` on the session clock, at most
200 per signal. `evidence` differs by kind; its keys are listed with
the rules in `docs/ledger.md`. A deleted session keeps its numbers,
has `deleted_at` set and no signals.

`GET /v1/ledger/sessions/{id}?limit=<1..200, default 50>&before=<seq>` → `200`
the `SessionLedger` fields plus `"entry_list": [Entry]` (newest first)
and `"next_before"`. `404` when the session was never assessed.

```json
{"id": 41, "session_id": "0193a8f2-6c1e-7b3a-9d40-2f6e8c1a7b55",
 "device_id": "5f0c2a9e-0d7b-4c6e-9a53-1b2f8e7d6c40",
 "seq": 2, "created_at": "2026-01-10T10:07:02Z",
 "kind": "assessment", "rule_version": 2, "rule_key": "2:3f9a1c0b7d2e",
 "accepted_delta_seconds": 59.2,
 "rejected_delta_by_reason": {"idle": 120.8},
 "accepted_seconds": 179.2, "adjusted_seconds": 0.0,
 "rejected_by_reason": {"idle": 120.8}, "assessed_through": 5,
 "actor": null, "reason": null, "detail": {}}
```

`kind` is `assessment`, `adjustment` or `deletion`. The `_delta_` fields
are what this entry changed; the others are the standing after it.
`actor` and `reason` are set on adjustments and deletions. `id` and
`created_at` are given in commit order over the whole ledger: an entry
never appears with a lower id or an earlier time than one that could
already be read. `seq` is the entry's place in its own session.
`detail` holds what else the entry records: the thresholds of an
assessment; for a deletion, `deletion_id`, `final_assessment` (`done`,
`failed`, `incomplete` or `not_run`, see `docs/ledger.md`),
`final_segments_not_assessed` and `not_final_seconds`; for an
adjustment made after the session was deleted, `after_deletion: true`
and the deletion's `final_assessment`.

`GET /v1/ledger/devices?limit=<1..200, default 50>&from=<time>&to=<time>&after=<device id>` → `200`
`{"devices": [{"device_id", "name", "sessions", "accepted_seconds",
"adjusted_seconds", "payable_seconds", "rejected_seconds",
"pending_seconds", "sessions_with_rejections", "sessions_below_zero"}],
"next_after"}`, by
device id: the sums of the sessions of each device that started in the
range. `name` is `null` for a device that was deleted.

`GET /v1/ledger/devices/{id}?from=<time>&to=<time>` → `200` the same
fields plus `"rejected_by_reason"`, `"signals": [{"kind", "rejects",
"sessions", "seconds"}]` and `"sessions_started_before_enrollment"`
(`null` for a deleted device). `404` when no session of the device was
ever assessed.

`GET /v1/ledger/totals` → `200`
`{"from", "to", "after_entry", "through_entry", "device_id",
"payable_seconds", "assessed_seconds", "adjusted_seconds",
"rejected_seconds", "rejected_by_reason", "entries", "sessions",
"devices"}`: the sum of a range of ledger entries, asked for in one of
two ways (`400` for both at once or neither), each optionally for one
`device_id`:

- `?after_entry=<id>&through_entry=<id>`: the entries with
  `after_entry < id <= through_entry`. `through_entry` is optional and
  defaults to the newest entry; a value beyond the newest entry is
  lowered to it. The answer's `through_entry` is what was counted
  through: pass it as the next `after_entry`. `after_entry=0` starts
  from the first entry.
- `?from=<time>&to=<time>`: the entries **created** in `[from, to)`,
  at most 366 days apart. `to` must be at least 5 s in the past
  (`400` otherwise), and the request waits for an append that is still
  being committed, so the answer for a period does not change later.
  The answer also carries the `after_entry` and `through_entry` the
  period came to. The wait is at most 5 s; past it the answer is
  `503 unavailable` with `Retry-After`.

Either way the sums are bounded to 30 s (`503 unavailable` with
`Retry-After` past that) and hold no lock that an append to the ledger
waits for.

`assessed_seconds` is what assessments added (less what they took
back), `adjusted_seconds` what adjustments did, `payable_seconds` their
sum. Consecutive ranges never count anything twice and never miss an
entry.

`GET /v1/ledger/entries?after=<id, default 0>&limit=<1..1000, default 200>&device_id=<uuid>` → `200`
`{"entries": [Entry], "next_after"}`: the entries with an id above
`after`, in id order, which is commit order. `next_after` is the last
id returned, or `after` itself when nothing came after it; pass it as
the next `after`. A reader that keeps doing so sees every entry once.

`POST /v1/admin/ledger/sessions/{id}/adjustments` (admin token)
`{"delta_seconds": -60.0, "actor": "name", "reason": "why",
"idempotency_key": "any text, 1 to 128 characters"}` → `200`
`{"entry_id", "replayed", "ledger": SessionLedger}`. `delta_seconds` is
not 0 and at most 31 days either way; `actor`, `reason` and
`idempotency_key` are required. The key is the caller's name for this
adjustment, unique per session: the same request sent again returns
the first entry with `"replayed": true` and changes nothing; the same
key with another amount, actor or reason is `409`. `404` when the
session has no ledger yet, `409` when it was deleted after a final
assessment that counted everything (a deleted session whose final
assessment was `failed`, `incomplete` or `not_run` takes adjustments,
see `docs/ledger.md`), `400` when the
adjustment would take the session below 0 payable seconds (a bound
that holds at the time of the adjustment; see `docs/ledger.md`).
Unknown fields are refused.

Metrics are listed in `docs/ledger.md`.

### Deletion

What a deletion does, in which order, and what stays is in
[`docs/storage.md`](storage.md) ("Deletion").

`POST /v1/admin/deletions` (admin token)

```json
{"scope": "session", "session_id": "0193a8f2-6c1e-7b3a-9d40-2f6e8c1a7b55",
 "actor": "name", "reason": "why", "dry_run": true}
```

`scope` is `session` (with `session_id`) or `device` (with
`device_id`); giving both ids or the wrong one is `400`. `dry_run` is
required. → `200` with a `Deletion` for a dry run (nothing is removed),
`202` for a deletion (a worker carries it out). `404` when there is no
such session or device; `409` when it was already deleted, or a
deletion that covers it is still at work (the message names it).

```json
{"id": 7, "created_at": "2026-01-12T09:00:00Z", "scope": "session",
 "session_id": "0193a8f2-6c1e-7b3a-9d40-2f6e8c1a7b55",
 "device_id": "5f0c2a9e-0d7b-4c6e-9a53-1b2f8e7d6c40",
 "actor": "name", "reason": "why", "dry_run": false,
 "state": "sweeping",
 "found": {"sessions": 1, "segments": 144, "stored_bytes": 1460000000,
           "uploads_in_progress": 2, "ledger_payable_seconds": 1236.0,
           "ledger_entries": 9, "not_final_seconds": 20.0},
 "removed": {"sessions": 1, "segments": 144, "objects": 290,
             "bytes": 1463000000, "multipart_uploads": 2, "device": false},
 "rows_deleted_at": "2026-01-12T09:00:01Z",
 "last_sweep_due_at": "2026-01-12T09:17:01Z",
 "completed_at": null, "last_error": null}
```

`state` is `preview` (a dry run; final), `pending`, `sweeping` (the
rows are gone, the last sweep is due at `last_sweep_due_at`) or
`completed`. `found` is counted from the database when the request is
made; `removed` grows as the worker goes, and counts each object and
each byte once, however many workers and attempts it took.
`found.not_final_seconds` is time that was uploaded but is not final:
the last assessment before the deletion cannot count it, and it goes
with the recording. Two requests for the same session or device at the
same moment make one deletion; the other gets `409`.

`GET /v1/deletions?limit=<1..200, default 50>&before=<id>&device_id=<uuid>` → `200`
`{"deletions": [Deletion], "next_before"}`, newest first, dry runs
included. `GET /v1/deletions/{id}` → `200` `Deletion`. Both take the
viewer token: what was deleted, by whom and why is not a secret from
those who can see the recordings.

After a deletion the session's read routes answer `404`, and the device
that owned it gets `403 session_deleted` on everything it sends for
that session (see "Errors"). The uploader parks the session like any
other `403`: local files are kept, and the session is offered again
once per park interval (an hour by default) and after a restart, each
time with the same answer (see "Parked sessions and refused
segments").

### `GET /healthz` → `200 ok` (no auth)
Liveness: the process is up.

### `GET /readyz` (no auth)
Readiness: `200 {"ready": true, "postgres": "ok", "bucket": "ok"}` when the
database answers a query and the bucket answers a `HeadBucket`, each within
2 s; otherwise `503` with `"unavailable"` for whichever failed. Use this for
load balancer health checks. The result is kept for one second and shared
by all callers, so the route probes the database and the bucket at most
once a second however often it is called.

### `GET /metrics`
Prometheus text format. `Authorization: Bearer` with the viewer token or,
if set, `SEGCAP_METRICS_TOKEN` (so a scraper does not need the viewer
token); anything else is `401`. Counters are per process and restart at
zero; queue gauges are read from the database on each request.

| Metric | Type | Meaning |
|---|---|---|
| `segcap_verify_queue_depth` | gauge | verification jobs waiting or running |
| `segcap_verify_queue_runnable` | gauge | of those, due now |
| `segcap_verify_queue_oldest_age_seconds` | gauge | age of the oldest job (0 when empty) |
| `segcap_verify_jobs_buried` | gauge | jobs buried because they never finished |
| `segcap_watermark_long_polls` | gauge | watermark long polls waiting right now |
| `segcap_watermark_long_polls_over_cap_total` | counter | long polls answered at once because a waiting cap was reached |
| `segcap_watermark_long_polls_pool_timeout_total` | counter | waiting long polls answered with their last view because no database connection came free in time |
| `segcap_http_requests_in_flight` | gauge | API requests running right now |
| `segcap_segments_verified_total` | counter | segments verified |
| `segcap_segments_failed_total{code}` | counter | segments failed, by `error_code` |
| `segcap_watermark_advances_total` | counter | watermark advances |
| `segcap_stale_verified_copies_deleted_total` | counter | copies of replaced uploads deleted |
| `segcap_storage_*` | gauges and counters | stored bytes by kind and by device, the cost estimate, and the storage job's last run; listed in `docs/storage.md` |
| `segcap_ledger_*` | gauges and a counter | accepted, rejected and pending time, signals, and the assessment queue; listed in `docs/ledger.md` |
| `segcap_deletions_open`, `segcap_deletions_oldest_open_seconds` | gauges | deletions asked for and not completed, and the age of the oldest |
| `segcap_http_requests_total{method,route,status}` | counter | requests answered; see below for the labels |

Every label of `segcap_http_requests_total` comes from a closed set, so
no request can add a series the server did not already have a name for:
`method` is one of the standard HTTP methods or `other`; `route` is a
route template (never a path with ids) or `unmatched` for a path no route
has; `status` is one of the status codes the server uses, or the class
(`2xx`, `4xx`, ...) for any other. The number of series is capped at 2048
as well; past that, requests are counted in one series whose three labels
are all `other`. The `segcap_storage_*` series are bounded the same way:
their labels are closed sets, and `device_id` names at most the ten
devices that store most plus `other`.

## Recorder behaviour

What the reference uploader (`crates/segcap-uploader`) does with the
contract above. Other clients are free to differ, except where this says
"must".

### Parked sessions and refused segments

The uploader tells two kinds of "no" apart.

- The server refuses the device for the session, or the session as a
  whole: `401` or `403` on any request about it, or a registration
  (`PUT /v1/sessions/{id}`) answered with anything that is neither success
  nor a transient error, such as the per-device session quota. Nothing of
  that session can get through until someone acts, so the session is
  *parked*: no uploads, events or watermark polls for it, its files stay,
  nothing is marked lost, and other sessions carry on. A parked session is
  tried again once an hour (`park_retry`) or when the recorder restarts,
  and is reported in the heartbeat's `parked` list and in the uploader's
  stats. A session the server does not know (`404`) is not parked: it is
  registered again.
- The server refuses one segment as it is: `400`, `413`, `422`, or the
  error code `limit_exceeded` with any status (too large, over the
  session's index limit, invalid). Only that segment is set aside, as
  *refused*. Its files stay, it is not marked lost, and the rest of its
  session uploads normally. It is offered again once per park interval, in
  case the server's limits were raised, and once after a restart. It shows
  in the stats (`refused_segments`), in the heartbeat's `refused` list,
  and as one `segment_refused` event with detail
  `{"index": 7, "reason": "..."}` per distinct reason.

Neither ever deletes a file. A session with a refused segment does not
reach `complete` on the server until the segment is accepted or given up.

### Files that are not there

A sealed segment has two local files: the video and the events file. The
recorder's journal records the size and SHA-256 of the video, and the
size, SHA-256 and event count of the events file, when the segment is
sealed. Before anything of a segment is sent (also when an interrupted
upload is resumed) the uploader looks for both files. A file that is not
found is one of two things:

- **Out of sight.** Its folder cannot be seen either and may only be away:
  an unplugged or not yet mounted volume, a network share that is down.
- **Gone.** Its session folder is there without the file, or the session
  folder itself is missing from a recordings folder that is there. This
  is what a deleted file looks like, and also a file or folder that is
  being renamed, moved or restored.

A file that is out of sight is never given up. The segment is retried
with backoff (up to five minutes between tries) for as long as it takes,
and nothing is read or hashed for such a try.

A file that is gone is not given up at once either, because of the
renames and moves that look the same. It gets a grace period,
`absence_grace`, one hour by default:

1. The first look that finds the file gone starts the wait and writes
   it to the journal (on the segment's row, per file: `video_gone_ms` or
   `events_gone_ms`, the time of that look; `video_look_ms` or
   `events_look_ms`, the time of the latest look; `video_waited_ms` or
   `events_waited_ms`, how long has been waited). The segment stays
   `sealed` and in the backlog; nothing is uploaded and the server is
   told nothing. Its `last_error` says what is missing, and the stats
   count it in `waiting_for_files_segments`. Waiting is not a failed
   upload: `last_error` is written when the wait begins, not on every
   look, and the looks do not count in the row's `attempts`.
2. The segment is looked at again every `absence_relook` (a minute by
   default). A look that finds the file ends the wait, clears the
   record, and the segment is uploaded as if nothing had happened. A
   look that finds the file out of sight also ends the wait: if the file
   is found gone again later, the grace period starts over.
3. Each look that finds the file gone adds the time since the look
   before it to the wait, but at most three times `absence_relook`. When
   the wait reaches `absence_grace`, the file is given up (below).

The wait therefore counts time in which the recorder was looking, not
time on the clock. Time in which it was not running, the machine was
switched off or asleep, or by which the clock was set forward, adds at
most those three relooks, however long it was: a folder that was seen
gone once in the evening is not given up by the first look after the
machine is switched on the next morning. A clock that was set back adds
nothing. The wait is in the journal, so restarting the recorder does not
start it over. On the clock, the wait is never shorter than
`absence_grace`; it is longer by whatever time nobody looked.

The video is hashed only after both files have been found, so a segment
that waits costs a look per try, not a read of the recording. A video
that is there but is not the bytes that were sealed is not waited for:
the segment is given up as lost at once.

Crash recovery at startup leaves sealed segments with a missing file to
this procedure; it does not give them up itself.

#### A video that is given up

The segment becomes `lost` in the journal and a `segment_lost` event
with detail `{"index": 7, "reason": "segment file is missing"}` tells the
server, which records the loss and lets the watermark pass the index.
The journal keeps the time the file was first seen gone, which marks
this loss as one for a missing file.

Such a segment is looked for again every `absence_relook`. If its file is
back and has the size and SHA-256 that were sealed:

| The server, asked for the segment's status, | the uploader |
|---|---|
| has no row for it, does not know the session, or holds it as `pending` or `failed` (the tombstone never arrived) | takes the loss back: the row is `sealed` again, a `segment_lost` event that was not sent yet is withdrawn, one `segment_recovered` event with detail `{"index": 7}` is logged, and the segment is uploaded |
| holds it as `uploaded` or `verified` | the same; the upload finds the bytes already there |
| holds it as `lost` | changes nothing. A loss the server has recorded is final there, and uploads for the index are refused. The file stays on disk and is never deleted; the segment is listed in the stats (`lost_files_kept`) and in the heartbeat, and one `lost_file_kept` event with detail `{"index": 7, "reason": "..."}` is logged |
| does not answer | changes nothing; asked again at the next look |

A `segment_lost` event that has not been sent yet is held back while its
file is on disk again, until that look has decided. What a file in the
place of the video is taken for:

| The file | is |
|---|---|
| has the sealed size and SHA-256 | the sealed file: the server is asked, as above |
| is longer than the sealed file | another file: left alone, the loss stands, the event is sent |
| has the sealed size and another SHA-256, and had that same SHA-256 the last three times it was read | another file, as above |
| has the sealed size and another SHA-256, read fewer than three times or with bytes that changed since | not decided |
| is shorter than the sealed file | not decided |
| cannot be read | not decided |

The undecided cases are what a file looks like while it is being copied
back (a copy that grows the file, or one that gives it its full size
first and fills it in), or while another program has it open. Such a
file is looked at again at every look, and the `segment_lost` event
stays held back.

An undecided file is read again no sooner than `absence_relook` after it
was last read, however often the recorder's loop runs in between (a held
event asks for a look on every pass, and every sealed segment wakes the
loop). So the three reads that make a file of the sealed size another
file span at least two times `absence_relook`: two minutes by default.
What is compared across them is the SHA-256 of the bytes, not the
modification time, which a file system may leave unchanged while the
writer still has the file open.

It is not held back for ever. The journal counts for how long the event
of a segment has been held back over an undecided file
(`returned_look_ms` and `returned_waited_ms` on the segment's row), in
the same way as the grace period: each look adds the time since the look
before it, at most three times `absence_relook`. The count goes on
across restarts and whatever the file does in the meantime (it grows, it
is written to, it goes away and comes back). When it reaches
`absence_grace`, a file that is not the sealed one is taken for another
file: the event is sent and the loss stands. The count ends only when
the loss is taken back. A copy back whose undecided time adds up to more
than `absence_grace` therefore ends with the segment lost on the server
and its file kept on the device, also if the copy completes later.

#### An events file that is given up

What happens depends on what the journal recorded when the segment was
sealed:

| The events file is gone, and | the uploader |
|---|---|
| the journal recorded events in it | waits out the grace period as above; then uploads the video with an empty events file, `events_status` `missing` and `events_count` 0, and logs one `events_lost` event |
| the journal recorded an empty file | uploads an empty file (the same bytes), at once |
| the journal recorded nothing | uploads an empty file with `events_status` `missing` (or `paused`), at once |

The journal has no record for segments sealed by a recorder older than
this record, and for segments whose events file could not be read at
seal. A lost events file therefore costs the events of one segment and
nothing else: the video is uploaded and verified, the watermark passes
the index, and the rest of the session follows.

The segment is flagged, and the `events_lost` event logged, when the
server has agreed to take the video with the empty events file, not
when the grace period ends. The server can refuse the empty file: it may
already hold this very video, `uploaded` or `verified`, with an events
file. That happens when an upload was completed and the recorder stopped
(or lost the answer) before its journal said so, and the events file was
deleted before the next try. See "A segment the server already holds"
below.

The event is logged once each time a segment's events file is given up,
in the same journal transaction that flags the segment, and is sent to
the server like any other event:

```json
{"kind": "events_lost",
 "detail": {"index": 7, "sealed_count": 212, "sealed_size": 18044,
            "sealed_sha256": "64 hex"}}
```

`sealed_count`, `sealed_size` and `sealed_sha256` are what the journal
recorded of the file at seal. On the server the segment is `verified`
with `events_status` `missing`, `events_size` 0 and `events_count` 0, and
the event is in the session's events: together they say that the
segment's input events existed and were lost on the device, as opposed to
a segment that never had any. The dashboard lists such segments in the
session's facts and shows the event with its numbers.

The journal keeps its seal-time record of the events file. The segment
is listed in the stats (`events_lost_segments`) and in the heartbeat
(`events_lost`) for as long as its row is in the journal.

If the events file comes back:

- **Within the grace period:** the wait ends and the segment is uploaded
  with the file. No event is logged.
- **After it was given up, before the upload was completed:** the file
  goes up with the video after all. If it is, by its SHA-256, the file
  that was sealed, the journal takes the flag back and logs one
  `events_found` event with detail `{"index": 7}`; any other file in its
  place goes up as it is and the flag stays. (If the server already
  holds the video with the empty events file, that upload stands, and
  the next case applies.) The flag is also taken back, with the same
  event, when the server turns out to hold the video with the sealed
  events from an earlier upload. If the upload is rejected afterwards
  and the file is gone again when it is retried, it is given up again
  and a second `events_lost` event is logged.
- **After the video went up as `missing`:** nothing is uploaded again
  and nothing is deleted. Pruning keeps both files, because the server
  does not hold these events (see "Local pruning", condition 5); the
  stats and the heartbeat show the segment with `file_returned: true`.

A video that went up without its sealed events is never pruned, whether
or not the events file comes back: condition 5 cannot hold for it. It
stays on the device, with its journal row, for someone to look at.

#### A segment the server already holds

The server answers `409` to the start of an upload when it already holds
the index, `uploaded` or `verified`, with other files than the ones
offered. The recorder then reads the server's row for the index.

If the row is about another video (another SHA-256 or size), the
conflict is retried with backoff, and the segment's `last_error` says
so.

If the row is about the video that was sealed, the server has the
segment, from an upload whose completion the journal never recorded (the
recorder stopped, or lost the answer, right after it), and only the
events file differs from what the recorder has to offer now. An uploaded
events file is never replaced, so nothing can be sent any more. The
segment becomes `uploaded` in the journal, and what is said about its
events follows from the events file the server's row names:

| The server holds | the recorder |
|---|---|
| the events file that was sealed (same SHA-256 and size) | marks the segment `uploaded`. Nothing was lost and no event is logged. If the events file had been given up earlier, the flag is taken back and one `events_found` event is logged |
| an empty events file, and the journal sealed events | flags the segment and logs one `events_lost` event, as for an events file that is given up (unless that was done already), and marks it `uploaded`. An events file on disk stays there |
| the events file that was just offered (another start of the same upload got there first) | marks the segment `uploaded`. No event is logged |
| some events file, while there is none on disk and the journal has no seal-time record | marks the segment `uploaded`. Nothing is known to be wrong, and no event is logged |
| any other events file, or its row does not say | marks the segment `uploaded` and logs one `events_mismatch` event. Nothing is flagged as lost or found |

```json
{"kind": "events_mismatch",
 "detail": {"index": 7, "reason": "...",
            "server_events_sha256": "64 hex", "server_events_size": 1204,
            "sealed_events_sha256": "64 hex", "local_events": "present"}}
```

The rows are tried from the top, and the first that applies decides.
`sealed_events_sha256` is `null` when the journal has no seal-time
record; `local_events` is `present` or `missing`.

Where the server holds an empty file or a mismatching one, it does not
hold the events of this segment. Its local files are then kept, never
pruned, in two cases: the journal has a seal-time record of the events
file, or an events file is on disk (condition 5 of "Local pruning"
cannot hold in either). With neither, there is nothing on the device
that the server lacks, and the video is pruned like any other once the
server has verified it.

### Local pruning

The recorder deletes the local files of segments the server has verified.
It is on by default: `local_retention` is 24 hours, and expired files are
looked for once a minute (`prune_interval`). `local_retention: None`
turns it off and keeps every file. The journal keeps the segment's row
(flagged as pruned) until its whole session is finished with.

A segment has two local files, the video and the events file, and
nothing else is ever deleted by pruning. Pruning fails closed: the files
are deleted only when all of the following hold in the same prune pass:

1. The journal has the segment as verified for at least `local_retention`.
2. A watermark fetched from the server in this pass (never one remembered
   from a long poll or an earlier pass) names this session and this
   device and puts the index below `final_through`.
3. A segments range read in this pass shows the row for exactly that
   index as `verified`, with the `sha256` and `size_bytes` the journal
   recorded for the video file.
4. The video file on disk, hashed in this pass, has that SHA-256 and
   size.
5. The events file on disk, hashed in this pass, has the row's
   `events_sha256` and `events_size`; and where the journal recorded the
   events file at seal, the row's values equal that record too. An events
   file that is certainly not on disk needs no confirmation of its own,
   but if the journal recorded one at seal, the row must hold exactly
   that.

What each deletion requires:

| What is deleted | Confirmation required |
|---|---|
| A segment's video file | 1 to 5: the server holds a verified copy of these very bytes, and of the segment's events |
| A segment's events file | 1 to 5: the server holds a verified copy of these very bytes |
| A session's rows in the journal | every verified segment's files were pruned as above (or are certainly gone), every event was sent, and a watermark fetched in this pass says the session is `complete` with the `segment_count` the journal holds |
| A session's folder | its journal rows were just removed, and it is empty. A folder with anything left in it stays |

Nothing else is deleted: files of segments that are `lost`, `refused` or
not yet verified are never touched, and the journal itself is not derived
data that could be rebuilt from the files. A session's rows also stay in
the journal while the file of one of its segments that was given up as
lost for a missing file is on disk again (see "A video that is given
up"): the row is all that says what that file is.

If the video matches and the events file does not (condition 5), both
files stay. The recorder says so once per segment: an error in its stats,
a count in `prune_unconfirmed_segments`, and one `prune_unconfirmed` event
with detail `{"index": 7, "reason": "..."}`. This is what protects an
events file that was out of its folder when the segment was uploaded and
came back afterwards, and the video of a segment that went up without
the events sealed with it.

The cheap checks run first: the video is read and hashed last, only when
everything else would let the files go. A segment that was refused is
not read again on later passes while neither of its files (size and
modification time) nor the server's row has changed; the refusal simply
stands. A deletion is never decided from anything remembered: it always
follows a pass in which both files were hashed.

No answer, an answer about another session or device, a missing row, a
different state or a different checksum all mean the files stay. A
segment that was asked about and could not be pruned is set aside and
asked about again after ten minutes, then after twice as long each time,
up to six hours (and once after a restart). A server whose database was
restored from a backup, or that lost a segment for any reason, therefore
costs no local data: the recorder uploads again instead.

One pass asks about at most 8 sessions and reads at most 4 pages of rows
(4000 indexes) for each. The reads start at the first segment that is
neither pruned nor set aside, so segments that cannot be confirmed never
keep the pruner from the ones behind them; what a pass does not reach,
the next pass does. A session with nothing the server would vouch for
right now (everything above the watermark, or no answer) is looked at
again ten minutes later, sooner when a long poll reports that its
watermark moved.

A file that cannot be deleted (another program has it open, access is
denied) or read holds up only its own segment: the pass goes on with the
others, the segment is counted in `prune_failed_segments`, and it is
tried again after a few seconds, then less often, up to five minutes.

A session's journal rows and folder are removed only after all of its
files were pruned and a fresh watermark says the session is `complete`
with the `segment_count` the journal holds.

Files that cannot be seen are not files that are gone. If the recordings
folder is on storage that cannot be reached (an unplugged or not yet
mounted volume, a share that is down), the recorder changes nothing: no
segment is recorded as pruned or lost until the storage is back. A
missing file counts as deleted only while its session folder, or the
recordings folder with the journal in it, can be seen without it.

When the watermark says some of the indexes it passed were `lost`
(`lost_in_prefix` is not 0), the recorder reads the rows and marks each of
its segments by what the server says about that index. It never infers
which ones were lost from a count.

**Upgrading.** The journal gains three columns for the grace period
(schema version 4), four for the time waited (schema version 5) and two
for the time a `segment_lost` event has been held back over a returned
file (schema version 6). The changes are additive and applied when the
journal is opened; segments recorded before them read as never seen
gone. A wait that was running
under schema version 4 goes on with nothing waited yet, because that
version timed it by the clock alone. An older recorder refuses to open a
journal a newer one has written, as before.

A recorder that did not prune before starts with the
default: on its first pass after the upgrade it deletes the local files of
every segment that was verified more than 24 hours ago and that the
server still vouches for as above. Set `local_retention` to `None`, or to
a longer time, before the first start if the local copies are still
wanted.

## Server-side segment states

`pending` (upload started) → `uploaded` (multipart complete) → `verified`
(size + SHA-256 match for both the video and the events file, fMP4 probe
passes, fragment byte ranges and duration recorded) or `failed` (with
`error`). `lost` is set by a `segment_lost` event. Probe times come from
90 kHz ticks, so they are compared with `info` using a one-tick tolerance. Verification is a Postgres-backed job queue
(`FOR UPDATE SKIP LOCKED`), so several workers can run safely. A worker
takes live work (segments of sessions still recording) before backfill,
and within a priority takes one job per device in turn, so one device
with a long queue does not hold up the others. Claiming a job walks a
partial index on `(priority, device_id, run_at, id)` and costs a few index
probes per device with waiting work, not a scan of the queue.

## Response shapes

Shapes returned by the reference server (`server/`), in addition to the
contract above. Fields may be added; clients must ignore unknown fields.
`null` means "not known yet". Wall-clock times are RFC 3339 UTC.

### Server behaviour details

- Error codes added by the reference server:
  - `rate_limited` (429): only `POST /v1/devices`, see below.
  - `limit_exceeded`: a size cap (413) or a count quota (429), see
    "Limits". Retrying the same request is pointless.
  - `unavailable` (503): the server is at its concurrent request cap, the
    request missed its deadline, no database connection came free in time,
    or object storage could not be reached or said it is unavailable (in
    the last two cases with a `Retry-After` header, in seconds). Retry
    with backoff.
- `POST /v1/devices` is rate limited per client address (burst 10, then one
  attempt per 6 s, counted before the key is checked). IPv6 clients are
  grouped by /64. Over the limit: `429 {"error": "rate_limited", ...}`.
- `POST .../uploads` on resume checks that storage still has the multipart
  upload. If it was aborted (for example by a bucket lifecycle rule), the
  server creates a new one: the response's `upload_id` then differs from
  the one the client holds, and the client must discard its recorded parts.
- Presigned PUT URLs sign the exact `Content-Length` of their part or file.
  Storage rejects a body of any other size.
- `POST .../complete` requires the events file to have been `PUT` first
  (`400 invalid` otherwise) and the part list to be exactly
  `1..=n` for the stored layout (`400 invalid`). A `complete` for an upload
  id that is not the active one is `404 upload_expired`. A `complete` after
  verification `failed` is `409 conflict` (start a new upload instead).
- `POST .../uploads` for a `lost` segment is `409 conflict`. Other `409`s
  (a concurrent start or complete for the same segment, a different file
  already uploaded) are not final: a client checks the segment status and
  only gives up when the server says `lost`.
- Device tokens get `403 forbidden` for another device's session and `401`
  on viewer-only routes.
- Session state: `recording` may move to `stopped` or `interrupted`; a
  final state never changes (`409 conflict`), and repeating the current
  state is a no-op. With a final state the client may send the number of
  segments the session produced:
  `{"state": "stopped", "segment_count": 12}`. It is fixed once set
  (`409` for a different value), `400 invalid` if a segment with a higher
  index already exists, and afterwards any index at or above it is
  rejected. The playlist ends (`#EXT-X-ENDLIST`) only after the count is
  set: without it the server cannot know that no further segment will be
  registered. A client that reaches a final state before its last segment
  is sealed sends the state first and repeats it with `segment_count` once
  the count is known.

### Limits

Defaults; each is configurable (see `docs/deploy.md`).

| What | Default | Over the limit |
|---|---|---|
| Segment file (`info.size_bytes`) | 2 GiB (at most 5 GiB) | `413 limit_exceeded` at start |
| Events file | 64 MiB | `413 limit_exceeded` at start |
| Parts per upload | 1000 | `413 limit_exceeded` at start (raise `part_size`) |
| Segment index | 999999 | `400 invalid` |
| `info.duration_hns` | 36000000000 (1 hour, fixed) | `400 invalid` at start |
| `info.start_hns` | 3153600000000000 (10 years, fixed) | `400 invalid` at start |
| Segments per session | 100000 | `429 limit_exceeded` |
| New sessions per device per 24 h | 500 | `429 limit_exceeded` (re-registering an existing session is always allowed) |
| Events per session | 100000 | `429 limit_exceeded` (`segment_lost` is exempt) |
| Events in a `SessionDetail` | newest 1000 (fixed) | older ones through the events route |
| Events per page of the events route | 1000 (fixed, default 200) | `400 invalid` |
| Fragments per playlist response | 50000 (fixed) | the response stops before a segment and names it in `X-Segcap-Next-From` |
| Watermark long poll `wait` | 25 s (fixed) | `400 invalid` |
| Watermark long polls waiting, per device | 8 | answered at once with the current view |
| Watermark long polls waiting, viewer token | 256 | answered at once with the current view |
| Watermark long polls waiting, per process | 4096 | answered at once with the current view |
| Segment rows in a `SessionDetail` | first 500 (fixed) | the rest through the segments route |
| Segment rows per page of the segments route | 1000 (fixed, default 200) | `400 invalid` |
| Devices per page of `GET /v1/devices` | 500 (fixed, default 100) | `400 invalid` |
| `parked`, `refused`, `events_lost` and `lost_files_kept` entries in a heartbeat | 16 each (fixed) | the rest are dropped |
| Watermark feed `limit` | 1000 (fixed, default 100) | `400 invalid` |
| Sessions per list | 500 (default 50) | `400 invalid` |
| Event `detail` | 16 KiB | `413 limit_exceeded` |
| JSON request body | 256 KiB (fixed) | `413 limit_exceeded` |
| Concurrent requests per process | 512 | `503 unavailable` (a waiting long poll does not count) |
| Request deadline | 30 s | `503 unavailable` |

The verifier also enforces limits on what a file contains: at most 600
fragments and no fragment longer than 12 s. A file over either limit is
`failed` with `error_code: "limit_exceeded"`. The duration and start caps
above apply to the probed values too: a file that covers more than 1 hour,
or whose start (or any fragment's start) lies beyond the 10 year cap, is
`failed` with `error_code: "malformed"`.

The playlist bounds gap lengths on its own as well, whatever is stored: one
lost segment's gap, and the hole shared by a run of lost segments, is at
most 1 hour, and all gaps of one playlist together at most 24 hours (gaps
past that have length zero).

### Verification failures

`failed` is definite: the server holds the bytes and they are wrong. The
segment status then carries an `error_code`:

| `error_code` | Meaning |
|---|---|
| `size_mismatch` | A stored object's size differs from the declared size |
| `checksum_mismatch` | A SHA-256 differs from the declared one |
| `malformed` | The file is not a valid fMP4 segment, its probe disagrees with `info`, its times exceed the duration or start cap, or it repeatedly crashed or hung the verifier |
| `limit_exceeded` | Too many fragments, or a fragment longer than 12 s |

Transient trouble (storage or database unavailable, a worker restart) never
fails a segment: it stays `uploaded` and the job is retried with backoff
(capped at 10 minutes) for as long as it takes. A client must keep waiting
for an `uploaded` segment and never give up on it after a timeout.

Order of verification: segments uploaded while their session is `recording`
are verified before the backlog of ended sessions, and within each class
devices take turns, so one device's burst cannot starve another's.

If the uploaded original is gone but this upload's verified copy exists (a
worker died after copying and before recording its verdict), the copy is
verified in its place. Verified copies of uploads that were later replaced
(a re-upload after `failed`, a tombstone) are deleted when the segment's
current upload is verified, and by a background sweep.

### Events integrity

The events file is checked like the video: size and SHA-256 must match
what the upload declared, or the segment is `failed`. Beyond that the
verifier reads the file (up to 16 MiB of it) as JSON Lines and records two
facts per segment, shown in `SessionDetail`:

- `events_sha256`, `events_size`: the checksum and size the upload
  declared, which the verifier found in the stored bytes. They name the
  events file the server holds for the segment.
- `events_count`: lines that are JSON objects.
- `events_status`: the client's declared status (`ok`, `missing`, `paused`,
  `dropped:<n>`; `ok` if it declared none), unless the bytes say otherwise:
  `invalid:<n>` when `n` non-empty lines are not JSON objects (a torn or
  overlong line), or `count_mismatch` when the count differs from the
  declared `events_count`.

`invalid` and `count_mismatch` do not fail the segment: the bytes are the
ones the client hashed, so a re-upload could not repair them, and failing
would throw away good video. They flag the segment for whoever consumes
the events.

### `POST /v1/devices` → `201`
```json
{"device_id": "0193f1c2-...", "token": "sct_<43 base64url chars>"}
```

### `GET /v1/sessions/{id}/segments/{index}` → `200`
```json
{"index": 3, "state": "failed", "error_code": "checksum_mismatch",
 "error": "video sha256 is ..., expected ..."}
```
`error_code` is `null` unless the state is `failed`.

### `GET /v1/devices` → `200`
```json
{"devices": [{
  "device_id": "uuid", "name": "DESKTOP-ABC", "os_version": "Windows 11 26100",
  "created_at": "2026-12-05T10:00:00Z", "last_seen_at": "2026-12-05T10:05:00Z",
  "last_heartbeat": {"session_id": "uuid or null", "backlog_segments": 3,
    "backlog_bytes": 51200000, "cpu_percent": 4.2, "gpu_percent": 7.0,
    "encoder": "...", "app_version": "0.1.0", "received_at": "2026-12-05T10:05:00Z",
    "last_sealed_index": 1260, "sealed_hns": 50440000000, "parked": []},
  "watermark": {
    "oldest_incomplete": {"session_id": "uuid", "state": "recording",
      "segment_count": null, "final_through": 1256, "watermark_hns": 50200000000},
    "sessions_behind": 1,
    "recorded_head": {"session_id": "uuid", "last_sealed_index": 1260,
      "sealed_hns": 50440000000, "reported_at": "2026-12-05T10:05:00Z"},
    "lag_seconds": 24.0
  }
}],
 "next_after": null}
```
`?limit=<1..500, default 100>&after=<cursor>`. `next_after` is the cursor
of the next page (pass it as `after`), `null` on the last page; cursors are
opaque. `last_heartbeat` also carries `refused`, `waiting_for_files`,
`events_lost` and `lost_files_kept` when the recorder sent them.
Ordered and paged by enrollment: `created_at`, newest first, then
`device_id`. Both are fixed when a device enrolls, so following
`next_after` lists every device exactly once whatever heartbeats arrive
meanwhile; a device that enrolls during the walk sorts before the first
page and is in the next walk. The order is not "most recently seen":
`last_seen_at` changes with every heartbeat and cannot be paged on. A
client that wants that order sorts the rows it fetched (the dashboard
does). `watermark` has the meaning
of `GET /v1/devices/{id}/watermark`, with a short form of
`oldest_incomplete` (ask the device or session watermark route for
`blocked_on`).

### `GET /v1/sessions?limit=50&device_id=<uuid>` → `200`
`limit` is 1 to 500 (default 50); `device_id` is optional. Newest first.
```json
{"sessions": [SessionSummary]}
```
`SessionSummary`:
```json
{
  "session_id": "uuid", "device_id": "uuid", "device_name": "DESKTOP-ABC",
  "state": "recording | stopped | interrupted",
  "started_at": "...", "created_at": "...", "updated_at": "...",
  "width": 1920, "height": 1080, "fps": 30, "video_codec": "h264",
  "encoder_name": "NVIDIA H.264 Encoder MFT", "hardware_encoder": true,
  "segment_count": 12,
  "segment_counts": {"total": 12, "pending": 1, "uploaded": 0, "verified": 10, "failed": 0, "lost": 1},
  "verified_duration_hns": 6000000000,
  "verified_bytes": 734003200,
  "final_through": 10, "lost_in_prefix": 1, "watermark_hns": 5400000000,
  "watermark_at": "2026-12-05T10:04:58.201443Z", "stale": false
}
```
`segment_count` is what the client declared with its final state (`null`
until then); `segment_counts` counts the rows the server has.
`final_through`, `lost_in_prefix`, `watermark_hns`, `watermark_at` (the
watermark route's `advanced_at`) and `stale` are the session's processed
watermark.

### `GET /v1/sessions/{id}` → `200` `SessionDetail`
All `SessionSummary` fields, plus:
```json
{
  "meta": SessionMeta,
  "segments": [{
    "index": 0, "state": "verified",
    "start_hns": 0, "duration_hns": 600000000, "size_bytes": 73400320,
    "sha256": "...", "recovered": false, "error": null, "error_code": null,
    "fragment_count": 30, "width": 1920, "height": 1080, "has_audio": true,
    "uploaded_at": "...", "verified_at": "...",
    "events_count": 212, "events_status": "ok",
    "events_sha256": "...", "events_size": 18233
  }],
  "events": [{"id": 9001, "client_event_id": 42, "kind": "crash_recovered", "detail": {}, "created_at": "..."}],
  "segments_next_from": null,
  "events_total": 1,
  "last_heartbeat": {"...": "as in GET /v1/devices"},
  "playlist_url": "https://segcap.example.com/v1/sessions/<id>/playlist.m3u8"
}
```
`duration_hns` is the probed duration once verified, the client's value
before. `playlist_url` is relative when `SEGCAP_PUBLIC_URL` is unset.
`events_count` and `events_status` are `null` until the segment is
verified unless the client declared them (see "Events integrity").
`events_sha256` and `events_size` are what the upload registered; on a
`verified` row they are checked against the stored bytes.

The response is bounded in events: `events` holds the newest 1000, oldest
first, and `events_total` says how many the session has. It is bounded in segments too: `segments` holds the first 500 rows by
index, and `segments_next_from` is the index to continue from with
`GET /v1/sessions/{id}/segments?from=` (`null` when the detail has them
all). Each element is a fixed-size summary without its fragment list.

### `GET /v1/sessions/{id}/events?before=<id>&limit=200` → `200`
```json
{"events": [{"id": 9001, "client_event_id": 42, "kind": "...", "detail": {}, "created_at": "..."}],
 "next_before": 8801}
```
Newest first, keyset-paged on the server's event `id`: pass `next_before`
as `before` for the next (older) page; it is `null` on the last page.

### `GET /v1/sessions/{id}/segments/{index}/events` → `200`
A JSON array with one element per line of the events file (`InputEvent`
objects, passed through as stored), streamed from the verifier's copy.
Only for `verified` segments (`404 not_found` otherwise): bytes that have
not been checked are never served. Lines that are not JSON objects (a line
torn by a crash) and lines over 1 MiB are skipped. `410 gone` once the
events file was deleted after its retention window.

#### Input event kinds

Every line is `{"t_hns": <session time, 100 ns>, "type": "<kind>", ...}`.
Readers must skip kinds they do not know and tolerate absent optional
fields: the capture client adds kinds and fields without a version bump.
The server stores and serves the lines as they are.

Input (recorded only while input logging is on):

| `type` | Fields |
|---|---|
| `mouse_move` | `x`, `y` (virtual-desktop physical pixels) |
| `mouse_button` | `x`, `y`, `button` (`left`, `right`, `middle`, `x1`, `x2`), `down`, optional `injected` |
| `mouse_wheel` | `x`, `y`, `delta`, `horizontal`, optional `injected` |
| `key` | `vk`, `scan`, `down`, `modifiers` `{ctrl, shift, alt, win}`, optional `injected` |
| `focus_change` | `app`, `title`, `pid`, optional `rect` `{left, top, width, height}`, optional `monitor_id` |
| `pointer_monitor` | `on_captured`, `x`, `y` |
| `input_logging` | `enabled` |

- `injected` is present (and `true`) only when the event was synthesised
  by software (`SendInput`, remote control, automation, some assistive
  tools) rather than produced by a physical device. Absent means `false`.
- `focus_change` is also emitted when the foreground window was moved or
  resized (once it has settled). `rect` is the window rectangle in
  virtual-desktop physical pixels; `monitor_id` is the stable id of the
  monitor showing most of the window, when it is part of the topology in
  the latest `display_geometry`. A window can therefore be told to be on a
  monitor other than the recorded one.
- `pointer_monitor` is emitted when the pointer enters or leaves the
  recorded monitor (and once at the start). While `on_captured` is `false`
  the pointer, and whatever is clicked, is not visible in the video.

Context (recorded regardless of input logging; they carry no user input):

| `type` | Fields |
|---|---|
| `display_geometry` | see below |
| `session_locked`, `session_unlocked` | none |
| `input_blind` | optional `foreground_elevated` |
| `input_restored` | none |
| `audio_endpoint` | `state` (`opened`, `lost`, `restored`, `unavailable`), optional `device`, optional `format` |
| `video_gap` | `start_hns`, `duration_hns`, `dropped_frames` |
| `redaction_started`, `redaction_ended` | `reason` (`password_field`, `blocked_app`, `not_allowed_app`, `secure_desktop`, `unknown_app`, `unknown_focus`), `scope` (`keys` or `all`), optional `continued` (`true`) |
| `input_redacted` | `start_hns`, `duration_hns`, `keys`, `pointer` |

A reader must accept event types it does not know and skip them: new
context events are added without a version change. (`segcap-core` reads
them as `unknown`.)

- `display_geometry` is emitted at `t_hns` 0 and again whenever anything
  in it changes (resolution, monitor layout, cursor compositing). Fields:
  `monitor_id` (stable id of the recorded monitor), `monitor_rect`
  (`{left, top, width, height}` in virtual-desktop physical pixels),
  `output_width`, `output_height` (encoded size), `content_rect` (where
  the monitor image sits inside the video frame; the rest is black),
  `native_width`, `native_height`, `monitor_name`, `dpi_scale`,
  `rotation_degrees`, `refresh_hz`, `hdr_active`, `capture_method`
  (`wgc` or `dxgi_duplication`), `cursor_in_video`, `keyboard_layout`
  (the input locale of the foreground window's thread as eight hex
  digits, for example `04090409`: language id in the low half, keyboard
  layout in the high half; a snapshot from when the event was written,
  recorded also while input logging is paused), `utc_offset_minutes`, and `topology`: every attached monitor as
  `{id, name, rect, primary}`. To map an event at `(x, y)` to a video
  pixel: if the point is outside `monitor_rect` it is not in the video;
  otherwise `px = content_rect.left + (x - monitor_rect.left) *
  content_rect.width / monitor_rect.width` (and the same for `y`).
- `session_locked` / `session_unlocked`: the workstation was locked or
  unlocked. Recording continues; the frames are black while it is locked
  (a `redaction_started` with the reason `secure_desktop` says so).
- `redaction_started` / `redaction_ended`: the recorder leaves something
  out on purpose between the two (see [privacy.md](privacy.md)). With
  `scope` `keys`, `key` events are not written. With `scope` `all`, the
  video frames are black, the audio is silent, `key`, `mouse_*` and
  `pointer_monitor` events are not written, and a `focus_change` carries
  `[redacted]` as `app` and `title`, `0` as `pid`, and no `rect` or
  `monitor_id`. At most one redaction is open at a time; a session that
  ends inside one has no `redaction_ended`. The events never name the
  application or window that caused them. Redactions of scope `all` are
  written even while input logging is paused, because they say why the
  video is black; those of scope `keys` are not. A reader should treat
  a `reason` or `scope` it does not know as scope `all`.
  A redaction that is open when a segment starts is announced again as
  that segment's first event: a `redaction_started` with the same
  `reason` and `scope`, `continued: true`, and the segment's start as
  its time. It does not begin a new redaction; it lets a reader that
  lost the segment with the real start see that this one begins inside
  a redaction. `continued` is left out when it is false.
  A `key` release whose press was recorded is written even inside a
  redaction, so no recorded key stays down across one.
- `input_redacted`: between `start_hns` and `start_hns + duration_hns`
  (at most about a second) `keys` key presses and `pointer` mouse button
  presses and wheel steps were not recorded. Like `video_gap` it is
  stamped when it was written, at or after the end of that stretch.
  Written only while input logging is on.
- `input_blind`: the OS reports user input that the recorder's hooks do
  not receive, typically because a window of an elevated process is in
  the foreground. Input events are missing from here until
  `input_restored`, which is written at the first input the hooks
  receive again: its `t_hns` is the time of that input, also while input
  logging is paused (the event says nothing else about it).
- `audio_endpoint`: the system audio device feeding the audio track.
  `unavailable` at the start means no output device existed; the track
  then holds silence until `restored`. Between `lost` and `restored` the
  track holds silence. `device` is a tag derived from the device id
  (`ep-` and eight hex digits): the same device gets the same tag, and
  the device's name is never recorded.
- `video_gap`: video is missing from `start_hns` for `duration_hns`:
  `dropped_frames` frame slots have no frame of their own, and the frame
  before them is shown meanwhile. Every such hole is declared, down to a
  single slot: the capture loop was late or held up, the encoder dropped
  frames it was given, or the disk could not keep up and whole GOPs were
  dropped. Video resumes at the event's `t_hns` (with a keyframe after
  dropped GOPs). When the hole is longer than 2 seconds the segment ends
  before it and the next segment starts after it, so consecutive
  segments of a session are not always contiguous: use each segment's
  `start_hns`. See [capture.md](capture.md).

#### Session event kinds written by the capture client

Sent through `POST /v1/sessions/{id}/events` like every other session
event (`kind` plus a `detail` object):

| `kind` | `detail` |
|---|---|
| `recorder_stopped` | `reason`, `restartable`, `message`, `segments`. Written once per session, when it ends. |
| `recorder_error` | `source`, `error`, `reason`. Only for non-restartable failures. |
| `display_geometry` | the same object as the `display_geometry` input event |
| `video_gaps` | `cause` (`capture_stalled`, `encoder_dropped` or `writer_backpressure`), `holes`, `dropped_frames`, `duration_hns`, `longest_hns`, `first_start_hns`, `last_end_hns`. A summary of the holes in the video of one cause: at most one per cause and minute of session time, and the rest when the session ends. Each hole is a `video_gap` input event of its own. |
| `trailing_input_events` | `after_segment` (index of the session's last segment, or `null`), `part`, `parts`, `events` (input events, each as a line of an events file), `omitted` (on the last part: how many events are in no part, because they did not fit or the journal refused a part; if the last part itself was refused, an event with the same `part`, empty `events` and `omitted` stands in for it). Input events that were still waiting when the session ended with no open segment: it ended between a video gap and the next keyframe. See below. |
| `session_continues` | `previous_session_id`, `reason`, `at`. Written by the tray app on a session it started on its own after the previous one was interrupted, and on a session it resumed at launch; `reason` is the previous session's stop reason (`session_end` after a restart or shutdown of Windows, `app_update` after an update), or `interrupted` when the app ended without stopping it (a crash, a power loss). |
| `gpu_converter_fallback` | `error`, `encoder`, `encoder_rebuilt` |
| `input_hooks_failed` | `error` |

An events file never changes once its segment is sealed: the client
records its digest at the seal and uploads it from that moment. Input events that arrive after
the last segment of a session was sealed (the `video_gap` declaration
itself, when the session ends before video resumes at a keyframe) are
therefore not appended to it. They are sent as `trailing_input_events`
session events, at most 12 KiB of events per part and at most 64 parts
per session. `after_segment` is the index of the session's last segment
(`null` for a session without one): the events are the ones that did
not go into its events file, and none of them lies before its end. An
event belongs to a segment when its `t_hns` is before the segment's end,
so the first of these is at or after it, not necessarily later. They
are not part of any segment's events and a dataset export, which reads
the events files, does not contain them.

`reason` is one of `requested`, `session_end`, `app_update`, `suspend`,
`clock_jump`, `display_lost`, `device_lost`, `encoder_changed`,
`segmenter_stall`, `write_error`, `error`. `session_end` and `app_update`
are ends made by the system on the user's behalf (Windows signing out,
restarting or shutting down; an update of the tray app), not stops by
the user. `restartable` is true for `suspend`, `clock_jump`,
`display_lost`, `device_lost` and `encoder_changed`: the recording was
interrupted by something a new session recovers from, and the client is
expected to start one. See [capture.md](capture.md).

### `GET /v1/sessions/{id}/segments/{index}/media` → `302`
The stable media URI the playlist lists. Answers `302 Found` with
`Location: <presigned GET of the verified copy>` and
`Cache-Control: no-store`, so the playlist never changes and its links
never expire. `404 not_found` unless the segment is `verified`; `410 gone`
once the segment file was deleted after its retention window (the segment
stays `verified`; the playlist lists its fragments as gaps from then on).
Players must not forward the viewer token to the storage host when
following the redirect. Browsers and hls.js do not; a custom loader that
copies headers must drop `Authorization` for other origins.

### Storage routes

Viewer token. What the numbers mean, and the storage job they describe,
is in `docs/storage.md`.

`GET /v1/storage` → `200`

```json
{
  "stored": {"video_bytes": 0, "events_bytes": 0, "derived_bytes": 0,
             "total_bytes": 0, "segments": 0},
  "cost": {"price_per_gb_month": null, "estimated_monthly": null,
           "bytes_per_gb": 1000000000.0},
  "job": {"mode": "dry_run", "interval_secs": 3600,
          "orphan_min_age_secs": 86400,
          "orphan_copy_min_age_secs": 2592000, "max_orphan_copies": 100,
          "max_orphan_copy_percent": 10, "multipart_max_age_secs": 604800,
          "failed_grace_secs": 604800, "retention_video_days": null,
          "retention_events_days": null, "max_deletes_per_run": 10000},
  "deployment_id": "6f2b1c1e-58a4-4a52-9d0e-0c8a3a3f7b11",
  "last_run": null
}
```

`stored` counts the verified files that are in the bucket, by their
verified sizes; `derived_bytes` is always 0 (nothing derived is stored).
`cost` is `null` twice unless `SEGCAP_STORAGE_PRICE_PER_GB_MONTH` is set.
`job.mode` is `off`, `dry_run` or `enforce`. `deployment_id` identifies
this database; the bucket's marker object must name it before the job
deletes anything. `last_run` is the newest finished run of the storage
job by any instance:
`{"id", "started_at", "finished_at", "mode", "error", "stats"}`, where
`mode` is the mode the run ended up in (`dry_run` for a run that was
asked to enforce and refused) and `stats` holds what the run listed and
did: `uploads`, `verified_video`, `verified_events`, `unknown` and
`unexplained_copies` as `{"objects", "bytes"}`, `multipart_uploads`,
the maps `eligible`, `removed`, `young` and `refused` from reason to
`{"objects", "bytes"}`, `missing`, `rechecked_kept`, `errors`,
`limit_reached`, `binding` (`bound`, `unmarked_empty`, `adoptable` or a
refusal cause) and `refusals` (a list of causes: `marker_absent`,
`marker_unreadable`, `marker_mismatch`, `database_rewound`,
`adopt_mismatch`, `orphan_share`; empty when the run declined
nothing), `marker` (what the bucket's marker said: `none`,
`unreadable` or `<deployment id>:<enforce_seq>`; empty if it could not
be read) and `adopt_setting_stale` (`SEGCAP_STORAGE_ADOPT_BUCKET` is
set although the bucket is already bound).

`GET /v1/storage/devices?limit=<1..1000, default 100>&after=<device id>` → `200`
`{"devices": [{"device_id", "name", "sessions", "segments", "video_bytes",
"events_bytes", "derived_bytes", "total_bytes", "estimated_monthly"}],
"next_after"}`, by device id. Every device is listed, also those that
store nothing. Pass `next_after` as `after`; it is `null` on the last page.

`GET /v1/storage/sessions?device_id=<uuid>&limit=<1..1000, default 100>&after=<session id>` → `200`
`{"sessions": [{"session_id", "device_id", "state", "started_at",
"segments", "video_bytes", "events_bytes", "derived_bytes", "total_bytes",
"estimated_monthly"}], "next_after"}`, by session id.

`GET /v1/storage/audit?session_id=<uuid>&limit=<1..1000, default 100>&before=<id>` → `200`
`{"entries": [{"id", "run_id", "created_at", "action", "reason",
"object_key", "upload_id", "bytes", "session_id", "index", "device_id",
"dry_run", "completed_at", "detail"}], "next_before"}`, newest first.
`action` is `delete`, `abort`, `missing` or `refused`. `dry_run: true`
means the job only recorded what it would have done. `completed_at` is
when storage confirmed a removal; it is `null` on dry-run rows, on
`missing` and `refused` rows and on a removal that failed. A `refused`
row stands for a run, not an object: `reason` is the cause,
`object_key` is the marker's key or the prefix concerned, `session_id`
and `index` are `null`, and `detail` says what was found.

### `GET /v1/sessions/{id}/playlist.m3u8` → `200`
`Content-Type: application/vnd.apple.mpegurl`, `Cache-Control: no-store`.

The playlist is rendered from the session's stored final prefix (the
segments below `final_through`), so its cost does not depend on what is
still uploading. One response lists at most 50000 fragments: a longer
session's response stops just before a verified segment, carries no
`#EXT-X-ENDLIST`, and names that segment's index in the
`X-Segcap-Next-From` header. `?from=<index>` renders a playlist that starts
at that segment; `from` must name a verified segment (`400 invalid`
otherwise). Each page is a complete playlist of its own, and the
append-only rule below holds for every page. At the default 2 s fragments
the first page covers more than 27 hours.

Example for a stopped session whose segment 1 was lost:
```
#EXTM3U
#EXT-X-VERSION:7
#EXT-X-TARGETDURATION:12
#EXT-X-MEDIA-SEQUENCE:0
#EXT-X-PLAYLIST-TYPE:EVENT
#EXT-X-MAP:URI="segments/0/media",BYTERANGE="700@0"
#EXTINF:2.000000,
#EXT-X-BYTERANGE:1000@700
segments/0/media
#EXT-X-DISCONTINUITY
#EXT-X-GAP
#EXTINF:2.000000,
gap-000001-0.mp4
#EXT-X-DISCONTINUITY
#EXT-X-MAP:URI="segments/2/media",BYTERANGE="700@0"
...
#EXT-X-ENDLIST
```
Rules:

- Append-only: every rendering starts with the previous one; only
  `#EXT-X-ENDLIST` is ever added at the end. A property test in
  `server/src/playlist.rs` checks this over random histories. The one
  exception is retention (off by default, `docs/storage.md`): when a
  segment file is deleted, its entries change in place. Each of its
  fragments becomes `#EXT-X-GAP`, `#EXTINF` with the same duration, and
  a placeholder URI `expired-<index>-<n>.mp4`; its `#EXT-X-MAP` is
  dropped and its `#EXT-X-DISCONTINUITY` stays. The number of media
  segments, their durations and the number of discontinuities do not
  change, so media sequence numbers and timeline positions are the same
  before and after. If the first listed file is expired, the map of the
  first file that still exists is declared before it.
- The header is constant. `#EXT-X-TARGETDURATION` is always 12, and the
  verifier fails any segment with a longer fragment.
- Only the contiguous prefix of final (`verified` or `lost`) segments is
  listed. If segment 5 verifies before 4, neither 5 nor anything after it
  appears until 4 is final.
- Media URIs are relative paths to the media route above, never presigned
  URLs. Every time and byte range comes from the verifier's probe.
- Each segment file has its own init section, so every file after the
  first is preceded by `#EXT-X-DISCONTINUITY`. `#EXT-X-INDEPENDENT-SEGMENTS`
  is not declared.
- Lost segments become `#EXT-X-GAP` entries, cut into 10 s pieces plus a
  remainder. A run of lost segments is published once the next segment is
  verified (the hole between its neighbours' probed times is split evenly
  across the run) or, when the run is at the end, once the session has
  ended and declared its `segment_count` (the client's declared duration,
  else `segment_target_hns`). A gap's duration is stored when first
  published and never recomputed. Gap lengths are bounded: at most 1 hour
  per lost segment and per shared hole, 24 hours per playlist.
- A leading gap (segment 0 lost) is published together with the first
  verified segment, and that segment's `#EXT-X-MAP` is declared before the
  gap, so every entry has a map.
- `#EXT-X-ENDLIST` appears once the session is `stopped` or `interrupted`,
  its `segment_count` has been declared, and every index below the count
  is final. Never without a `segment_count`: until then more segments may
  be registered, and an ended playlist must not grow.
- Browser players fetch media from the storage host, so the bucket needs a
  CORS rule (see `docs/deploy.md`).
