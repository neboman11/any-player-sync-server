# Any Player Sync Server

A fast, lightweight backend for syncing Any Player app state across clients.

This service stores and syncs:
- app state
- playlists
- provider configuration
- general settings

## Tech stack

- Rust (`axum`, `tokio`)
- PostgreSQL (`sqlx`)
- WebSocket push notifications (`/v1/ws`)

## Run locally

```bash
cargo run
```

Environment variables:
- `BIND_ADDRESS` (default: `127.0.0.1:8080`)
- `DB_HOST` (default: `127.0.0.1`)
- `DB_PORT` (default: `5432`)
- `DB_USER` (default: `postgres`)
- `DB_PASSWORD` (default: `postgres`)
- `DB_NAME` (default: `any_player_sync`)
- `DB_SSLMODE` (default: `prefer`)
- `ADMIN_BOOTSTRAP_NAME` (default: `admin`)
- `ADMIN_BOOTSTRAP_TOKEN` (optional; if set, this token is activated for the bootstrap admin account)
- `DJ_MODEL_PATH` (optional; absolute path to the on-device AI DJ model `.task` file - see "AI DJ model hosting" below)
- `DJ_MODEL_VERSION` (default: `unversioned`; a label for the configured model, used by clients for cache-busting)
- `DJ_MODELS_MANIFEST_PATH` (optional; path to the operator-owned AI DJ script-model catalog JSON - see "Script model catalog" below)
- `DJ_VOICE_MODELS_MANIFEST_PATH` (optional; path to the operator-owned AI DJ voice catalog JSON - see "AI DJ neural voice hosting" below)
- `DJ_VOICE_MODEL_PATH` (optional single-voice compatibility fallback; absolute path to an AI DJ Piper/VITS voice bundle `.zip`)
- `DJ_VOICE_MODEL_VERSION` (default: `unversioned`; a label for the configured voice bundle, used by clients for cache-busting)
- `DJ_LLM_URL`, `DJ_LLM_MODEL`, `DJ_LLM_API_KEY`, `DJ_LLM_GGUF_PATH`, `DJ_TTS_URL`, `DJ_TTS_MODEL`, `DJ_TTS_VOICE`, `DJ_TTS_API_KEY`, `DJ_ESPEAK_DATA_DIR` (optional; server-side DJ break generation - see "Server-side AI DJ generation" below)
- `DJ_SPLEETER_VOCALS_MODEL`, `DJ_SPLEETER_ACCOMPANIMENT_MODEL` (optional; server-side vocal onset analysis)
- `LASTFM_API_KEY` (optional; enables Last.fm for DJ passages and as a fallback for Your Year genres)

Examples:

```bash
BIND_ADDRESS=0.0.0.0:8080 \
DB_HOST=127.0.0.1 \
DB_PORT=5432 \
DB_USER=postgres \
DB_PASSWORD=postgres \
DB_NAME=any_player_sync \
DB_SSLMODE=disable \
ADMIN_BOOTSTRAP_TOKEN=replace-with-strong-token \
cargo run
```

## Authentication and user isolation

All `/v1/*` sync endpoints require:

```http
Authorization: Bearer <token>
```

Each token is tied to a user. Snapshots and namespace updates are isolated per user, so one user's token cannot read or modify another user's sync state.

WebSocket auth:
- Preferred: `Authorization: Bearer <token>` header
- Browser fallback: `GET /v1/ws?token=<token>` (**avoid in production** — the token appears in access logs, browser history, and reverse-proxy logs)

## API summary

### Health

- `GET /health`

### Snapshot (all synced domains)

- `GET /v1/snapshot`
- `GET /v1/snapshot?since_version=<number>` returns `304 Not Modified` when unchanged
- `PUT /v1/snapshot`

`PUT /v1/snapshot` request body:

```json
{
  "expected_version": 2,
  "client_id": "desktop-abcd",
  "app_state": {},
  "playlists": [],
  "provider_configuration": {},
  "settings": {}
}
```

