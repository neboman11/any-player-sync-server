mod genres;
mod review;
mod store;
#[cfg(test)]
mod tests;

use std::sync::Arc;

use axum::{
    Json,
    extract::{
        Query, State,
        rejection::{JsonRejection, QueryRejection},
    },
    http::{HeaderMap, StatusCode},
};
use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};

use crate::{
    errors::ApiError, handlers::authenticate_with_headers, match_keys::match_key, state::AppContext,
};

pub(crate) use genres::resolve_pending;
pub(crate) use store::ensure;

const MAX_BATCH: usize = 200;
const MAX_OFFSET_MINUTES: i32 = 18 * 60;
const MAX_LISTENED_MS: i64 = 24 * 60 * 60 * 1000;

#[derive(Deserialize)]
pub(crate) struct Upload {
    client_id: String,
    plays: Vec<Play>,
}

#[derive(Deserialize)]
struct Play {
    id: String,
    source: String,
    track_id: String,
    title: String,
    artist: String,
    album: Option<String>,
    duration_ms: Option<i64>,
    image_url: Option<String>,
    started_at: DateTime<Utc>,
    ended_at: DateTime<Utc>,
    utc_offset_minutes: i32,
    listened_ms: i64,
}

fn bounded(value: &str, max_bytes: usize) -> bool {
    value.len() <= max_bytes && !value.contains('\0')
}

fn required(value: &str, max_bytes: usize) -> bool {
    bounded(value, max_bytes) && !value.trim().is_empty()
}

impl Upload {
    fn validate(&mut self, now: DateTime<Utc>) -> Result<(), ApiError> {
        if !required(&self.client_id, 256) || self.plays.len() > MAX_BATCH {
            return Err(ApiError::bad_request(
                "invalid client_id or batch size".into(),
            ));
        }
        let future_limit = now + TimeDelta::minutes(10);
        for play in &mut self.plays {
            if !matches!(
                play.source.as_str(),
                "spotify" | "jellyfin" | "plex" | "custom"
            ) || !required(&play.id, 256)
                || !required(&play.track_id, 1024)
                || !required(&play.title, 512)
                || !bounded(&play.artist, 512)
                || play.album.as_ref().is_some_and(|v| !bounded(v, 512))
                || play.duration_ms.is_some_and(|v| v < 0)
                || play.listened_ms < 0
                || play.ended_at < play.started_at
                || play.ended_at > future_limit
                || !(-MAX_OFFSET_MINUTES..=MAX_OFFSET_MINUTES).contains(&play.utc_offset_minutes)
            {
                return Err(ApiError::bad_request("invalid play".into()));
            }
            let elapsed = (play.ended_at - play.started_at).num_milliseconds();
            play.listened_ms = play.listened_ms.min(elapsed).min(MAX_LISTENED_MS);
            if play.source != "spotify"
                || !play.image_url.as_deref().is_some_and(|url| {
                    bounded(url, 2048)
                        && reqwest::Url::parse(url).is_ok_and(|parsed| {
                            parsed.scheme() == "https"
                                && parsed.has_host()
                                && parsed.username().is_empty()
                                && parsed.password().is_none()
                        })
                })
            {
                play.image_url = None;
            }
        }
        Ok(())
    }
}

fn credit_key(credit: &str) -> Option<String> {
    let key = match_key(credit);
    (!key.is_empty() && key != "unknown artist").then_some(key)
}

fn credit_parts(credit: &str) -> impl Iterator<Item = &str> {
    credit
        .split(", ")
        .map(str::trim)
        .filter(|part| !part.is_empty() && !part.eq_ignore_ascii_case("Unknown Artist"))
}

fn invalid_json(_: JsonRejection) -> ApiError {
    // Axum's errors may quote rejected values. Neither the response nor logs need that data.
    ApiError::bad_request("invalid JSON request".into())
}

fn database_error(_: sqlx::Error) -> ApiError {
    // Database errors can include conflicting field values.
    tracing::error!("listening history database operation failed");
    ApiError::internal("listening history database operation failed".into())
}

#[derive(Serialize)]
pub(crate) struct Accepted {
    accepted: usize,
}

pub(crate) async fn upload(
    State(state): State<Arc<AppContext>>,
    headers: HeaderMap,
    payload: Result<Json<Upload>, JsonRejection>,
) -> Result<Json<Accepted>, ApiError> {
    let user = authenticate_with_headers(&state, &headers).await?;
    let Json(mut payload) = payload.map_err(invalid_json)?;
    payload.validate(Utc::now())?;
    let accepted = payload.plays.len();
    store::upload(&state.pool, user.id, payload)
        .await
        .map_err(database_error)?;
    Ok(Json(Accepted { accepted }))
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Settings {
    paused: bool,
}

pub(crate) async fn settings(
    State(state): State<Arc<AppContext>>,
    headers: HeaderMap,
) -> Result<Json<Settings>, ApiError> {
    let user = authenticate_with_headers(&state, &headers).await?;
    let paused = store::paused(&state.pool, user.id)
        .await
        .map_err(database_error)?;
    Ok(Json(Settings { paused }))
}

pub(crate) async fn set_settings(
    State(state): State<Arc<AppContext>>,
    headers: HeaderMap,
    payload: Result<Json<Settings>, JsonRejection>,
) -> Result<Json<Settings>, ApiError> {
    let user = authenticate_with_headers(&state, &headers).await?;
    let Json(settings) = payload.map_err(invalid_json)?;
    store::set_paused(&state.pool, user.id, settings.paused)
        .await
        .map_err(database_error)?;
    Ok(Json(settings))
}

pub(crate) async fn clear(
    State(state): State<Arc<AppContext>>,
    headers: HeaderMap,
) -> Result<StatusCode, ApiError> {
    let user = authenticate_with_headers(&state, &headers).await?;
    store::clear(&state.pool, user.id)
        .await
        .map_err(database_error)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub(crate) struct ReviewQuery {
    year: i32,
}

pub(crate) async fn review(
    State(state): State<Arc<AppContext>>,
    headers: HeaderMap,
    query: Result<Query<ReviewQuery>, QueryRejection>,
) -> Result<Json<review::Review>, ApiError> {
    let user = authenticate_with_headers(&state, &headers).await?;
    let invalid_year = || ApiError::bad_request("year must be between 1 and 9999".into());
    let Query(query) = query.map_err(|_| invalid_year())?;
    if !(1..=9999).contains(&query.year) {
        return Err(invalid_year());
    }
    review::load(&state.pool, user.id, query.year)
        .await
        .map(Json)
        .map_err(database_error)
}
