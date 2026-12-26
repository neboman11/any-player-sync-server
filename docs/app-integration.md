# App Integration Guide

This document defines how Any Player apps (desktop + android) should integrate with the sync backend.

## Goals

- Keep app state consistent across clients.
- Avoid overwriting newer remote changes.
- Enable near-real-time updates between active clients.

## Synced domains

The server stores four JSON domains:

- `app_state`
- `playlists`
- `provider_configuration`
- `settings`

Each write increments a global `version`.

## Client startup flow

1. Generate a stable `client_id` per install/device.
2. Open WebSocket connection to `GET /v1/ws`.
3. Fetch snapshot with `GET /v1/snapshot`.
4. Hydrate local state from response.
5. Store returned `version` as `lastSyncedVersion`.

## Write flow (optimistic concurrency)

When writing any domain:

1. Send `PUT /v1/state/<namespace>` with:
   - `expected_version = lastSyncedVersion`
   - `client_id`
   - `data`
2. If response is `200`, update local domain and set `lastSyncedVersion = response.version`.
3. If response is `409`, a newer write exists:
   - fetch `GET /v1/snapshot`
   - merge or prefer server state based on domain policy
   - retry write if still needed

To change only some top-level app-state keys while the server already holds this client's queue,
send `PATCH /v1/state/app-state` with the same body. Keys in `data` overwrite the stored ones;
other keys are kept. Pass the version from your previous write as `expected_version` so a write
by another client turns the patch into a `409`. Servers without PATCH support answer `405`.

Recommended merge policy:
- `app_state`: prefer latest server by default
- `playlists`: merge by playlist ID where possible
- `provider_configuration`: server wins unless local user is actively editing credentials
- `settings`: key-level merge, server wins on conflict timestamp ties

## Realtime sync flow

On WebSocket event `state_updated`:

1. Ignore if `source_client_id == this_client_id`.
2. If `event.version <= lastSyncedVersion`, ignore.
3. Otherwise fetch `GET /v1/snapshot?since_version=<lastSyncedVersion>`:
   - if `304`, no-op
   - if `200`, apply snapshot and update `lastSyncedVersion`

## Payload contracts

### `PUT /v1/state/<namespace>`

```json
{
  "expected_version": 10,
  "client_id": "desktop-main",
  "data": { "...": "..." }
}
```

### `PUT /v1/snapshot`

```json
{
  "expected_version": 10,
  "client_id": "android-phone",
  "app_state": {},
  "playlists": [],
  "provider_configuration": {},
  "settings": {}
}
```

## Error handling

- `400`: invalid input/namespace.
- `409`: optimistic concurrency conflict.
- `500`: backend/storage issue.

All errors follow:

```json
{
  "error": {
    "code": "version_conflict",
    "message": "expected version 4, but current version is 5"
  }
}
```

## Security notes (for production)

The backend authenticates `/v1/*` requests with per-user bearer tokens and scopes synced state to the authenticated user. Use TLS and rate limits when exposing the service beyond a trusted local network.

You MUST only:
- run this backend directly on `localhost`/a strictly trusted local network **or**
- place it behind an authenticated, access-controlled reverse proxy that enforces API authentication and per-user account scoping.

For any non-localhost or production-like deployment, you MUST ensure at least:
- TLS termination
- API authentication (token/session or equivalent) enforced either by the backend or the proxy
- Per-user account scoping (separate rows/documents per user or tenant, not a single global state)
- Rate limiting and request size limits (set `MAX_BODY_SIZE` and proxy-level limits)

To allow browser requests from other origins, set `CORS_ALLOWED_ORIGINS` to a comma-separated list (e.g. `http://localhost:3000,http://localhost:4200`). If unset, cross-origin requests are rejected.

## DJ talk-over intros