### Per-domain state

- `GET /v1/state/app-state`
- `PUT /v1/state/app-state`
- `PATCH /v1/state/app-state`
- `GET /v1/state/playlists`
- `PUT /v1/state/playlists`
- `GET /v1/state/provider-configuration`
- `PUT /v1/state/provider-configuration`
- `GET /v1/state/settings`
- `PUT /v1/state/settings`

`PUT /v1/state/*` request body:

```json
{
  "expected_version": 2,
  "client_id": "android-xyz",
  "data": {}
}
```

If `expected_version` is provided and does not match current server version, server returns `409`.

`PATCH /v1/state/app-state` takes the same body, but `data` must be an object: its top-level keys overwrite
the stored object's keys and all other keys are kept. Clients use it to send app-state playback
changes (state, position, current track) without resending the whole queue, passing the version
their last write returned as `expected_version`. If the merged app state exceeds `MAX_BODY_SIZE`,
the server rejects the patch with `413` without writing it. The response on success carries
`version`, `updated_at` and `namespace` but omits `data`.

### Listening history (Your Year)

These endpoints use the normal bearer token. History and settings are private to each user and shared across their devices.

| Endpoint | Request and result |
| --- | --- |
| `POST /v1/plays` | Send `{"client_id":"device-id","plays":[...]}` with at most 200 plays. A `200` response contains `{"accepted":n}`, counting all processed plays, even duplicates or plays discarded because of a pause or clear. Invalid batches return `400` with `error.code` set to `bad_request` and store nothing. |
| `GET /v1/plays/settings` | Returns `{"paused":false}` or `{"paused":true}`. |
| `PUT /v1/plays/settings` | Send and receive `{"paused":true}` or `{"paused":false}`. Late uploads are checked against when listening started. |
| `DELETE /v1/plays` | Clears the user's history and returns `204`. Plays started at or before the clear are ignored even if uploaded later. |
| `GET /v1/plays/review?year=2026` | Returns listening totals, top songs/artists/genres, genre coverage, available years, local month/hour breakdowns, and new artist discoveries. An empty year has zero totals and no top entries. |

Each play has `id`, `source` (`spotify`, `jellyfin`, `plex`, or `custom`), `track_id`,
`title`, `artist`, `album`, `duration_ms`, `image_url`, `started_at`, `ended_at`,
`utc_offset_minutes`, and `listened_ms`. Use RFC 3339 timestamps, milliseconds for durations,
and unique IDs for distinct plays. Overlapping reports for the same track from different devices
count once, with the larger listened time. Artwork is kept only for HTTPS Spotify image URLs.

For genre enrichment, the server sends **artist names only** to MusicBrainz and, if
`LASTFM_API_KEY` is set, to Last.fm when MusicBrainz doesn't supply genres. The shared cache
does not include user IDs, track names, or play times. Genre enrichment works without the
DJ embedding model.

### Realtime updates

- `GET /v1/ws` (WebSocket)

Message format:

```json
{
  "event_type": "state_updated",
  "namespace": "playlists",
  "version": 12,
  "updated_at": "2026-02-26T16:00:00Z",
  "source_client_id": "desktop-main"
}
```

## Admin UI

- `GET /admin` serves a basic admin web UI.
- Admin API endpoints are under `/v1/admin/*` and require an **admin** bearer token.

Supported admin operations:
- List users/tokens
- Create users
- Create tokens
- Revoke tokens
- Enable/disable users

## AI DJ model hosting

The Android app's optional "AI DJ" feature runs a small on-device LLM (e.g. Gemma 3 1B,
converted to a MediaPipe `.task` bundle) entirely on-device, but that file is too large
to ship in the app itself and requires accepting the model's own license. This server
never downloads, converts, or redistributes the model on your behalf - you place your
own license-accepted `.task` file on disk and point `DJ_MODEL_PATH` at it:

