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
  "part_size": 8388608
}
```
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
The client polls this to move segments to `verified`. On `failed` it
re-uploads (journal `Uploaded -> Sealed`); after its retry budget it marks the
segment `Lost` locally and reports `segment_lost`. Device tokens may call this
for their own sessions.

### `POST /v1/sessions/{session_id}/events`
Client-side lifecycle events (crash recovered, encoder fallback, logging paused).
Body `{"kind": "crash_recovered", "detail": {...}, "client_event_id": 42}` → `204`.
Idempotent on `(session_id, client_event_id)`.

Kind `segment_lost` with detail `{"index": 7, "reason": "..."}` is a
tombstone: the server records segment 7 as `lost` (creating the row if
needed) so the dashboard and playlist show the gap. The response is always
`204`; server state is authoritative. The tombstone is ignored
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
 "app_version": "0.1.0"}
```
→ `204`

### Read routes (viewer token only)
- `GET /v1/sessions?limit=50` → `{"sessions": [SessionSummary]}`
- `GET /v1/sessions/{id}` → `SessionDetail` (meta, state, segments with states,
  events, last heartbeat)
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
- `GET /v1/devices` → devices with last heartbeat

### `GET /healthz` → `200 ok` (no auth)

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
| Events per session | 100000 | `429 limit_exceeded` |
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
(capped at 10 minutes) for as long as it takes. A client must keep polling
an `uploaded` segment and never give up on it after a timeout.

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
    "encoder": "...", "app_version": "0.1.0", "received_at": "2026-12-05T10:05:00Z"}
}]}
```
Ordered by `last_seen_at`, most recent first.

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
  "verified_bytes": 734003200
}
```
`segment_count` is what the client declared with its final state (`null`
until then); `segment_counts` counts the rows the server has.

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
    "uploaded_at": "...", "verified_at": "..."
  }],
  "events": [{"client_event_id": 42, "kind": "crash_recovered", "detail": {}, "created_at": "..."}],
  "last_heartbeat": {"...": "as in GET /v1/devices"},
  "playlist_url": "https://segcap.example.com/v1/sessions/<id>/playlist.m3u8"
}
```
`duration_hns` is the probed duration once verified, the client's value
before. `playlist_url` is relative when `SEGCAP_PUBLIC_URL` is unset.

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
