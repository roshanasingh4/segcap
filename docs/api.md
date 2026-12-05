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

The client never sees storage credentials. All object access goes through
short-lived presigned URLs (default 15 minutes).

## Errors

Non-2xx responses have body `{"error": "<code>", "message": "<human text>"}`.
Clients branch on `error`, falling back to the HTTP status when the body is
not JSON (proxy errors, storage PUT failures).
Codes: `unauthorized`, `forbidden`, `not_found`, `conflict`, `invalid`, `upload_expired`,
`checksum_mismatch`, `internal`.

## Endpoints

### `POST /v1/devices`
Header `Authorization: Bearer <enroll key>`.
Body `{"name": "DESKTOP-ABC", "os_version": "Windows 11 26100"}`
→ `201 {"device_id": "<uuid>", "token": "<opaque>"}`

### `PUT /v1/sessions/{session_id}`
Idempotent register. Body: `SessionMeta` (see `crates/segcap-core/src/model.rs`).
The session is bound to the calling device. The path id must equal
`session_id` in the body. Ids are canonical lowercase hyphenated UUIDs; the
server parses and re-formats them before using them in keys or queries.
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
was on, yet there is no file; an empty one is uploaded in its place),
`paused` (input logging was off) or `dropped:<n>` (the recorder discarded
`n` events). Anything else is `400 invalid`. See "Events integrity".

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
announced with Postgres `NOTIFY`, with a 5 s re-check as a safety net).
It does count against the concurrent request limit.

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
 "parked": [{"session_id": "uuid", "reason": "server returned 403: forbidden: ..."}]}
```
→ `204`

`last_sealed_index`, `sealed_hns` and `parked` are optional.
`last_sealed_index` is the highest segment index of `session_id` the
recorder has sealed and `sealed_hns` the session time that segment ends at;
together they are the recorded head the device watermark measures lag
against. `parked` (at most 16 entries, reasons cut to 300 characters) lists
sessions the uploader has stopped sending because the server refuses them.
A heartbeat that names a session also keeps that session from being
flagged `stale`.

### Read routes (viewer token only)
- `GET /v1/sessions?limit=50` → `{"sessions": [SessionSummary]}`
- `GET /v1/sessions/{id}` → `SessionDetail` (meta, state, segments with states,
  the newest 1000 events, last heartbeat)
- `GET /v1/sessions/{id}/events?before=<id>&limit=<1..1000, default 200>` →
  the session's client events, newest first, paged
- `GET /v1/watermarks` → feed of watermark advances (see above)
- `GET /v1/sessions/{id}/playlist.m3u8` → HLS media playlist over verified
  segments. Each segment is self-contained fMP4: the playlist uses
  `#EXT-X-MAP:URI="segments/<index>/media",BYTERANGE="<init_len>@0"` per
  segment and `#EXT-X-BYTERANGE` for its fragments, `#EXT-X-GAP` for `lost`
  segments, and is always `#EXT-X-PLAYLIST-TYPE:EVENT`. Media URIs are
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
- `GET /v1/devices` → devices with last heartbeat and watermark

### `GET /healthz` → `200 ok` (no auth)
Liveness: the process is up.

### `GET /readyz` (no auth)
Readiness: `200 {"ready": true, "postgres": "ok", "bucket": "ok"}` when the
database answers a query and the bucket answers a `HeadBucket`, each within
2 s; otherwise `503` with `"unavailable"` for whichever failed. Use this for
load balancer health checks.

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
| `segcap_http_requests_in_flight` | gauge | API requests running right now |
| `segcap_segments_verified_total` | counter | segments verified |
| `segcap_segments_failed_total{code}` | counter | segments failed, by `error_code` |
| `segcap_watermark_advances_total` | counter | watermark advances |
| `segcap_stale_verified_copies_deleted_total` | counter | copies of replaced uploads deleted |
| `segcap_http_requests_total{method,route,status}` | counter | requests answered; `route` is the route template, never a path with ids |

## Server-side segment states

`pending` (upload started) → `uploaded` (multipart complete) → `verified`
(size + SHA-256 match for both the video and the events file, fMP4 probe
passes, fragment byte ranges and duration recorded) or `failed` (with
`error`). `lost` is set by a `segment_lost` event. Probe times come from
90 kHz ticks, so they are compared with `info` using a one-tick tolerance. Verification is a Postgres-backed job queue
(`FOR UPDATE SKIP LOCKED`), so several workers can run safely.

## Response shapes

Shapes returned by the reference server (`server/`), in addition to the
contract above. Fields may be added; clients must ignore unknown fields.
`null` means "not known yet". Wall-clock times are RFC 3339 UTC.

### Server behaviour details

- Error codes added by the reference server:
  - `rate_limited` (429): only `POST /v1/devices`, see below.
  - `limit_exceeded`: a size cap (413) or a count quota (429), see
    "Limits". Retrying the same request is pointless.
  - `unavailable` (503): the server is at its concurrent request cap or the
    request missed its deadline. Retry with backoff.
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
| Watermark feed `limit` | 1000 (fixed, default 100) | `400 invalid` |
| Sessions per list | 500 (default 50) | `400 invalid` |
| Event `detail` | 16 KiB | `413 limit_exceeded` |
| JSON request body | 256 KiB (fixed) | `413 limit_exceeded` |
| Concurrent requests per process | 512 | `503 unavailable` |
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
}]}
```
Ordered by `last_seen_at`, most recent first. `watermark` has the meaning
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
    "events_count": 212, "events_status": "ok"
  }],
  "events": [{"id": 9001, "client_event_id": 42, "kind": "crash_recovered", "detail": {}, "created_at": "..."}],
  "events_total": 1,
  "last_heartbeat": {"...": "as in GET /v1/devices"},
  "playlist_url": "https://segcap.example.com/v1/sessions/<id>/playlist.m3u8"
}
```
`duration_hns` is the probed duration once verified, the client's value
before. `playlist_url` is relative when `SEGCAP_PUBLIC_URL` is unset.
`events_count` and `events_status` are `null` until the segment is
verified (see "Events integrity").

The response is bounded in events: `events` holds the newest 1000, oldest
first, and `events_total` says how many the session has. `segments` has
one element per segment the server knows, at most the per-session segment
limit (100000 by default); each element is a fixed-size summary without
its fragment list.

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
torn by a crash) and lines over 1 MiB are skipped.

### `GET /v1/sessions/{id}/segments/{index}/media` → `302`
The stable media URI the playlist lists. Answers `302 Found` with
`Location: <presigned GET of the verified copy>` and
`Cache-Control: no-store`, so the playlist never changes and its links
never expire. `404 not_found` unless the segment is `verified`.
Players must not forward the viewer token to the storage host when
following the redirect. Browsers and hls.js do not; a custom loader that
copies headers must drop `Authorization` for other origins.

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
  `server/src/playlist.rs` checks this over random histories.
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