All routes below require `Authorization: Bearer <token>`. Timings and exclusions
are scoped to that token's user. Use `track_key = "<source>:<id>"` with the
lowercase source name, for example `jellyfin:abc123`, `plex:42`, or `custom:123`.
The key may be at most 512 UTF-8 bytes; title and artist may each be at most
1000 UTF-8 bytes. Spotify tracks should use a plain DJ break without lookup.

`POST /v1/dj-intros/lookup`:

```json
{"track_key":"jellyfin:abc123","title":"Song","artist":"Artist","url":"https://media.example.net/Audio/abc123/stream","headers":{"X-Emby-Token":"…"}}
```

The `200` response is `{"track_key":"jellyfin:abc123","excluded":false,"vocal_onset_ms":12000,"manual":false,"analyzed_onset_ms":12000,"outro_ms":6500,"tail_silence_ms":2000}`.
`vocal_onset_ms` is the manual vocal start when one is set (`manual: true`),
otherwise the analyzed one; `analyzed_onset_ms` is always the analyzed value.
`outro_ms` is how long before the end of the track the audible part of its
fade-out is half done, including `tail_silence_ms`, or null when the track does
not fade out. The app may start a DJ break that much before the song ends.
`tail_silence_ms` is the end of the track after its music stops being heard (25 dB
below the level it falls from, or below -60 dBFS), or null when the whole track
was not fetched; the app may skip it when a DJ break follows.
A manual vocal start does not stop analysis, which also finds the fade-out and
trailing silence.
`url` may be null and `headers` may be omitted. `headers` holds the request
headers the app sends when streaming `url` (at most 16; `Range`, `Host`,
hop-by-hop and `Proxy-Authorization` are rejected). The server returns a cached
timing for the current analyzer version or fetches the track (up to 128 MiB)
from `url` with a two-minute fetch timeout, sending `headers` only to the URL's
origin, including across up to five redirects. Vocals are analyzed in the first
8 MiB; fade-outs are only detected when the whole track was fetched. The client
does not send audio bytes and should allow two minutes for a synchronous lookup.

If no vocals are found, the onset is the analyzed duration (at most 90 seconds).
A null onset means unknown; use a plain break. Missing URLs, missing
models, and fetch failures do not create cache entries; decode failures are
cached for the current analyzer version. `excluded: true` always means play the
song's intro clean, regardless of its timing.

- `GET /v1/dj-intros/exclusions` returns `200` with a newest-first array of
  `{"track_key":"jellyfin:abc123","title":"Song","artist":"Artist"}` objects.
- `PUT /v1/dj-intros/exclusions` takes the same object and returns `204`.
- `DELETE /v1/dj-intros/exclusions?track_key=jellyfin%3Aabc123` clears the flag and
  returns `204` even if it was already clear. It keeps any cached timing.

Manual vocal starts:

- `GET /v1/dj-intros/onsets` returns `200` with a newest-first array of
  `{"track_key":"jellyfin:abc123","title":"Song","artist":"Artist","vocal_onset_ms":21500}` objects.
- `PUT /v1/dj-intros/onsets` takes the same object and returns `204`.
  `vocal_onset_ms` must be 0–1800000 (30 minutes).
- `DELETE /v1/dj-intros/onsets?track_key=jellyfin%3Aabc123` clears it and returns
  `204` even if none was set. Lookups fall back to the analyzed timing.

See [server setup](../README.md#dj-talk-over-intros) for the Sherpa-ONNX model
download and `DJ_SPLEETER_VOCALS_MODEL` / `DJ_SPLEETER_ACCOMPANIMENT_MODEL`.

## Suggested app abstractions

Both apps should implement a sync client module with:

- `fetchSnapshot(): Promise<Snapshot>`
- `putNamespace(namespace, data, expectedVersion): Promise<UpdateResponse>`
- `subscribeUpdates(onEvent): Unsubscribe`
- `resolveConflict(local, remote, namespace): MergedData`

This keeps sync behavior consistent across desktop and android codebases.
