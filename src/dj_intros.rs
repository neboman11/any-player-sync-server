mod audio;
#[cfg(test)]
mod tests;
mod worker;

use std::{
    collections::{BTreeMap, HashMap},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Json,
    extract::{Query, State},
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header},
};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use tokio::sync::{Mutex as AsyncMutex, watch};

use crate::{errors::ApiError, handlers::authenticate_with_headers, state::AppContext};

pub(crate) use worker::{WORKER_ARG, run_worker};

/// Version 2 added fade-out detection, version 3 trailing silence, and version 4 ends the music where
/// it stops being heard instead of at -60 dBFS, so older results are analyzed again.
const ANALYZER_VERSION: i32 = 4;
/// The vocal analysis reads at most this much of the start of a track.
const FETCH_LIMIT: usize = 8 * 1024 * 1024;
/// Fade-out detection needs the whole track; longer files are not checked for a fade.
const FULL_FETCH_LIMIT: usize = 128 * 1024 * 1024;

pub(crate) struct IntroConfig {
    pub(crate) vocals: Option<PathBuf>,
    pub(crate) accompaniment: Option<PathBuf>,
}

type FlightKey = (i64, String);
type Timing = Option<(i32, i32)>;

/// One analysis of a track: its vocal timing (None when that failed), fade-out and trailing
/// silence (both None when the whole track could not be checked).
struct Analysis {
    timing: Timing,
    outro_ms: Option<i32>,
    silence_ms: Option<i32>,
}
type Flights = Mutex<HashMap<FlightKey, watch::Receiver<Option<bool>>>>;

pub(crate) struct IntroAnalyzer {
    http: reqwest::Client,
    models: Arc<(PathBuf, PathBuf)>,
    worker: Arc<AsyncMutex<Option<worker::Worker>>>,
    flights: Flights,
}

impl IntroAnalyzer {
    pub(crate) async fn load(config: IntroConfig) -> Option<Self> {
        let (Some(vocals), Some(accompaniment)) = (config.vocals, config.accompaniment) else {
            tracing::warn!(
                "DJ_SPLEETER_VOCALS_MODEL and DJ_SPLEETER_ACCOMPANIMENT_MODEL are required for DJ intro analysis"
            );
            return None;
        };
        // Redirects are followed in fetch_audio so app credentials never leave the track's origin.
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(120))
            .redirect(reqwest::redirect::Policy::none())
            .build();
        let Ok(http) = http else {
            tracing::warn!("could not start DJ intro HTTP client; DJ intro analysis disabled");
            return None;
        };
        let models = Arc::new((vocals, accompaniment));
        let startup = models.clone();
        let worker = match tokio::task::spawn_blocking(move || {
            worker::Worker::start(&startup.0, &startup.1)
        })
        .await
        {
            Ok(Ok(worker)) => worker,
            _ => {
                tracing::warn!("could not load Spleeter models; DJ intro analysis disabled");
                return None;
            }
        };
        Some(Self {
            http,
            models,
            worker: Arc::new(AsyncMutex::new(Some(worker))),
            flights: Mutex::default(),
        })
    }

    async fn analyze(&self, url: Url, headers: &HeaderMap) -> Option<Analysis> {
        // Queue before fetching so waiting analyses do not accumulate audio buffers.
        let mut worker = self.worker.clone().lock_owned().await;
        worker.as_ref()?;
        let (bytes, complete) = fetch_audio(&self.http, url, headers, FULL_FETCH_LIMIT).await?;
        let models = self.models.clone();
        tokio::task::spawn_blocking(move || {
            let timing = match worker.as_mut()?.analyze(&bytes[..bytes.len().min(FETCH_LIMIT)]) {
                Ok(result) => result,
                Err(_) => {
                    // The worker died on this audio: cache it as unanalyzable so it is not retried,
                    // and start a fresh worker for the next track.
                    tracing::warn!("Spleeter worker stopped unexpectedly; restarting it");
                    *worker = worker::Worker::start(&models.0, &models.1)
                        .inspect_err(|_| tracing::warn!("could not restart Spleeter worker; DJ intro analysis disabled until restart"))
                        .ok();
                    None
                }
            };
            drop(worker);
            // A truncated download would put its cut-off in place of the track's real ending.
            let ending = complete.then(|| audio::ending(bytes)).flatten();
            Some(Analysis {
                timing,
                outro_ms: ending.and_then(|ending| ending.outro_ms),
                silence_ms: ending.map(|ending| ending.silence_ms),
            })
        }).await.ok().flatten()
    }
}

