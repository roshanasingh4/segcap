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
  `#EXT-X-MAP:URI="<presigned>",BYTERANGE="<init_len>@0"` per segment and
  `#EXT-X-BYTERANGE` for its fragments, presigned GET URLs, `#EXT-X-GAP` for
  `lost` segments, `#EXT-X-PLAYLIST-TYPE:EVENT` while recording and
  `#EXT-X-ENDLIST` once stopped/interrupted and all segments are final.
  An EVENT playlist is append-only, so it lists only the contiguous prefix
  of final (`verified` or `lost`) segments: if segment 5 verifies before 4,
  neither 5 nor anything after it appears until 4 is final. Every segment
  file has its own init section, so each one after the first is preceded by
  `#EXT-X-DISCONTINUITY`. Presigned URLs in the playlist expire; players
  reload the playlist to get fresh ones.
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

- `POST /v1/devices` is rate limited per client address (burst 10, then one
  attempt per 6 s, counted before the key is checked). Over the limit:
  `429 {"error": "rate_limited", ...}`. This is the only use of that code.
- `POST .../uploads` on resume checks that storage still has the multipart
  upload. If it was aborted (for example by a bucket lifecycle rule), the
  server creates a new one: the response's `upload_id` then differs from
  the one the client holds, and the client must discard its recorded parts.
- `POST .../complete` requires the events file to have been `PUT` first
  (`400 invalid` otherwise) and the part list to be exactly
  `1..=n` for the stored layout (`400 invalid`). A `complete` for an upload
  id that is not the active one is `404 upload_expired`. A `complete` after
  verification `failed` is `409 conflict` (start a new upload instead).
- `POST .../uploads` for a `lost` segment is `409 conflict`.
- Device tokens get `403 forbidden` for another device's session and `401`
  on viewer-only routes.

### `POST /v1/devices` → `201`
```json
{"device_id": "0193f1c2-...", "token": "sct_<43 base64url chars>"}
```

### `GET /v1/sessions/{id}/segments/{index}` → `200`
```json
{"index": 3, "state": "failed", "error": "checksum_mismatch: video sha256 is ..., expected ..."}
```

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
  "segment_counts": {"total": 12, "pending": 1, "uploaded": 0, "verified": 10, "failed": 0, "lost": 1},
  "verified_duration_hns": 6000000000,
  "verified_bytes": 734003200
}
```

### `GET /v1/sessions/{id}` → `200` `SessionDetail`
All `SessionSummary` fields, plus:
```json
{
  "meta": SessionMeta,
  "segments": [{
    "index": 0, "state": "verified",
    "start_hns": 0, "duration_hns": 600000000, "size_bytes": 73400320,
    "sha256": "...", "recovered": false, "error": null,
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
objects, passed through as stored). Only for `uploaded`/`verified`
segments (`404 not_found` otherwise). A line torn by a crash is skipped.

### `GET /v1/sessions/{id}/playlist.m3u8` → `200`
`Content-Type: application/vnd.apple.mpegurl`, `Cache-Control: no-store`.
Example for a stopped session whose segment 1 was lost:
```
#EXTM3U
#EXT-X-VERSION:7
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:0
#EXT-X-PLAYLIST-TYPE:EVENT
#EXT-X-INDEPENDENT-SEGMENTS
#EXT-X-MAP:URI="https://<presigned seg_000000.mp4>",BYTERANGE="700@0"
#EXTINF:2.000000,
#EXT-X-BYTERANGE:1000@700
https://<presigned seg_000000.mp4>
#EXT-X-DISCONTINUITY
#EXT-X-GAP
#EXTINF:2.000000,
gap-000001-0.mp4
#EXT-X-DISCONTINUITY
#EXT-X-MAP:URI="https://<presigned seg_000002.mp4>",BYTERANGE="700@0"
...
#EXT-X-ENDLIST
```
Gap durations come from the nearest non-lost neighbours (previous segment's
end, or 0, to the next segment's start), split evenly across consecutive
tombstones; while recording, a trailing gap whose end is unknown is
held back so it never changes length once published. Long gaps are split
into pieces no longer than the longest fragment, which keeps
`#EXT-X-TARGETDURATION` (the ceiling of the longest `#EXTINF`) stable. Gap
URIs are placeholders that players never fetch.
