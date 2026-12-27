use std::{sync::Arc, time::Duration};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{PgPool, types::Json};

use crate::{
    match_keys::match_key,
    passages::sources::{SourceError, lastfm::LastFm, musicbrainz::MusicBrainz},
};

use super::credit_parts;

#[derive(Deserialize, Serialize)]
pub(super) struct Artist {
    pub name: String,
    pub genres: Vec<String>,
}

enum ArtistMatch {
    Exact(Artist),
    Missing,
}

trait ArtistLookup {
    fn musicbrainz(
        &self,
        name: &str,
    ) -> impl Future<Output = Result<ArtistMatch, SourceError>> + Send;
    fn lastfm(&self, name: &str) -> impl Future<Output = Result<Vec<String>, SourceError>> + Send;
}

struct Providers<'a> {
    musicbrainz: &'a MusicBrainz,
    lastfm: Option<&'a LastFm>,
}

impl ArtistLookup for Providers<'_> {
    async fn musicbrainz(&self, name: &str) -> Result<ArtistMatch, SourceError> {
        musicbrainz_artist(
            &retry_busy(|| self.musicbrainz.search_artists(name)).await?,
            name,
        )
    }

    async fn lastfm(&self, name: &str) -> Result<Vec<String>, SourceError> {
        match self.lastfm {
            Some(source) => lastfm_genres(&source.artist_top_tags(name).await?, name),
            None => Ok(vec![]),
        }
    }
}

/// MusicBrainz routinely sheds a large share of searches with "503, retry after 1 s" whatever the
/// caller's own rate. Without retries here, a credit needing several lookups would rarely finish.
async fn retry_busy<F>(request: impl Fn() -> F) -> Result<Value, SourceError>
where
    F: Future<Output = Result<Value, SourceError>>,
{
    for _ in 1..8 {
        match request().await {
            Err(SourceError::Transient(_)) => tokio::time::sleep(Duration::from_secs(2)).await,
            result => return result,
        }
    }
    request().await
}

async fn resolve_credit(
    credit: &str,
    lookup: &impl ArtistLookup,
) -> Result<(Vec<Artist>, bool), SourceError> {
    if credit.contains(", ") {
        let found = lookup.musicbrainz(credit).await?;
        if !matches!(found, ArtistMatch::Missing) {
            let artist = with_genres(credit, found, lookup).await?;
            let retry = artist.genres.is_empty();
            return Ok((vec![artist], retry));
        }
    }
    let mut artists = Vec::new();
    let mut retry = false;
    for part in credit_parts(credit) {
        let artist = with_genres(part, lookup.musicbrainz(part).await?, lookup).await?;
        retry |= artist.genres.is_empty();
        artists.push(artist);
    }
    Ok((artists, retry))
}

async fn with_genres(
    name: &str,
    found: ArtistMatch,
    lookup: &impl ArtistLookup,
) -> Result<Artist, SourceError> {
    let mut artist = match found {
        ArtistMatch::Exact(artist) => artist,
        ArtistMatch::Missing => Artist {
            name: name.into(),
            genres: vec![],
        },
    };
    if artist.genres.is_empty() {
        artist.genres = lookup.lastfm(&artist.name).await?;
    }
    Ok(artist)
}

fn musicbrainz_artist(value: &Value, artist: &str) -> Result<ArtistMatch, SourceError> {
    let expected = match_key(artist);
    let artists = value["artists"]
        .as_array()
        .ok_or_else(|| SourceError::Transient("missing artist results".into()))?;
    // Many well-known names are shared (seven artists are called "Nirvana"). MusicBrainz's search
    // score puts the prominent one first; tag votes break ties. An alias never beats a real name.
    let best = artists
        .iter()
        .filter_map(|result| {
            let name = result["name"].as_str()?;
            let by_name = super::credit_key(name)? == expected;
            let by_alias = || {
                result["aliases"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|alias| alias["name"].as_str())
                    .any(|alias| match_key(alias) == expected)
            };
            (by_name || by_alias()).then(|| {
                let votes: i64 = result["tags"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|tag| tag["count"].as_i64())
                    .sum();
                let rank = (by_name, result["score"].as_i64().unwrap_or(0), votes);
                (rank, name, &result["tags"])
            })
        })
        .max_by_key(|(rank, ..)| *rank);
    Ok(match best {
        None => ArtistMatch::Missing,
        Some((_, name, tags)) => ArtistMatch::Exact(Artist {
            name: name.into(),
            genres: filter_tags(tags),
        }),
    })
}

fn lastfm_genres(value: &Value, artist: &str) -> Result<Vec<String>, SourceError> {
    if let Some(error) = value["error"].as_i64() {
        return if matches!(error, 8 | 11 | 16 | 29) {
            Err(SourceError::Transient(
                "Last.fm temporarily unavailable".into(),
            ))
        } else {
            Ok(vec![])
        };
    }
    let expected = match_key(artist);
    if value
        .pointer("/toptags/@attr/artist")
        .and_then(Value::as_str)
        .is_some_and(|name| match_key(name) == expected)
    {
        Ok(filter_tags(&value["toptags"]["tag"]))
    } else {
        Ok(vec![])
    }
}

