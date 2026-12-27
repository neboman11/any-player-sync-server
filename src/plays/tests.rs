use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
};
use chrono::{TimeDelta, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;
use std::sync::Arc;
use tower::ServiceExt;

use crate::{
    app::build_router,
    db::ensure_schema,
    passages::testutil::user_with_token,
    state::{AppContext, DjCatalog},
};

async fn test_db() -> Option<(PgPool, Router, i64, String)> {
    let url = std::env::var("TEST_DATABASE_URL").ok()?;
    let pool = PgPool::connect(&url).await.expect("test database");
    ensure_schema(&pool).await.expect("schema");
    let (id, token) = user_with_token(&pool, false).await;
    Some((pool.clone(), router(pool), id, token))
}

fn router(pool: PgPool) -> Router {
    build_router(
        Arc::new(AppContext::new(
            pool,
            DjCatalog::default(),
            DjCatalog::default(),
        )),
        vec![],
        1024 * 1024,
    )
}

async fn request(
    app: &Router,
    token: &str,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    send(
        app,
        token,
        method,
        uri,
        body.map(|x| x.to_string()).unwrap_or_default(),
    )
    .await
}

async fn send(
    app: &Router,
    token: &str,
    method: &str,
    uri: &str,
    body: String,
) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn play(id: &str, started_at: &str, ended_at: &str) -> Value {
    json!({"id": id,"source":"spotify","track_id":"song","title":"Song","artist":"Artist",
        "album":null,"duration_ms":60000,"image_url":"https://example.com/art",
        "started_at": started_at,"ended_at":ended_at,"utc_offset_minutes":0,"listened_ms":30000})
}

fn sample(id: &str) -> Value {
    play(id, "2025-06-10T12:00:00Z", "2025-06-10T12:01:00Z")
}

async fn upload(app: &Router, token: &str, client: &str, plays: Vec<Value>) {
    let count = plays.len();
    assert_eq!(
        request(
            app,
            token,
            "POST",
            "/v1/plays",
            Some(json!({"client_id":client,"plays":plays}))
        )
        .await,
        (StatusCode::OK, json!({"accepted":count}))
    );
}

async fn review(app: &Router, token: &str, year: u32) -> Value {
    let (status, value) = request(
        app,
        token,
        "GET",
        &format!("/v1/plays/review?year={year}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    value
}

#[tokio::test]
async fn validation_returns_bad_request_without_exposing_inputs() {
    let app = router(
        sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://unused@localhost/unused")
            .unwrap(),
    );
    let token = crate::handlers::CATALOG_TEST_TOKEN;
    let (status, response) = send(
        &app,
        token,
        "POST",
        "/v1/plays",
        "{\"title\":\"do not echo\", broken".into(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(response["error"]["code"], "bad_request");
    assert!(!response.to_string().contains("do not echo"));
    for (key, val) in [
        ("source", json!("Spotify")),
        ("id", json!(" ")),
        ("track_id", json!("")),
        ("title", json!(" ")),
        ("title", json!("x".repeat(513))),
        ("artist", json!("nul\0")),
        ("listened_ms", json!(-1)),
        ("ended_at", json!("2025-01-01T00:00:00Z")),
        ("ended_at", json!("2099-01-01T00:00:00Z")),
        ("utc_offset_minutes", json!(-1081)),
        ("utc_offset_minutes", json!(1081)),
    ] {
        let mut p = sample("bad");
        p[key] = val;
        let (status, response) = request(
            &app,
            token,
            "POST",
            "/v1/plays",
            Some(json!({"client_id":"x","plays":[sample("good"),p]})),
        )
        .await;
        assert_eq!(
            (status, &response["error"]["code"]),
            (StatusCode::BAD_REQUEST, &json!("bad_request")),
            "{key}"
        );
    }
    let (status, body) = request(
        &app,
        token,
        "POST",
        "/v1/plays",
        Some(json!({"client_id":"x","plays":vec![sample("x");201]})),
    )
    .await;
    assert_eq!(
        (status, &body["error"]["code"]),
        (StatusCode::BAD_REQUEST, &json!("bad_request"))
    );
}

#[tokio::test]
async fn retries_are_idempotent_and_mirrors_keep_the_larger_listen() {
    let Some((_, app, _, token)) = test_db().await else {
        return;
    };
    upload(&app, &token, "phone", vec![sample("original")]).await;
    let mut mirror = sample("mirror");
    mirror["listened_ms"] = json!(41000);
    upload(&app, &token, "desktop", vec![mirror.clone()]).await;
    mirror["listened_ms"] = json!(59000);
    upload(&app, &token, "desktop", vec![mirror]).await;
    upload(&app, &token, "phone", vec![sample("original")]).await;
    let value = review(&app, &token, 2025).await;
    assert_eq!(value["plays"], 1);
    assert_eq!(value["listened_ms"], 41000);

    // A replay on either device must not be consumed by the other device's mirror.
    upload(&app, &token, "desktop", vec![sample("replay")]).await;
    let value = review(&app, &token, 2025).await;
    assert_eq!(value["plays"], 2);
    assert_eq!(value["listened_ms"], 71000);
}

#[tokio::test]
async fn late_plays_in_a_pause_or_before_clear_do_not_return() {
    let Some((pool, app, id, token)) = test_db().await else {
        return;
    };
    for paused in [true, true, false, false] {
        assert_eq!(
            request(
                &app,
                &token,
                "PUT",
                "/v1/plays/settings",
                Some(json!({"paused":paused}))
            )
            .await,
            (StatusCode::OK, json!({"paused":paused}))
        );
        assert_eq!(
            request(&app, &token, "GET", "/v1/plays/settings", None).await,
            (StatusCode::OK, json!({"paused":paused}))
        );
    }
    // Place the actual recorded interval in the past, without relying on sleeps or clock precision.
    sqlx::query("UPDATE play_pauses SET started_at='2025-06-10 11:59:00+00', ended_at='2025-06-10 12:05:00+00' WHERE user_id=$1")
        .bind(id).execute(&pool).await.unwrap();
    upload(
        &app,
        &token,
        "phone",
        vec![
            sample("late"),
            play("outside", "2025-06-10T12:05:00Z", "2025-06-10T12:06:00Z"),
        ],
    )
    .await;
    assert_eq!(review(&app, &token, 2025).await["plays"], 1);
    assert_eq!(
        request(&app, &token, "DELETE", "/v1/plays", None).await.0,
        StatusCode::NO_CONTENT
    );
    upload(&app, &token, "phone", vec![sample("pre-clear")]).await;
    assert_eq!(review(&app, &token, 2025).await["plays"], 0);
    let start = Utc::now() + TimeDelta::seconds(1);
    let end = start + TimeDelta::seconds(30);
    upload(
        &app,
        &token,
        "phone",
        vec![play("post-clear", &start.to_rfc3339(), &end.to_rfc3339())],
    )
    .await;
    use chrono::Datelike;
    assert_eq!(review(&app, &token, start.year() as u32).await["plays"], 1);
}

#[tokio::test]
async fn review_uses_local_time_and_counts_each_genre_once_across_services() {
    let Some((pool, app, _, token)) = test_db().await else {
        return;
    };
    let mut old = sample("old");
    old["artist"] = json!("Year Test A");
    let mut new = play("new", "2025-01-01T00:30:00Z", "2025-01-01T00:31:00Z");
    // This falls in December 2024, but Year Test A was already heard in 2023.
    old["started_at"] = json!("2023-01-01T12:00:00Z");
    old["ended_at"] = json!("2023-01-01T12:01:00Z");
    new["artist"] = json!("Year Test A, Year Test B");
    new["utc_offset_minutes"] = json!(-60);
    new["listened_ms"] = json!(i64::MAX);
    let mut second = new.clone();
    second["id"] = json!("second");
    second["title"] = json!(" song – 2024 Remaster");
    second["source"] = json!("plex");
    second["track_id"] = json!("other-catalog-id");
    second["listened_ms"] = json!(30000);
    upload(&app, &token, "phone", vec![old, new, second]).await;
    sqlx::query("UPDATE play_artist_credits SET artists=$1 WHERE credit_key='year test a, year test b'")
        .bind(json!([{"name":"Year Test A","genres":["indie rock"]},{"name":"Year Test B","genres":["indie rock","punk"]}]))
        .execute(&pool).await.unwrap();
    let value = review(&app, &token, 2024).await;
    assert_eq!(value["years"], json!([2024, 2023]));
    assert_eq!(value["first_play_at"], "2025-01-01T00:30:00Z");
    assert_eq!(value["plays"], 2);
    assert_eq!(value["songs"], 1);
    assert_eq!(value["artists"], 2);
    assert_eq!(value["genre_coverage"], 1.0);
    assert_eq!(value["months"][11], 90000);
    assert_eq!(value["hours"][23], 90000);
    assert_eq!(
        value["top_genres"],
        json!([{"name":"indie rock","plays":2,"listened_ms":90000},{"name":"punk","plays":2,"listened_ms":90000}])
    );
    assert_eq!(
        value["discoveries"],
        json!([{"month":12,"count":1,"name":"Year Test B","plays":2}])
    );
    assert_eq!(
        value["top_songs"][0]["image_url"],
        "https://example.com/art"
    );
}

#[tokio::test]
async fn unknown_artists_and_private_history_do_not_leak_into_reviews() {
    let Some((pool, app, _, token)) = test_db().await else {
        return;
    };
    let (_, another_token) = user_with_token(&pool, false).await;
    let mut unknown = sample("unknown");
    unknown["artist"] = json!("Unknown Artist");
    unknown["source"] = json!("jellyfin");
    let mut blank = sample("blank");
    blank["artist"] = json!("");
    blank["image_url"] = json!("http://example.com/art");
    upload(&app, &token, "phone", vec![unknown, blank]).await;
    let mine = review(&app, &token, 2025).await;
    assert_eq!(mine["songs"], 1);
    assert_eq!(mine["plays"], 2);
    assert_eq!(mine["listened_ms"], 60000);
    assert_eq!(mine["artists"], 0);
    assert_eq!(mine["top_artists"], json!([]));
    assert_eq!(mine["discoveries"], json!([]));
    assert_eq!(mine["top_songs"][0]["image_url"], Value::Null);
    let other = review(&app, &another_token, 2025).await;
    assert_eq!(
        other,
        json!({"year":2025,"years":[],"first_play_at":null,"plays":0,"listened_ms":0,"songs":0,"artists":0,
        "top_songs":[],"top_artists":[],"top_genres":[],"genre_coverage":0.0,"months":vec![0; 12],"hours":vec![0; 24],"discoveries":[]})
    );
}