```bash
DJ_MODEL_PATH=/srv/any-player/dj-models/gemma3-1b-it-int4.task \
DJ_MODEL_VERSION=gemma3-1b-it-int4-v1 \
cargo run
```

Endpoints (both require the same `Authorization: Bearer <token>` as the sync API):
- `GET /v1/dj-model/info` - returns `{ "version", "size_bytes", "sha256" }`, or `404` if `DJ_MODEL_PATH` isn't set/readable.
- `GET /v1/dj-model/download` - streams the model file, honoring `Range` requests so an interrupted client download can resume.

The file's sha256 is hashed once at server startup, not per-request.

#### Script model catalog

To let users pick between several script models, set `DJ_MODELS_MANIFEST_PATH` to an
operator-owned JSON file. It follows the voice catalog rules below, with a `models` list,
and each `path` must end in `.task` (run by MediaPipe) or `.litertlm` (run by LiteRT-LM):

```json
{
  "default_id": "gemma3-1b",
  "models": [
    {
      "id": "gemma3-1b",
      "name": "Gemma 3 1B",
      "version": "gemma3-1b-it-int4-v1",
      "path": "/srv/any-player/dj-models/gemma3-1b-it-int4.task"
    },
    {
      "id": "gemma-4-e2b",
      "name": "Gemma 4 E2B",
      "version": "gemma-4-E2B-it-2026-05-04",
      "path": "/srv/any-player/dj-models/gemma-4-E2B-it.litertlm"
    }
  ]
}
```

Gemma 4 E2B is published as `gemma-4-E2B-it.litertlm` in the
`litert-community/gemma-4-E2B-it-litert-lm` Hugging Face repo (about 2.6 GB; about
1.7 GB of RAM on the CPU backend). Its `-web.task` file is a WebGPU build and does not
run on Android.

Catalog endpoints (same auth):
- `GET /v1/dj-models` - `{ "default_id", "models": [{ "id", "name", "version", "size_bytes", "sha256", "format" }] }`
- `GET /v1/dj-models/{model_id}/download`

Without a manifest, `DJ_MODEL_PATH` is served as a single model with ID `default`. The
`/v1/dj-model/*` endpoints above always serve the catalog's default model.

### AI DJ neural voice hosting