fn filter_tags(tags: &Value) -> Vec<String> {
    let mut ranked: Vec<_> = tags
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|tag| {
            let count = tag["count"]
                .as_i64()
                .or_else(|| tag["count"].as_str()?.parse().ok())
                .unwrap_or(1);
            if count <= 0 {
                return None;
            }
            let name = match_key(tag["name"].as_str()?);
            genre_tag(&name).then_some((std::cmp::Reverse(count), name))
        })
        .collect();
    ranked.sort_unstable();
    let mut top = Vec::with_capacity(3);
    for (_, name) in ranked {
        if !top.contains(&name) {
            top.push(name);
            if top.len() == 3 {
                break;
            }
        }
    }
    top
}

fn genre_tag(name: &str) -> bool {
    const NON_GENRE: &str = concat!(
        "music|artist|artists|album|albums|band|bands|group|duo|trio|singer|solo|male|female|",
        "male vocalist|female vocalist|male vocalists|female vocalists|instrumental|vocal|vocals|",
        "seen live|live|concert|favourites|favorites|favorite|favourite|my favorites|my favourites|",
        "love|loved|awesome|good|amazing|beautiful|cool|chill|relaxing|sad|happy|nostalgia|",
        "classic|classics|underrated|overrated|legendary|guilty pleasure|to listen|listened|",
        "owned|favorites of all time|currently touring|nsfw|explicit|english|spanish|",
        "international|american|british|canadian|australian|japanese|korean|german|french|",
        "italian|swedish|norwegian|finnish|danish|polish|russian|ukrainian|brazilian|mexican|",
        "irish|scottish|welsh|dutch|belgian|greek|portuguese|argentinian|chinese|taiwanese|indian|",
        "us|usa|u.s.a.|uk|u.k.|united kingdom|united states|united states of america|",
        "england|scotland|wales|ireland|canada|australia|new zealand|mexico|brazil|argentina|chile|",
        "colombia|peru|venezuela|spain|france|germany|italy|portugal|netherlands|belgium|",
        "switzerland|austria|sweden|norway|finland|denmark|iceland|poland|greece|russia|ukraine|",
        "japan|china|taiwan|south korea|korea|india|pakistan|turkey|israel|iran|egypt|nigeria|",
        "south africa|jamaica|dominican republic|puerto rico|cuba|philippines|indonesia|thailand|vietnam"
    );
    let decade = name
        .trim_matches('\'')
        .trim_end_matches("'s")
        .trim_end_matches('s');
    (2..=80).contains(&name.len())
        && !name.contains('\0')
        && !decade.bytes().all(|c| c.is_ascii_digit())
        && !name.starts_with("seen live")
        && !name.starts_with("favorite ")
        && !name.starts_with("favourite ")
        && !name.starts_with("my ")
        && !NON_GENRE.split('|').any(|tag| tag == name)
}

pub(crate) async fn resolve_pending(
    pool: PgPool,
    musicbrainz: Arc<MusicBrainz>,
    lastfm: Option<Arc<LastFm>>,
) {
    loop {
        let delay = match resolve_next(&pool, &musicbrainz, lastfm.as_deref()).await {
            Ok(delay) => delay,
            Err(_) => {
                tracing::warn!("listening history genre cache operation failed");
                Duration::from_secs(5)
            }
        };
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
    }
}

async fn resolve_next(
    pool: &PgPool,
    musicbrainz: &MusicBrainz,
    lastfm: Option<&LastFm>,
) -> Result<Duration, sqlx::Error> {
    type Credit = (String, String, i32, DateTime<Utc>);
    let job = sqlx::query_as::<_, Credit>(
        "WITH candidate AS (
            SELECT c.credit_key FROM play_artist_credits c WHERE c.retry_at <= now()
              AND EXISTS (SELECT 1 FROM plays p WHERE p.credit_key=c.credit_key)
            ORDER BY c.retry_at, c.credit_key LIMIT 1 FOR UPDATE SKIP LOCKED
        ) UPDATE play_artist_credits c SET retry_at=clock_timestamp() + INTERVAL '10 minutes'
          FROM candidate WHERE c.credit_key=candidate.credit_key
          RETURNING c.credit_key,c.credit,c.failures,c.retry_at",
    )
    .fetch_optional(pool)
    .await?;
    let Some((key, credit, failures, lease)) = job else {
        return Ok(Duration::from_secs(5));
    };

    let result = tokio::time::timeout(
        Duration::from_secs(9 * 60),
        resolve_credit(
            &credit,
            &Providers {
                musicbrainz,
                lastfm,
            },
        ),
    )
    .await;
    const NO_MATCH: i64 = 30 * 24 * 60 * 60;
    let (artists, failures, retry, delay) = match result {
        Ok(Ok((artists, no_match))) => (Some(Json(artists)), 0, no_match.then_some(NO_MATCH), 0),
        Ok(Err(SourceError::Permanent(_))) => (None, 0, Some(NO_MATCH), 0),
        Ok(Err(SourceError::Transient(_))) | Err(_) => {
            let failures = (failures + 1).min(11);
            (None, failures, Some(30 * (1_i64 << (failures - 1))), 5)
        }
    };
    sqlx::query(
        "UPDATE play_artist_credits SET artists=COALESCE($2,artists), failures=$3,
            retry_at=clock_timestamp() + $4::bigint * INTERVAL '1 second'
         WHERE credit_key=$1 AND retry_at=$5",
    )
    .bind(key)
    .bind(artists)
    .bind(failures)
    .bind(retry)
    .bind(lease)
    .execute(pool)
    .await?;
    Ok(Duration::from_secs(delay))
}

#[cfg(test)]
#[path = "genres_tests.rs"]
mod tests;
