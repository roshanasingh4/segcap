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
