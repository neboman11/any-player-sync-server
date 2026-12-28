use serde_json::json;

use super::*;

struct Canned<M, L>(M, L);

impl<M, L> ArtistLookup for Canned<M, L>
where
    M: Fn(&str) -> Result<ArtistMatch, SourceError> + Sync,
    L: Fn(&str) -> Result<Vec<String>, SourceError> + Sync,
{
    async fn musicbrainz(&self, name: &str) -> Result<ArtistMatch, SourceError> {
        self.0(name)
    }

    async fn lastfm(&self, name: &str) -> Result<Vec<String>, SourceError> {
        self.1(name)
    }
}

#[test]
fn filters_and_ranks_canned_musicbrainz_and_lastfm_tags() {
    let tags = json!([
        {"name":"seen live","count":99}, {"name":"90s","count":98},
        {"name":"United States","count":97}, {"name":"favorites","count":96},
        {"name":"Hip Hop","count":30}, {"name":"hip hop","count":"25"},
        {"name":"indie rock","count":24}, {"name":"electropop","count":"23"},
        {"name":"folk","count":22}, {"name":"noise","count":-10}
    ]);
    assert_eq!(filter_tags(&tags), ["hip hop", "indie rock", "electropop"]);
    let lastfm = json!({"toptags":{"@attr":{"artist":"Wrong Artist"},"tag":tags}});
    assert!(lastfm_genres(&lastfm, "Right Artist").unwrap().is_empty());
    let rate_limited = json!({"error":29,"message":"Rate limit exceeded"});
    assert!(matches!(
        lastfm_genres(&rate_limited, "Right Artist"),
        Err(SourceError::Transient(_))
    ));
}

#[tokio::test]
async fn exact_comma_credit_stays_whole_and_other_credits_split() {
    let (tyler, retry) = resolve_credit(
        "Tyler, The Creator",
        &Canned(
            |name: &str| {
                assert_eq!(name, "Tyler, The Creator");
                musicbrainz_artist(
                    &json!({"artists":[{"name":"Tyler Creator","tags":[{"name":"pop","count":99}]},
            {"name":"Tyler, the Creator","tags":[{"name":"hip hop","count":10}]}]}),
                    name,
                )
            },
            |_: &str| panic!("does not call Last.fm for known genres"),
        ),
    )
    .await
    .unwrap();
    assert_eq!(tyler.len(), 1);
    assert_eq!(tyler[0].name, "Tyler, the Creator");
    assert_eq!(tyler[0].genres, ["hip hop"]);
    assert!(!retry);

    let (artists, retry) = resolve_credit("A, B", &Canned(|name: &str| {
        let result = match name {
            "A, B" => json!({"artists":[{"name":"AB","tags":[{"name":"disco","count":99}]}]}),
            "A" => json!({"artists":[{"name":"Actual A","aliases":[{"name":"A"}],"tags":[{"name":"pop","count":10}]}]}),
            "B" => json!({"artists":[]}),
            _ => panic!("unexpected lookup"),
        };
        musicbrainz_artist(&result, name)
    }, |name: &str| {
        assert_eq!(name, "B");
        lastfm_genres(&json!({"toptags":{"@attr":{"artist":"b"},"tag":[{"name":"punk","count":10}]}}), name)
    })).await.unwrap();
    assert_eq!(
        artists
            .iter()
            .map(|artist| artist.name.as_str())
            .collect::<Vec<_>>(),
        ["Actual A", "B"]
    );
    assert_eq!(artists[0].genres, ["pop"]);
    assert_eq!(artists[1].genres, ["punk"]);
    assert!(!retry);
}

#[tokio::test]
async fn busy_replies_are_retried_before_the_lookup_fails() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let calls = AtomicUsize::new(0);
    let found = retry_busy(|| async {
        match calls.fetch_add(1, Ordering::Relaxed) {
            0 => Err(SourceError::Transient("HTTP 503".into())),
            _ => Ok(json!({"artists":[]})),
        }
    })
    .await;
    assert!(found.is_ok());
    let permanent = AtomicUsize::new(0);
    let refused = retry_busy(|| async {
        permanent.fetch_add(1, Ordering::Relaxed);
        Err(SourceError::Permanent("HTTP 400".into()))
    })
    .await;
    assert!(refused.is_err());
    assert_eq!(permanent.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn no_match_preserves_credit_and_requests_a_retry() {
    let (artists, retry) = resolve_credit(
        "Unknown Band",
        &Canned(|_: &str| Ok(ArtistMatch::Missing), |_: &str| Ok(vec![])),
    )
    .await
    .unwrap();
    assert_eq!(artists[0].name, "Unknown Band");
    assert!(artists[0].genres.is_empty());
    assert!(retry);
}

#[tokio::test]
async fn shared_name_resolves_to_the_prominent_artist_and_not_an_alias() {
    let (artists, retry) = resolve_credit("Nirvana", &Canned(
        |name: &str| musicbrainz_artist(&json!({"artists":[
            {"name":"Other","score":100,"aliases":[{"name":"Nirvana"}],"tags":[{"name":"death metal","count":500}]},
            {"name":"Nirvana","score":59,"tags":[{"name":"progressive rock","count":3}]},
            {"name":"Nirvana","score":100,"tags":[{"name":"grunge","count":70}]},
            {"name":"Nirvana","score":47}
        ]}), name),
        |_: &str| panic!("does not call Last.fm for known genres")
    )).await.unwrap();
    assert_eq!(artists[0].name, "Nirvana");
    assert_eq!(artists[0].genres, ["grunge"]);
    assert!(!retry);
}