async fn analyze_once(
    state: Arc<AppContext>,
    analyzer: &Arc<IntroAnalyzer>,
    user_id: i64,
    request: &LookupRequest,
    url: Url,
    headers: HeaderMap,
) -> Result<(), ApiError> {
    let key = (user_id, request.track.track_key.clone());
    let mut result = {
        let mut flights = analyzer.flights.lock().expect("intro flights lock");
        flights
            .entry(key.clone())
            .or_insert_with(|| {
                let (finished, result) = watch::channel(None);
                let analyzer = analyzer.clone();
                let track = request.track.clone();
                // A client disconnect must not cancel an in-flight fetch or skip saving its timing.
                tokio::spawn(async move {
                    let result = async {
                        let row = stored(&state.pool, user_id, &key.1).await?;
                        if row.analysis.is_none()
                            && let Some(analysis) = analyzer.analyze(url, &headers).await
                        {
                            store_analysis(&state.pool, user_id, &track, &analysis).await?;
                        }
                        Ok::<_, ApiError>(())
                    }
                    .await;
                    let _ = finished.send(Some(result.is_ok()));
                    analyzer
                        .flights
                        .lock()
                        .expect("intro flights lock")
                        .remove(&key);
                });
                result
            })
            .clone()
    };
    if result
        .wait_for(Option::is_some)
        .await
        .is_ok_and(|ready| *ready == Some(true))
    {
        Ok(())
    } else {
        Err(ApiError::internal("DJ intro analysis failed".into()))
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Track {
    track_key: String,
    title: String,
    artist: String,
}

fn validate_key(key: &str) -> Result<(), ApiError> {
    if key.len() > 512
        || key.contains('\0')
        || !key
            .split_once(':')
            .is_some_and(|(source, id)| !source.trim().is_empty() && !id.trim().is_empty())
    {
        return Err(ApiError::bad_request(
            "track_key must be source:id and at most 512 bytes".into(),
        ));
    }
    Ok(())
}

impl Track {
    fn validate(&self) -> Result<(), ApiError> {
        validate_key(&self.track_key)?;
        for (name, field) in [("title", &self.title), ("artist", &self.artist)] {
            if field.len() > 1000 || field.contains('\0') {
                return Err(ApiError::bad_request(format!(
                    "{name} must be at most 1000 bytes and contain no null bytes"
                )));
            }
        }
        Ok(())
    }
}

#[derive(Deserialize)]
pub(crate) struct LookupRequest {
    #[serde(flatten)]
    track: Track,
    url: Option<String>,
    /// The request headers the app itself sends when streaming `url` (e.g. Jellyfin auth).
    #[serde(default)]
    headers: BTreeMap<String, String>,
}

const MAX_FORWARDED_HEADERS: usize = 16;

/// Validates the app's streaming headers; the server controls Range, Host and hop-by-hop headers.
fn forwarded_headers(headers: &BTreeMap<String, String>) -> Result<HeaderMap, ApiError> {
    let invalid = || ApiError::bad_request("headers must be at most 16 valid HTTP headers".into());
    if headers.len() > MAX_FORWARDED_HEADERS {
        return Err(invalid());
    }
    let mut map = HeaderMap::new();
    for (name, value) in headers {
        let name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| invalid())?;
        if [
            header::RANGE,
            header::HOST,
            header::CONNECTION,
            header::TRANSFER_ENCODING,
            header::CONTENT_LENGTH,
            header::TE,
            header::UPGRADE,
            header::PROXY_AUTHORIZATION,
        ]
        .contains(&name)
        {
            return Err(invalid());
        }
        let mut value = HeaderValue::from_str(value).map_err(|_| invalid())?;
        value.set_sensitive(true);
        map.insert(name, value);
    }
    Ok(map)
}

#[derive(Serialize)]
pub(crate) struct LookupResponse {
    track_key: String,
    excluded: bool,
    /// The manual onset when one is set, otherwise the analyzed one.
    vocal_onset_ms: Option<i32>,
    manual: bool,
    analyzed_onset_ms: Option<i32>,
    /// How long before the end of the track the audible part of its fade-out is half done; null
    /// without a fade-out.
    outro_ms: Option<i32>,
    /// The inaudible end of the track (included in `outro_ms`); null when not measured.
    tail_silence_ms: Option<i32>,
}

/// Longest vocal start a user may set by hand: 30 minutes.
const MAX_MANUAL_ONSET_MS: i32 = 30 * 60 * 1000;

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct ManualOnset {
    #[serde(flatten)]
    track: Track,
    vocal_onset_ms: i32,
}

impl ManualOnset {
    fn validate(&self) -> Result<(), ApiError> {
        self.track.validate()?;
        if !(0..=MAX_MANUAL_ONSET_MS).contains(&self.vocal_onset_ms) {
            return Err(ApiError::bad_request(
                "vocal_onset_ms must be between 0 and 1800000".into(),
            ));
        }
        Ok(())
    }
}

#[derive(Deserialize)]
pub(crate) struct TrackKey {
    track_key: String,
}

fn valid_http_url(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https") && url.host().is_some()
}

const MAX_REDIRECTS: usize = 5;

/// Fetches at most `limit` bytes from the start of the track; the flag is true when that is the
/// whole track.
async fn fetch_audio(
    client: &reqwest::Client,
    url: Url,
    headers: &HeaderMap,
    limit: usize,
) -> Option<(Vec<u8>, bool)> {
    let origin = url.origin();
    let mut url = url;
    let mut redirects = 0;
    let range = format!("bytes=0-{}", limit - 1);
    let mut resp = loop {
        let mut req = client.get(url.clone()).header(header::RANGE, &range);
        // Like the app's own player, only send its credentials to the track's own origin.
        if url.origin() == origin {
            req = req.headers(headers.clone());
        }
        let resp = req.send().await.ok()?;
        if !resp.status().is_redirection() {
            break resp;
        }
        redirects += 1;
        let next = resp.headers().get(header::LOCATION)?.to_str().ok()?;
        url = url.join(next).ok().filter(valid_http_url)?;
        if redirects > MAX_REDIRECTS {
            return None;
        }
    };
    match resp.status() {
        StatusCode::OK => (), // Some providers ignore Range; still enforce the byte cap.
        StatusCode::PARTIAL_CONTENT
            if resp
                .headers()
                .get(header::CONTENT_RANGE)
                .is_some_and(|range| range.as_bytes().starts_with(b"bytes 0-")) => {}
        _ => return None,
    }
    let mut data = Vec::new();
    while data.len() < limit {
        let Some(chunk) = resp.chunk().await.ok()? else {
            return Some((data, true));
        };
        data.extend_from_slice(&chunk[..chunk.len().min(limit - data.len())]);
    }
    Some((data, false))
}

fn db_error(err: sqlx::Error) -> ApiError {
    tracing::error!(%err, "DJ intro database operation failed");
    ApiError::internal("DJ intro database operation failed".into())
}

#[derive(Default)]
struct Stored {
    excluded: bool,
    manual: Option<i32>,
    /// None when there is no result for this analyzer version; Some(None) is a cached failure.
    analysis: Option<Option<i32>>,
    /// The current analysis's fade-out.
    outro: Option<i32>,
    /// The current analysis's trailing silence.
    silence: Option<i32>,
}

/// excluded, analyzer_version, vocal_onset_ms, analysis_failed, manual_onset_ms, outro_ms, tail_silence_ms
type StoredRow = (
    bool,
    Option<i32>,
    Option<i32>,
    bool,
    Option<i32>,
    Option<i32>,
    Option<i32>,
);

async fn stored(pool: &PgPool, user_id: i64, key: &str) -> Result<Stored, ApiError> {
    let row: Option<StoredRow> = sqlx::query_as(
        "SELECT excluded, analyzer_version, vocal_onset_ms, analysis_failed, manual_onset_ms, outro_ms, tail_silence_ms
         FROM dj_track_intros WHERE user_id = $1 AND track_key = $2",
    )
    .bind(user_id)
    .bind(key)
    .fetch_optional(pool)
    .await
    .map_err(db_error)?;
    Ok(row
        .map(
            |(excluded, version, onset, failed, manual, outro, silence)| {
                let current = version == Some(ANALYZER_VERSION) && (onset.is_some() || failed);
                Stored {
                    excluded,
                    manual,
                    analysis: current.then_some(onset),
                    outro: outro.filter(|_| current),
                    silence: silence.filter(|_| current),
                }
            },
        )
        .unwrap_or_default())
}

async fn store_analysis(
    pool: &PgPool,
    user_id: i64,
    track: &Track,
    analysis: &Analysis,
) -> Result<(), ApiError> {
    let timing = analysis.timing;
    sqlx::query(
        "INSERT INTO dj_track_intros (user_id, track_key, title, artist, vocal_onset_ms, analyzed_ms, analyzer_version, analysis_failed, outro_ms, tail_silence_ms)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
         ON CONFLICT (user_id, track_key) DO UPDATE SET
             vocal_onset_ms = EXCLUDED.vocal_onset_ms, analyzed_ms = EXCLUDED.analyzed_ms,
             analyzer_version = EXCLUDED.analyzer_version, analysis_failed = EXCLUDED.analysis_failed,
             outro_ms = EXCLUDED.outro_ms, tail_silence_ms = EXCLUDED.tail_silence_ms, updated_at = now()
         WHERE dj_track_intros.analyzer_version IS NULL OR dj_track_intros.analyzer_version < EXCLUDED.analyzer_version",
    ).bind(user_id).bind(&track.track_key).bind(&track.title).bind(&track.artist)
        .bind(timing.map(|(onset, _)| onset)).bind(timing.map(|(_, duration)| duration))
        .bind(ANALYZER_VERSION).bind(timing.is_none()).bind(analysis.outro_ms).bind(analysis.silence_ms)
        .execute(pool).await.map_err(db_error)?;
    Ok(())
}

pub(crate) async fn lookup(
    State(state): State<Arc<AppContext>>,
    headers: HeaderMap,
    Json(request): Json<LookupRequest>,
) -> Result<Json<LookupResponse>, ApiError> {
    let user = authenticate_with_headers(&state, &headers).await?;
    request.track.validate()?;
    let forwarded = forwarded_headers(&request.headers)?;
    let track_key = &request.track.track_key;
    let mut row = stored(&state.pool, user.id, track_key).await?;
    // Analysis also finds the fade-out, so it runs even when the vocal start was set by hand.
    if row.analysis.is_none()
        && matches!(
            track_key.split_once(':'),
            Some(("jellyfin" | "plex" | "custom", _))
        )
        && let Some(analyzer) = &state.dj_intro_analyzer
        && let Some(url) = request
            .url
            .as_deref()
            .and_then(|url| Url::parse(url).ok())
            .filter(valid_http_url)
    {
        // The server trusts whatever service the app streams from and uses the app's credentials.
        analyze_once(state.clone(), analyzer, user.id, &request, url, forwarded).await?;
        // Exclusions and manual onsets can change during a synchronous lookup.
        row = stored(&state.pool, user.id, track_key).await?;
    }
    let analyzed = row.analysis.flatten();
    Ok(Json(LookupResponse {
        track_key: request.track.track_key,
        excluded: row.excluded,
        vocal_onset_ms: row.manual.or(analyzed),
        manual: row.manual.is_some(),
        analyzed_onset_ms: analyzed,
        outro_ms: row.outro,
        tail_silence_ms: row.silence,
    }))
}

pub(crate) async fn list_onsets(
    State(state): State<Arc<AppContext>>,
    headers: HeaderMap,
) -> Result<Json<Vec<ManualOnset>>, ApiError> {
    let user = authenticate_with_headers(&state, &headers).await?;
    let rows: Vec<(String, String, String, i32)> = sqlx::query_as(
        "SELECT track_key, title, artist, manual_onset_ms FROM dj_track_intros
         WHERE user_id = $1 AND manual_onset_ms IS NOT NULL
         ORDER BY manual_at DESC, track_key",
    )
    .bind(user.id)
    .fetch_all(&state.pool)
    .await
    .map_err(db_error)?;
    Ok(Json(
        rows.into_iter()
            .map(|(track_key, title, artist, vocal_onset_ms)| ManualOnset {
                track: Track {
                    track_key,
                    title,
                    artist,
                },
                vocal_onset_ms,
            })
            .collect(),
    ))
}

pub(crate) async fn put_onset(
    State(state): State<Arc<AppContext>>,
    headers: HeaderMap,
    Json(onset): Json<ManualOnset>,
) -> Result<StatusCode, ApiError> {
    let user = authenticate_with_headers(&state, &headers).await?;
    onset.validate()?;
    sqlx::query(
        "INSERT INTO dj_track_intros (user_id, track_key, title, artist, manual_onset_ms, manual_at)
         VALUES ($1, $2, $3, $4, $5, now())
         ON CONFLICT (user_id, track_key) DO UPDATE SET
             title = EXCLUDED.title, artist = EXCLUDED.artist,
             manual_onset_ms = EXCLUDED.manual_onset_ms, manual_at = now(), updated_at = now()",
    )
    .bind(user.id)
    .bind(onset.track.track_key)
    .bind(onset.track.title)
    .bind(onset.track.artist)
    .bind(onset.vocal_onset_ms)
    .execute(&state.pool)
    .await
    .map_err(db_error)?;
    Ok(StatusCode::NO_CONTENT)
}

pub(crate) async fn delete_onset(
    State(state): State<Arc<AppContext>>,
    headers: HeaderMap,
    Query(key): Query<TrackKey>,
) -> Result<StatusCode, ApiError> {
    let user = authenticate_with_headers(&state, &headers).await?;
    validate_key(&key.track_key)?;
    sqlx::query(
        "UPDATE dj_track_intros SET manual_onset_ms = NULL, manual_at = NULL, updated_at = now()
         WHERE user_id = $1 AND track_key = $2 AND manual_onset_ms IS NOT NULL",
    )
    .bind(user.id)
    .bind(key.track_key)
    .execute(&state.pool)
    .await
    .map_err(db_error)?;
    Ok(StatusCode::NO_CONTENT)
}

pub(crate) async fn list_exclusions(
    State(state): State<Arc<AppContext>>,
    headers: HeaderMap,
) -> Result<Json<Vec<Track>>, ApiError> {
    let user = authenticate_with_headers(&state, &headers).await?;
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT track_key, title, artist FROM dj_track_intros WHERE user_id = $1 AND excluded
         ORDER BY excluded_at DESC, track_key",
    )
    .bind(user.id)
    .fetch_all(&state.pool)
    .await
    .map_err(db_error)?;
    Ok(Json(
        rows.into_iter()
            .map(|(track_key, title, artist)| Track {
                track_key,
                title,
                artist,
            })
            .collect(),
    ))
}

