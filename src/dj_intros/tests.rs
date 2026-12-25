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

/// Mean power for `blocks` of [audio::BLOCK_MS] at `db` dBFS.
fn level(db: f32, blocks: usize) -> Vec<f32> {
    vec![10_f32.powf(db / 10.0); blocks]
}

/// A 60 s body at -12 dBFS with bar-to-bar movement of ±1.5 dB.
fn body() -> Vec<f32> {
    (0..240)
        .map(|i| 10_f32.powf((-12.0 + if i % 8 < 4 { 1.5 } else { -1.5 }) / 10.0))
        .collect()
}

/// A fade of `blocks` from -12 dBFS down to -80 dBFS, linear in dB.
fn fade(blocks: usize) -> Vec<f32> {
    fade_from(-12.0, blocks)
}

/// A fade of `blocks` from `db` dBFS down to -80 dBFS, linear in dB.
fn fade_from(db: f32, blocks: usize) -> Vec<f32> {
    (0..blocks)
        .map(|i| 10_f32.powf((db - (80.0 + db) * (i + 1) as f32 / blocks as f32) / 10.0))
        .collect()
}

fn outro(blocks: &[f32]) -> Option<i32> {
    audio::outro_from_blocks(blocks, (blocks.len() * audio::BLOCK_MS) as i64)
}

#[test]
fn finds_the_middle_of_a_fade_out_including_trailing_silence() {
    let track = [body(), fade(40), level(-120.0, 8)].concat();
    // The 10 s fade leaves the body after ~0.7 s and is 25 dB below it after ~3.7 s, so its audible
    // midpoint is ~2.2 s in; the fade's remaining ~7.8 s and 2 s of silence follow.
    let ms = outro(&track).unwrap();
    assert!((9_300..=10_300).contains(&ms), "{ms}");
}

#[test]
fn fades_from_a_quiet_final_section_are_measured_from_that_section() {
    // 30 s at -16 dBFS after a louder body, then an 8 s fade: the quiet section is not part of it.
    let track = [body(), level(-16.0, 120), fade_from(-16.0, 32)].concat();
    // 25 dB down after ~3.1 s of the 8 s: the midpoint is ~1.9 s in.
    let ms = outro(&track).unwrap();
    assert!((5_500..=6_700).contains(&ms), "{ms}");
}

#[test]
fn abrupt_endings_quiet_codas_and_swells_are_not_fades() {
    assert_eq!(outro(&[body(), level(-120.0, 8)].concat()), None, "abrupt");
    // A 40 s quiet coda puts the last loud moment far too early for a fade.
    assert_eq!(
        outro(&[body(), level(-30.0, 160), level(-120.0, 8)].concat()),
        None,
        "coda"
    );
    let mut swell = fade(40);
    swell[20..26].fill(10_f32.powf(-20.0 / 10.0));
    assert_eq!(outro(&[body(), swell].concat()), None, "swell");
    assert_eq!(outro(&level(-120.0, 400)), None, "silent");
}

#[test]
fn trailing_silence_is_measured_from_where_the_music_stops_being_heard() {
    let silence = |blocks: &[f32]| {
        audio::trailing_silence_ms(blocks, (blocks.len() * audio::BLOCK_MS) as i64)
    };
    assert_eq!(silence(&[body(), level(-120.0, 10)].concat()), 2_500);
    // A 10 s fade to -80 dBFS counts until it is 25 dB down after ~3.7 s; 2 s of silence follow.
    let faded = [body(), fade(40), level(-120.0, 8)].concat();
    assert!(
        (7_800..=8_800).contains(&silence(&faded)),
        "{}",
        silence(&faded)
    );
    // So does the quiet tail of an ending too short to be a fade.
    assert_eq!(silence(&[body(), level(-45.0, 6)].concat()), 1_500);
    // A long quiet closing section after a loud body is music, not a tail.
    assert_eq!(silence(&[body(), level(-45.0, 160)].concat()), 0, "coda");
    assert_eq!(silence(&body()), 0, "no silence");
    assert_eq!(silence(&level(-120.0, 40)), 0, "silent throughout");
}

#[test]
fn detects_a_fade_out_in_decoded_audio() {
    const RATE: usize = 8_000;
    let (body_s, fade_s, silence_s) = (20, 8, 2);
    let samples: Vec<i16> = (0..(body_s + fade_s + silence_s) * RATE)
        .map(|i| {
            let t = i as f32 / RATE as f32;
            let gain_db = if t < body_s as f32 {
                0.0
            } else if t < (body_s + fade_s) as f32 {
                -70.0 * (t - body_s as f32) / fade_s as f32
            } else {
                return 0;
            };
            let amplitude = 0.5 * 10_f32.powf(gain_db / 20.0);
            (amplitude * (t * 440.0 * std::f32::consts::TAU).sin() * 32_767.0) as i16
        })
        .collect();
    let mut wav = Vec::new();
    let data_len = (samples.len() * 2) as u32;
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data_len).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16_u32.to_le_bytes());
    wav.extend_from_slice(&1_u16.to_le_bytes());
    wav.extend_from_slice(&1_u16.to_le_bytes());
    wav.extend_from_slice(&(RATE as u32).to_le_bytes());
    wav.extend_from_slice(&(RATE as u32 * 2).to_le_bytes());
    wav.extend_from_slice(&2_u16.to_le_bytes());
    wav.extend_from_slice(&16_u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_len.to_le_bytes());
    wav.extend(samples.iter().flat_map(|s| s.to_le_bytes()));
    // The 8 s fade falls 8.75 dB/s: it leaves the body ~0.5 s in and is 25 dB down ~2.9 s in.
    let ending = audio::ending(wav).unwrap();
    let ms = ending.outro_ms.unwrap();
    assert!((7_900..=8_700).contains(&ms), "{ms}");
    // The fade's inaudible last ~5.1 s and the 2 s of digital silence.
    assert!(
        (6_700..=7_500).contains(&ending.silence_ms),
        "{}",
        ending.silence_ms
    );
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
    let (bytes, complete) = fetch_audio(
        &client,
        Url::parse(&format!("{origin}/song")).unwrap(),
        &headers,
        FETCH_LIMIT,
    )
    .await
    .unwrap();
    assert_eq!(bytes, b"other-audio");
    assert!(complete);
    let secret = Some("secret".to_owned());
    assert_eq!(
        *seen.lock().unwrap(),
        vec![
            ("song".to_owned(), secret.clone()),
            ("moved".to_owned(), secret),
            ("elsewhere".to_owned(), None),
        ]
    );
    // A download cut off at the limit is not the whole track, so its ending is not analyzed.
    let (bytes, complete) = fetch_audio(
        &client,
        Url::parse(&format!("{elsewhere}/audio")).unwrap(),
        &HeaderMap::new(),
        5,
    )
    .await
    .unwrap();
    assert_eq!(bytes, b"other");
    assert!(!complete);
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
    store_analysis(
        &pool,
        owner,
        &track,
        &Analysis {
            timing: Some((1200, 9000)),
            outro_ms: Some(4_500),
            silence_ms: Some(2_000),
        },
    )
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
    assert_eq!(response.outro_ms, Some(4_500));
    assert_eq!(response.tail_silence_ms, Some(2_000));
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
    store_analysis(
        &pool,
        owner,
        &track,
        &Analysis {
            timing: Some((3_000, 9_000)),
            outro_ms: None,
            silence_ms: None,
        },
    )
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
