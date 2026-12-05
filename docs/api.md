# segcap HTTP API (v1)

Contract between `segcap-uploader` (client) and `segcap-server`. JSON bodies,
UTF-8. All timestamps on the session clock are integers in HNS (100 ns).
Wall-clock times are RFC 3339 UTC strings.

## Auth

Every `/v1` request carries `Authorization: Bearer <token>`.

- **Device token**: issued by `POST /v1/devices` using the enrollment key
  (`SEGCAP_ENROLL_KEY` on the server). Stored by the client in its config.
- **Dashboard**: the dashboard uses the same API with a viewer token
  (`SEGCAP_VIEWER_TOKEN`), read-only routes only.

The client never sees storage credentials. All object access goes through
short-lived presigned URLs (default 15 minutes).

## Errors

Non-2xx responses have body `{"error": "<code>", "message": "<human text>"}`.
Codes: `unauthorized`, `not_found`, `conflict`, `invalid`, `upload_expired`,
`checksum_mismatch`, `internal`.

## Endpoints

### `POST /v1/devices`
Header `Authorization: Bearer <enroll key>`.
Body `{"name": "DESKTOP-ABC", "os_version": "Windows 11 26100"}`
→ `201 {"device_id": "<uuid>", "token": "<opaque>"}`

### `PUT /v1/sessions/{session_id}`
Idempotent register. Body: `SessionMeta` (see `crates/segcap-core/src/model.rs`).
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
- A different `sha256` for an existing index is `409 conflict`.

### `POST /v1/sessions/{session_id}/segments/{index}/complete`
Body `{"upload_id": "...", "parts": [{"part_number": 1, "etag": "\"abc\""}]}`
→ `202 {"state": "uploaded"}`. The server completes the multipart upload and
queues verification. `404 upload_expired` means the client must start over.

### `GET /v1/sessions/{session_id}/segments/{index}`
→ `200 {"index": 3, "state": "uploaded" | "verified" | "failed", "error": null}`
Client polls this (or the session) to move segments to `verified`.

### `POST /v1/sessions/{session_id}/events`
Client-side lifecycle events (crash recovered, encoder fallback, logging paused).
Body `{"kind": "crash_recovered", "detail": {...}, "client_event_id": 42}` → `204`.
Idempotent on `(session_id, client_event_id)`.

### `POST /v1/heartbeat`
Body:
```json
{"session_id": "... or null", "backlog_segments": 3, "backlog_bytes": 51200000,
 "cpu_percent": 4.2, "gpu_percent": 7.0, "encoder": "NVIDIA H.264 Encoder MFT",
 "app_version": "0.1.0"}
```
→ `204`

### Read routes (device or viewer token)
- `GET /v1/sessions?limit=50` → `{"sessions": [SessionSummary]}`
- `GET /v1/sessions/{id}` → `SessionDetail` (meta, state, segments with states,
  events, last heartbeat)
- `GET /v1/sessions/{id}/playlist.m3u8` → HLS media playlist over verified
  segments. Each segment is self-contained fMP4: the playlist uses
  `#EXT-X-MAP:URI="<presigned>",BYTERANGE="<init_len>@0"` per segment and
  `#EXT-X-BYTERANGE` for its fragments, presigned GET URLs, `#EXT-X-GAP` for
  `lost` segments, `#EXT-X-PLAYLIST-TYPE:EVENT` while recording and
  `#EXT-X-ENDLIST` once stopped/interrupted and all segments are final.
- `GET /v1/sessions/{id}/segments/{index}/events` → JSON array of `InputEvent`
- `GET /v1/devices` → devices with last heartbeat

### `GET /healthz` → `200 ok` (no auth)

## Server-side segment states

`pending` (upload started) → `uploaded` (multipart complete) → `verified`
(size + SHA-256 match, fMP4 probe passes, duration recorded) or `failed`
(with `error`). Verification is a Postgres-backed job queue
(`FOR UPDATE SKIP LOCKED`), so several workers can run safely.
