use super::*;
use crate::{
    db::ensure_schema,
    passages::testutil::{bearer, user_with_token},
};

#[test]
fn reports_duration_for_silent_vocals() {
    let mix = vec![0.5; 1_225];
    let vocals = vec![0.0; mix.len()];
    assert_eq!(
        audio::onset_ms([&vocals, &vocals], [&mix, &mix], 1000),
        1225
    );
}

#[test]
fn reports_first_qualifying_window_not_its_fourth_vocal_frame() {
    let mix = vec![0.5; 14_000];
    let mut vocals = vec![0.0; mix.len()];
    vocals[12_000..].fill(0.2);
    assert_eq!(
        audio::onset_ms([&vocals, &vocals], [&mix, &mix], 1000),
        11_900
    );
}

#[test]
fn ignores_a_three_frame_blip() {
    let mix = vec![0.5; 1_000];
    let mut vocals = vec![0.0; mix.len()];
    vocals[200..350].fill(0.2);
    assert_eq!(
        audio::onset_ms([&vocals, &vocals], [&mix, &mix], 1000),
        1000
    );
}

#[test]
fn ignores_leakage_and_voice_below_absolute_floor() {
    for (mix, vocal) in [(0.5, 0.5 * 10_f32.powf(-25.0 / 20.0)), (0.01, 0.005)] {
        let mix = vec![mix; 1_000];
        let vocals = vec![vocal; mix.len()];
        assert_eq!(
            audio::onset_ms([&vocals, &vocals], [&mix, &mix], 1000),
            1000
        );
    }
}

#[test]
fn forwards_app_headers_but_not_server_controlled_ones() {
    let ok = BTreeMap::from([
        ("X-Emby-Token".to_owned(), "secret".to_owned()),
        (
            "Authorization".to_owned(),
            "MediaBrowser Token=\"secret\"".to_owned(),
        ),
    ]);
    let map = forwarded_headers(&ok).unwrap();
    assert_eq!(map.get("x-emby-token").unwrap(), "secret");
    for name in ["Range", "host", "Proxy-Authorization", "bad header"] {
        let headers = BTreeMap::from([(name.to_owned(), "x".to_owned())]);
        assert!(forwarded_headers(&headers).is_err(), "{name}");
    }
    let bad_value = BTreeMap::from([("X-Token".to_owned(), "a\nb".to_owned())]);
    assert!(forwarded_headers(&bad_value).is_err());
    let many = (0..17)
        .map(|i| (format!("X-{i}"), "v".to_owned()))
        .collect();
    assert!(forwarded_headers(&many).is_err());
}

type Seen = Arc<Mutex<Vec<(String, Option<String>)>>>;

async fn serve(router: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    base
}

#[tokio::test]
async fn sends_app_credentials_only_to_the_tracks_origin() {
    use axum::{response::IntoResponse, routing::get};
    let seen = Arc::new(Mutex::new(Vec::new()));
    let record = |seen: Seen, path: &'static str| {
        move |headers: HeaderMap| async move {
            let token = headers
                .get("x-emby-token")
                .map(|v| v.to_str().unwrap().to_owned());
            seen.lock().unwrap().push((path.to_owned(), token));
        }
    };
    let elsewhere = serve(axum::Router::new().route(
        "/audio",
        get({
            let record = record(seen.clone(), "elsewhere");
            move |headers: HeaderMap| async move {
                record(headers).await;
                "other-audio"
            }
        }),
    ))
    .await;
    let target = format!("{elsewhere}/audio");
    let origin = serve(
        axum::Router::new()
            .route(
                "/song",
                get({
                    let record = record(seen.clone(), "song");
                    move |headers: HeaderMap| async move {
                        record(headers).await;
                        axum::response::Redirect::temporary("/moved").into_response()
                    }
                }),
            )
            .route(
                "/moved",
                get({
                    let record = record(seen.clone(), "moved");
                    move |headers: HeaderMap| async move {
                        record(headers).await;
                        axum::response::Redirect::temporary(&target).into_response()
                    }
                }),
            ),
    )
    .await;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let headers = forwarded_headers(&BTreeMap::from([(
        "X-Emby-Token".to_owned(),
        "secret".to_owned(),
    )]))
    .unwrap();
    let bytes = fetch_audio(
        &client,
        Url::parse(&format!("{origin}/song")).unwrap(),
        &headers,
    )
    .await
    .unwrap();
    assert_eq!(bytes, b"other-audio");
    let secret = Some("secret".to_owned());
    assert_eq!(
        *seen.lock().unwrap(),
        vec![
            ("song".to_owned(), secret.clone()),
            ("moved".to_owned(), secret),
            ("elsewhere".to_owned(), None),
        ]
    );
}

#[test]
fn validates_keys_and_metadata_by_utf8_byte_length() {
    let track = Track {
        track_key: format!("custom:{}", "x".repeat(505)),
        title: "é".repeat(500),
        artist: "é".repeat(500),
    };
    assert!(track.validate().is_ok());
    assert!(validate_key(&format!("{}x", track.track_key)).is_err());
    assert!(validate_key("custom:").is_err());
    assert!(validate_key("   ").is_err());
    assert!(
        Track {
            title: "é".repeat(501),
            ..track.clone()
        }
        .validate()
        .is_err()
    );
    assert!(
        Track {
            artist: "é".repeat(501),
            ..track
        }
        .validate()
        .is_err()
    );
}

