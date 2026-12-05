# segcap dashboard

Web dashboard for segcap sessions. Vanilla TypeScript, Vite and hls.js.
`segcap-server` serves the built files from `dashboard/dist` at `/`.
Design rationale: [`docs/design.md`](../docs/design.md).

```sh
npm ci
npm run dev        # http://localhost:5173, proxies /v1 to 127.0.0.1:8080
npm run build      # typecheck + build to dist/
npm run typecheck
npm test           # vitest: time mapping, density bucketing, segment states
```

Open `?demo=1` to use the in-repo sample dataset (`src/api/demo.ts`) with no
server. The live sample session grows in real time; the picture is simulated.

## Configuration

- **API base.** Same origin by default. Append `?api=https://host:port` once
  to point at another server; it is remembered in localStorage. `?api=`
  resets it.
- **Token.** The read routes need the viewer token (`SEGCAP_VIEWER_TOKEN`);
  device tokens are write-only. It is entered once and stored in
  localStorage. A `401` clears it and asks again with an explanation; a
  `403 forbidden` explains that a device token was used.
- **Deep links.** `#/s/<session id>?t=<seconds>` opens a session at a time.

## How playback maps to the timeline

The playlist is an EVENT playlist and lists only the contiguous prefix of
final segments (`verified`, or `lost` as `#EXT-X-GAP`). `lib/time.ts`
rebuilds the same prefix from the session's segment list to map video time
to session time. Segments after the prefix (`pending`, `uploaded`, `failed`,
or `verified` behind one of those) are still drawn on the timeline, dimmed
and underlined with a dashed bracket, and seeking there explains which
segment is holding the playlist back. Lost tombstones carry no timing; their
span is derived from the neighbouring segments (`normalizeSegments`).

## Expired presigned URLs

Segment URLs in the playlist are presigned and expire after about 15
minutes. While a session records, hls.js reloads the EVENT playlist every
target duration, so URLs stay fresh. A stopped session is a VOD playlist that
hls.js loads once, so a fragment request after expiry fails with `403`.
`HlsPlayer.onHlsError` (`src/components/player.ts`) catches fragment errors
with status 400, 401 or 403, stops loading, reloads the playlist (which
re-signs every URL) and restarts loading at the current position, keeping
play or pause state. Reloads are limited to one per 20 seconds so a real
permission error cannot loop. The bearer token is attached only to API-origin
`/v1/` requests, never to presigned object-store URLs.

## Response shapes

`src/api/types.ts` holds the dashboard's reading of the read routes
(`SessionSummary`, `SessionDetail`, `Device`). If the server's shapes
differ, adapt them in `src/api/client.ts`; nothing else talks to the network.