The Android app synthesizes the DJ's speech on-device using an offline neural TTS
engine ([sherpa-onnx](https://github.com/k2-fsa/sherpa-onnx) running a Piper/VITS
voice), for a more natural voice than the system TTS engine. As with the LLM model,
this server just hosts the file - you provide a zip containing `<voice>.onnx` +
`tokens.txt` (the shared `espeak-ng-data` phoneme tables ship inside the app itself,
since they're identical across voices) and point `DJ_VOICE_MODEL_PATH` at it:

```bash
DJ_VOICE_MODEL_PATH=/srv/any-player/dj-models/en_US-hfc_male-medium.zip \
DJ_VOICE_MODEL_VERSION=en_US-hfc_male-medium-v1 \
cargo run
```

The app keeps the downloaded bundle matching `DJ_VOICE_MODEL_VERSION` active, so changing
that version lets operators switch voices without an app release. The example uses the
single-speaker `vits-piper-en_US-hfc_male-medium` bundle; it uses speaker ID `0` and is
male-oriented. Validate the perceived depth on target hardware before deploying it.

Endpoints (same auth, same shape as the LLM model endpoints above):
- `GET /v1/dj-voice-model/info`
- `GET /v1/dj-voice-model/download`

#### Voice catalog deployment

Set `DJ_VOICE_MODELS_MANIFEST_PATH` to an operator-owned JSON file:

```json
{
  "default_id": "baritone",
  "voices": [
    {
      "id": "baritone",
      "name": "Deep Baritone",
      "version": "2026-09-06",
      "path": "/srv/any-player/dj-voices/baritone.zip"
    }
  ]
}
```

Every `path` is an absolute path on the server to an existing regular zip file.
Each zip is a complete voice bundle containing a `.onnx` model and
`tokens.txt`. A Kokoro bundle also contains `voices.bin` and may include a
`voice.json` that picks the speaker and pronunciation, so one multi-speaker model can
back several catalog voices:

```json
{"speaker_id": 14, "speed": 1.0, "lang": "en-us", "lexicons": ["lexicon-us-en.txt"]}
```

`lexicons` name files inside the zip. `lang` is an espeak-ng voice from the app's bundled
data (`en-us`, or `en` for British English). For example, the `kokoro-multi-lang-v1_0`
release from sherpa-onnx's `tts-models` gives speaker 14 `am_fenrir`, 18 `am_puck`,
3 `af_heart` and 26 `bm_george`. Each `id`, `version`, and optional `default_id` is 1-128 ASCII
bytes, starts with an ASCII letter or digit, and otherwise contains only ASCII
letters, digits, `.`, `_`, or `-`. IDs are unique, and `default_id`, when set,
must match an entry. Omitting `default_id` is valid and leaves selection to the
user. The server reads, validates, and hashes the catalog at startup; restart it
after changing the manifest or a bundle.

The operator is responsible for obtaining and complying with each bundle's
license. The catalog contains only configured bundles; other bundles are not
automatically available. Clients cannot provide arbitrary download URLs,
filesystem paths, or speaker-ID configuration.

On Android, open Settings, tap **Refresh voices**, select a catalog voice, tap
**Download** explicitly, wait until it is ready, then play. Refreshing or
selecting does not download the bundle.

If `DJ_VOICE_MODELS_MANIFEST_PATH` is unset, the existing
`DJ_VOICE_MODEL_PATH` and `DJ_VOICE_MODEL_VERSION` configuration remains a
compatible single voice with ID `default`. The legacy
`GET /v1/dj-voice-model/info` and `GET /v1/dj-voice-model/download` endpoints
remain available. With a manifest, those endpoints serve the optional default
voice and return `404` when no default is configured.

Catalog endpoints use the same bearer authentication as the legacy endpoints:

- `GET /v1/dj-voice-models`
- `GET /v1/dj-voice-models/{voice_id}/download`

### Server-side AI DJ generation

`POST /v1/dj-breaks` writes and voices one DJ break on the server, for apps set
to generate breaks on the sync server (the Android default). The body is
`{"title", "artist", "passages": [{"chunk_id", "text", "source"}], "voice_id", "max_seconds", "local_time", "previous": {"title", "artist", "passages"}}`
(passages as returned by `/v1/dj-passages`); the response is `audio/wav`, or
`204` when the fact check rejects both drafts. It answers `503` unless both a
script backend and a speech backend are configured. A URL wins when both of a
pair are set.

Optional `previous` is the song playing before the break. A full break opens
with a one-sentence comment on it, fact-checked against its own passages; without
passages, or when no comment passes the check, it only names the song. It is
ignored with `max_seconds`.

Optional `max_seconds` (3-60) asks for a 1-2 sentence break sized to fit a
song's instrumental opening. It shares a fun fact and names the song or artist
only when the fact needs it. The server converts it to a word budget, measures
the synthesized speech, and retries once with fewer words if it runs long. It
returns the last attempt either way, so clients must check the audio length.

Optional `local_time` is the listener's RFC 3339 date-time with offset (for
example `2026-12-13T19:42:05-06:00`). The script gets only the day and part of
day ("Sunday evening") as context and may mention it in passing. Scripts never
speak in the first person (I, me, we, us, our, ...); a draft that does is
rewritten, like one that fails the fact check. Non-Latin names (for example
Japanese titles) are romanized for the English voice after the fact check,
Hepburn for Japanese; if no usable reading comes back, the break is skipped
(`204`) rather than spoken wrongly.

Script (Gemma 4 recommended):

- `DJ_LLM_URL`: an OpenAI-compatible base URL such as `http://llama:8080/v1`
  (llama.cpp server, Ollama, vLLM). `DJ_LLM_MODEL` (default `gemma4`) and
  optional `DJ_LLM_API_KEY` are sent with each `/chat/completions` call, with
  thinking off (`reasoning_effort: none`). With Ollama, use `DJ_LLM_MODEL=gemma4:e2b`.
- `DJ_LLM_GGUF_PATH`: a Gemma 4 GGUF (for example `gemma-4-E2B-it-Q4_K_M.gguf`,
  about 3 GB) run in-process on the CPU with llama.cpp. Budget the model size
  plus about 1 GB of RAM. It needs a fast CPU: a break takes about 45 s on a
  Zen 4 desktop but over 12 minutes on a Xeon E5-2650 v2, past the app's timeout.
  The image targets Ivy Bridge (AVX, no AVX2); see the `Dockerfile`.

Speech:

- `DJ_TTS_URL`: an OpenAI-compatible `/audio/speech` base URL (for example
  Kokoro-FastAPI at `http://kokoro:8880/v1`), with `DJ_TTS_MODEL` (default
  `kokoro`), `DJ_TTS_VOICE` (default `am_fenrir`) and optional `DJ_TTS_API_KEY`.
  It must return WAV.
- `DJ_ESPEAK_DATA_DIR`: an `espeak-ng-data` directory (the image ships one at
  `/usr/share/espeak-ng-data`), which turns on
  in-process sherpa-onnx speech using the voice catalog's bundles. The app's
  selected voice is used; bundles are extracted under the temp directory on
  first use.


### DJ talk-over intros

The server can find where vocals start in Jellyfin, Plex, and custom HTTP(S)
tracks so the app can play a DJ break over the instrumental intro. Spotify tracks
are not analyzed. The server fetches the audio directly; clients do not upload it.

Download and extract the [Sherpa-ONNX Spleeter 2-stem model](https://github.com/k2-fsa/sherpa-onnx/releases/download/source-separation-models/sherpa-onnx-spleeter-2stems-fp16.tar.bz2).
Set `DJ_SPLEETER_VOCALS_MODEL` and `DJ_SPLEETER_ACCOMPANIMENT_MODEL` to the
absolute paths of `vocals.fp16.onnx` and `accompaniment.fp16.onnx`, respectively.
Mount the files into the container if running in Docker. With either model unset
or unloadable, uncached lookups return a null onset; saved timings and exclusions
remain available.

The server fetches each track from the URL the app streams it from, using the
request headers the app itself streams with (for example Jellyfin's auth
headers; Plex tokens are part of the URL). Any HTTP(S) service the app uses is
trusted. Those headers are only sent to the track's own origin; redirects to
another origin are followed without them. Because accounts can make the server
fetch arbitrary URLs, only give accounts to trusted users.

Authenticated endpoints:

- `POST /v1/dj-intros/lookup` — returns the account's exclusion flag and cached
  or newly analyzed vocal onset and fade-out for a track.
- `GET /v1/dj-intros/exclusions` — lists the account's excluded tracks, newest first.
- `PUT /v1/dj-intros/exclusions` — upserts a track exclusion (`204`).
- `DELETE /v1/dj-intros/exclusions?track_key=<urlencoded>` — clears an exclusion
  without deleting the track's timing (`204`).
- `GET /v1/dj-intros/onsets` — lists the account's manual vocal starts, newest first.
- `PUT /v1/dj-intros/onsets` — sets a track's vocal start by hand; it overrides
  analysis (`204`).
- `DELETE /v1/dj-intros/onsets?track_key=<urlencoded>` — clears a manual vocal
  start (`204`).

See the [client contract](docs/app-integration.md#dj-talk-over-intros) for the
request/response shapes and caching rules.

## Integration guide

See [docs/app-integration.md](docs/app-integration.md) for full app integration flow.