pub(crate) async fn put_exclusion(
    State(state): State<Arc<AppContext>>,
    headers: HeaderMap,
    Json(track): Json<Track>,
) -> Result<StatusCode, ApiError> {
    let user = authenticate_with_headers(&state, &headers).await?;
    track.validate()?;
    sqlx::query(
        "INSERT INTO dj_track_intros (user_id, track_key, title, artist, excluded, excluded_at)
         VALUES ($1, $2, $3, $4, TRUE, now())
         ON CONFLICT (user_id, track_key) DO UPDATE SET
             title = EXCLUDED.title, artist = EXCLUDED.artist, excluded = TRUE,
             excluded_at = now(), updated_at = now()",
    )
    .bind(user.id)
    .bind(track.track_key)
    .bind(track.title)
    .bind(track.artist)
    .execute(&state.pool)
    .await
    .map_err(db_error)?;
    Ok(StatusCode::NO_CONTENT)
}

pub(crate) async fn delete_exclusion(
    State(state): State<Arc<AppContext>>,
    headers: HeaderMap,
    Query(key): Query<TrackKey>,
) -> Result<StatusCode, ApiError> {
    let user = authenticate_with_headers(&state, &headers).await?;
    validate_key(&key.track_key)?;
    sqlx::query(
        "UPDATE dj_track_intros SET excluded = FALSE, excluded_at = NULL, updated_at = now()
                 WHERE user_id = $1 AND track_key = $2 AND excluded",
    )
    .bind(user.id)
    .bind(key.track_key)
    .execute(&state.pool)
    .await
    .map_err(db_error)?;
    Ok(StatusCode::NO_CONTENT)
}
