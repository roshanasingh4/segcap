# segcap dashboard

Web dashboard for segcap sessions. Vanilla TypeScript, Vite and hls.js.
`segcap-server` serves the built files from `dashboard/dist` at `/`.
Design rationale: [`docs/design.md`](../docs/design.md).

```sh
npm ci
npm run dev        # http://localhost:5173, proxies /v1 to 127.0.0.1:8080
npm run build      # typecheck + build to dist/
npm run typecheck
npm test           # vitest: API client, time mapping, density, segments, ledger, watermark
```

Open `?demo=1` to use the in-repo sample dataset (`src/api/demo.ts`) with no
server. The live sample session grows in real time; the picture is simulated.

Input events are loaded per segment, only for the visible window when zoomed
to 5 minutes or less, or two minutes either side of the playhead in the
whole-session view. Only per-second counts and focus runs are kept.

## Configuration

- **API server.** Same origin by default (the server serves this
  dashboard). A build can point elsewhere with `VITE_API_BASE`, and the token
  form has an optional server address. The address is never read from the
  page URL, so a crafted link cannot send the token to another host. It must
  be https, or plain http on localhost or 127.0.0.1, with no path, query or
  fragment (IPv6 literals are refused because CSP cannot name them).
- **Token.** The read routes need the viewer token (`SEGCAP_VIEWER_TOKEN`);
  device tokens are write-only. The token and its server address are stored
  together as one record, in session storage by default, or in local storage
  when "Keep me signed in on this browser" is ticked. Changing the address
  drops the token. A `401` clears it and asks again with an explanation; a
  `403 forbidden` explains that a device token was used.
- **Content Security Policy.** The production build adds a CSP meta tag
  (see `vite.config.ts`) and `referrer: no-referrer`.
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

## Media URLs and retries

The playlist lists stable API URLs, `/v1/sessions/{id}/segments/{index}/media`,
which answer `302` to a freshly presigned storage URL. hls.js sends the bearer
token only to API-origin `/v1/` URLs (playlist and media); browsers drop the
`Authorization` header on the cross-origin redirect, so storage never sees it.
Only browsers released from late 2023 (Safari 16.1, Firefox 111, Chrome 119)
strip `Authorization` on a cross-origin redirect, so a current browser is
required.
Storage must allow CORS (including `Range`) from the dashboard's origin.

`HlsPlayer.onHlsError` (`src/components/player.ts`):

- Playlist failures (load error, timeout, parse error, or no levels yet)
  reload the source; other network errors restart loading at the current
  position.
- A fragment that fails with 400, 401 or 403 also reloads the playlist. With
  stable media URLs this is a fallback that should rarely fire (an older
  server with presigned URLs in the playlist).
- hls.js retries a fragment at most twice itself; the dashboard's budget of
  five retries with exponential backoff (1, 2, 4, 8, 16 s) decides, and
  each retry shows "Trouble loading video. Retrying (n of 5)." A loaded
  fragment resets the count. Media errors get two recoveries, earned back
  after a minute of clean loading. Past that, loading stops and the page says
  "Playback stopped. Reload to try again." with a Reload button.
- Native HLS is not used: it cannot attach the token to the media URLs. A
  browser where hls.js cannot run (no Media Source Extensions) gets "This
  browser cannot play this recording. Use a current Chrome, Edge, Firefox or
  Safari."

When playback reaches the end of a finished session the page says "That is
the end of the recording."

## Response shapes

`src/api/types.ts` matches the server's "Response shapes" in `docs/api.md`
(`SessionSummary`, `SessionDetail`, `Device`). `src/api/client.ts` maps the
JSON with defaults for missing or null fields (`toSummary`, `toDetail`,
`toDevice`); the demo dataset goes through the same functions. Nothing else
talks to the network.

- **Client events** carry the server's receive time (`created_at`), not a
  session time. They are listed in the side panel by that time and placed on
  the timeline by the segment they name: `crash_recovered` at the end of its
  last salvaged segment (unless a recovered segment already marks the
  crash), events with `index` or `segment_index` at that segment's start.
  `segment_lost` needs no marker; the lost segment is drawn as a gap.
- **Input logging pauses** come from `input_logging` input events in loaded
  segments and are hatched on the input lane.
- **Segment events** are served for verified segments only. Others are not
  requested; a 404 or 409 counts as "no events yet" and is retried later,
  without an error.
- Old storage keys from earlier builds (`segcap.viewer_token`,
  `segcap.api_base`) are removed on load.