#[tokio::test]
async fn exclusions_are_user_private_and_do_not_overwrite_cached_analysis() {
    let Ok(db_url) = std::env::var("TEST_DATABASE_URL") else {
        return;
    };
    let pool = PgPool::connect(&db_url).await.unwrap();
    ensure_schema(&pool).await.unwrap();
    let (owner, token) = user_with_token(&pool, false).await;
    let (_, other_token) = user_with_token(&pool, false).await;
    let state = State(Arc::new(AppContext::new(
        pool.clone(),
        Default::default(),
        Default::default(),
    )));
    let track = Track {
        track_key: "jellyfin:42".into(),
        title: "Song".into(),
        artist: "Artist".into(),
    };
    store_analysis(&pool, owner, &track, Some((1200, 9000)))
        .await
        .unwrap();
    assert_eq!(
        put_exclusion(state.clone(), bearer(&token), Json(track.clone()))
            .await
            .unwrap(),
        StatusCode::NO_CONTENT
    );
    let lookup_track = |track: Track| {
        Json(LookupRequest {
            track,
            url: None,
            headers: BTreeMap::new(),
        })
    };
    let response = lookup(state.clone(), bearer(&token), lookup_track(track.clone()))
        .await
        .unwrap()
        .0;
    assert!(response.excluded);
    assert_eq!(response.vocal_onset_ms, Some(1200));
    let other = lookup(
        state.clone(),
        bearer(&other_token),
        lookup_track(track.clone()),
    )
    .await
    .unwrap()
    .0;
    assert!(!other.excluded);
    assert_eq!(other.vocal_onset_ms, None);
    assert!(
        list_exclusions(state.clone(), bearer(&other_token))
            .await
            .unwrap()
            .0
            .is_empty()
    );
    assert_eq!(
        list_exclusions(state.clone(), bearer(&token))
            .await
            .unwrap()
            .0[0]
            .track_key,
        "jellyfin:42"
    );
    assert_eq!(
        delete_exclusion(
            state.clone(),
            bearer(&token),
            Query(TrackKey {
                track_key: track.track_key.clone()
            })
        )
        .await
        .unwrap(),
        StatusCode::NO_CONTENT
    );
    let response = lookup(state, bearer(&token), lookup_track(track))
        .await
        .unwrap()
        .0;
    assert!(!response.excluded);
    assert_eq!(response.vocal_onset_ms, Some(1200));
}

#[test]
fn manual_onsets_must_be_within_thirty_minutes() {
    let onset = |vocal_onset_ms| ManualOnset {
        track: Track {
            track_key: "jellyfin:42".into(),
            title: "Song".into(),
            artist: "Artist".into(),
        },
        vocal_onset_ms,
    };
    assert!(onset(0).validate().is_ok());
    assert!(onset(MAX_MANUAL_ONSET_MS).validate().is_ok());
    assert!(onset(-1).validate().is_err());
    assert!(onset(MAX_MANUAL_ONSET_MS + 1).validate().is_err());
}

#[tokio::test]
async fn manual_onsets_override_analysis_and_are_user_private() {
    let Ok(db_url) = std::env::var("TEST_DATABASE_URL") else {
        return;
    };
    let pool = PgPool::connect(&db_url).await.unwrap();
    ensure_schema(&pool).await.unwrap();
    let (owner, token) = user_with_token(&pool, false).await;
    let (_, other_token) = user_with_token(&pool, false).await;
    let state = State(Arc::new(AppContext::new(
        pool.clone(),
        Default::default(),
        Default::default(),
    )));
    let track = Track {
        track_key: "jellyfin:7".into(),
        title: "Song".into(),
        artist: "Artist".into(),
    };
    let lookup_as = |token: String| {
        let state = state.clone();
        let track = track.clone();
        async move {
            lookup(
                state,
                bearer(&token),
                Json(LookupRequest {
                    track,
                    url: None,
                    headers: BTreeMap::new(),
                }),
            )
            .await
            .unwrap()
            .0
        }
    };
    store_analysis(&pool, owner, &track, Some((3_000, 9_000)))
        .await
        .unwrap();
    assert_eq!(
        put_onset(
            state.clone(),
            bearer(&token),
            Json(ManualOnset {
                track: track.clone(),
                vocal_onset_ms: 21_500,
            })
        )
        .await
        .unwrap(),
        StatusCode::NO_CONTENT
    );
    let response = lookup_as(token.clone()).await;
    assert_eq!(response.vocal_onset_ms, Some(21_500));
    assert!(response.manual);
    assert_eq!(response.analyzed_onset_ms, Some(3_000));
    let other = lookup_as(other_token.clone()).await;
    assert_eq!(other.vocal_onset_ms, None);
    assert!(!other.manual);
    assert!(
        list_onsets(state.clone(), bearer(&other_token))
            .await
            .unwrap()
            .0
            .is_empty()
    );
    let listed = list_onsets(state.clone(), bearer(&token)).await.unwrap().0;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].track.track_key, "jellyfin:7");
    assert_eq!(listed[0].vocal_onset_ms, 21_500);
    assert_eq!(
        delete_onset(
            state.clone(),
            bearer(&token),
            Query(TrackKey {
                track_key: track.track_key.clone()
            })
        )
        .await
        .unwrap(),
        StatusCode::NO_CONTENT
    );
    let response = lookup_as(token).await;
    assert_eq!(response.vocal_onset_ms, Some(3_000));
    assert!(!response.manual);
}
