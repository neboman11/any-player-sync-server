use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Datelike, NaiveDate, NaiveDateTime, TimeDelta, Timelike, Utc};
use futures_util::TryStreamExt;
use serde::Serialize;
use sqlx::{PgPool, types::Json};

use crate::match_keys::{match_key, review_title};

use super::{MAX_OFFSET_MINUTES, credit_parts, genres::Artist};

#[derive(Serialize)]
pub(crate) struct Review {
    year: i32,
    years: Vec<i32>,
    first_play_at: Option<DateTime<Utc>>,
    plays: u64,
    listened_ms: i64,
    songs: usize,
    artists: usize,
    top_songs: Vec<Song>,
    top_artists: Vec<TopArtist>,
    top_genres: Vec<TopGenre>,
    genre_coverage: f64,
    months: [i64; 12],
    hours: [i64; 24],
    discoveries: Vec<Discovery>,
}

#[derive(Clone, Copy, Default, Serialize)]
struct Totals {
    plays: u64,
    listened_ms: i64,
}

impl Totals {
    fn add(&mut self, ms: i64) {
        self.plays += 1;
        self.listened_ms += ms;
    }

    fn rank(self) -> (u64, i64) {
        (self.plays, self.listened_ms)
    }
}

#[derive(Serialize)]
struct Song {
    title: String,
    artist: String,
    image_url: Option<String>,
    #[serde(flatten)]
    totals: Totals,
}

#[derive(Serialize)]
struct TopArtist {
    name: String,
    image_url: Option<String>,
    #[serde(flatten)]
    totals: Totals,
}

#[derive(Serialize)]
struct TopGenre {
    name: String,
    #[serde(flatten)]
    totals: Totals,
}

#[derive(Serialize)]
struct Discovery {
    month: usize,
    count: usize,
    name: String,
    plays: u64,
}

struct ArtistStats<'a> {
    name: &'a str,
    totals: Totals,
    months: [Totals; 12],
}

fn january(year: i32) -> NaiveDateTime {
    NaiveDate::from_ymd_opt(year, 1, 1)
        .expect("validated review year")
        .and_time(chrono::NaiveTime::MIN)
}

pub(super) async fn load(pool: &PgPool, user: i64, year: i32) -> Result<Review, sqlx::Error> {
    let first = january(year);
    let next = january(year + 1);
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .execute(&mut *tx)
        .await?;
    let years: Vec<i32> = sqlx::query_scalar(
        "SELECT DISTINCT EXTRACT(YEAR FROM local_started_at)::int AS year FROM plays
         WHERE user_id=$1 ORDER BY year DESC",
    )
    .bind(user)
    .fetch_all(&mut *tx)
    .await?;
    let mut review = Review {
        year,
        years,
        first_play_at: None,
        plays: 0,
        listened_ms: 0,
        songs: 0,
        artists: 0,
        top_songs: Vec::new(),
        top_artists: Vec::new(),
        top_genres: Vec::new(),
        genre_coverage: 0.0,
        months: [0; 12],
        hours: [0; 24],
        discoveries: Vec::new(),
    };
    if !review.years.contains(&year) {
        tx.commit().await?;
        return Ok(review);
    }

    // Only the first occurrence of each credit is needed to establish the first play of each
    // credited artist. Compare actual UTC starts; report the winning play's local year and month.
    let mut names = HashMap::new();
    let mut first_play_by_artist = HashMap::new();
    {
        type Credit = (
            String,
            String,
            DateTime<Utc>,
            NaiveDateTime,
            Option<Json<Vec<Artist>>>,
        );
        let mut rows = sqlx::query_as::<_, Credit>(
            "SELECT DISTINCT ON (p.credit_key) p.credit_key,p.artist,p.started_at,p.local_started_at,c.artists
             FROM plays p LEFT JOIN play_artist_credits c ON c.credit_key=p.credit_key
             WHERE p.user_id=$1 AND p.credit_key IS NOT NULL AND p.started_at < $2
             ORDER BY p.credit_key,p.started_at,p.id",
        ).bind(user).bind(next.and_utc() + TimeDelta::minutes(MAX_OFFSET_MINUTES.into())).fetch(&mut *tx);
        while let Some((credit_key, credit, utc, local, resolved)) = rows.try_next().await? {
            let artists = match resolved {
                Some(Json(artists)) => artists,
                None => credit_parts(&credit)
                    .map(|name| Artist {
                        name: name.into(),
                        genres: vec![],
                    })
                    .collect(),
            };
            let mut distinct = HashMap::with_capacity(artists.len());
            for artist in artists {
                let key = match_key(&artist.name);
                let earliest = first_play_by_artist
                    .entry(key.clone())
                    .or_insert((utc, local));
                *earliest = (*earliest).min((utc, local));
                distinct.entry(key).or_insert(artist);
            }
            names.insert(credit_key, distinct);
        }
    }
    let mut artist_stats = HashMap::<&str, ArtistStats>::new();
    let mut genre_stats = HashMap::<&str, Totals>::new();
    let mut song_stats = HashMap::<(String, Option<String>), Song>::new();
    let mut covered_ms = 0;
    let mut play_genres = HashSet::new();
    {
        type Play = (
            String,
            String,
            Option<String>,
            Option<String>,
            DateTime<Utc>,
            NaiveDateTime,
            i64,
        );
        let mut rows = sqlx::query_as::<_, Play>(
            "SELECT title,artist,credit_key,image_url,started_at,local_started_at,listened_ms
             FROM plays WHERE user_id=$1 AND local_started_at >= $2 AND local_started_at < $3
             ORDER BY started_at,id",
        )
        .bind(user)
        .bind(first)
        .bind(next)
        .fetch(&mut *tx);
        while let Some((title, artist, credit, image_url, utc, local, ms)) = rows.try_next().await?
        {
            review.first_play_at.get_or_insert(utc);
            review.plays += 1;
            review.listened_ms += ms;
            let month = local.month0() as usize;
            review.months[month] += ms;
            review.hours[local.hour() as usize] += ms;

            if let Some(artists) = credit.as_ref().and_then(|key| names.get(key)) {
                for (key, artist) in artists {
                    let stats = artist_stats.entry(key.as_str()).or_insert(ArtistStats {
                        name: &artist.name,
                        totals: Totals::default(),
                        months: [Totals::default(); 12],
                    });
                    stats.totals.add(ms);
                    stats.months[month].add(ms);
                    play_genres.extend(artist.genres.iter().map(String::as_str));
                }
                if !play_genres.is_empty() {
                    covered_ms += ms;
                    for genre in play_genres.drain() {
                        genre_stats.entry(genre).or_default().add(ms);
                    }
                }
            }

            let mut title_key = match_key(&title);
            title_key.truncate(review_title(&title_key).len());
            let key = (title_key, credit);
            let song = song_stats.entry(key).or_insert_with(|| Song {
                title,
                artist,
                image_url: None,
                totals: Totals::default(),
            });
            if song.image_url.is_none() {
                song.image_url = image_url;
            }
            song.totals.add(ms);
        }
    }
    tx.commit().await?;
    review.songs = song_stats.len();
    review.artists = artist_stats.len();
    if review.listened_ms > 0 {
        review.genre_coverage = covered_ms as f64 / review.listened_ms as f64;
    }

    let mut discovered: [Vec<&ArtistStats>; 12] = std::array::from_fn(|_| Vec::new());
    for (key, stats) in &artist_stats {
        let (_, local) = first_play_by_artist[*key];
        if local.year() == year {
            discovered[local.month0() as usize].push(stats);
        }
    }
    for (month, artists) in discovered.into_iter().enumerate() {
        if let Some(winner) = artists
            .iter()
            .min_by_key(|stats| (std::cmp::Reverse(stats.months[month].rank()), stats.name))
        {
            review.discoveries.push(Discovery {
                month: month + 1,
                count: artists.len(),
                name: winner.name.into(),
                plays: winner.months[month].plays,
            });
        }
    }
    let mut songs = song_stats.into_values().collect::<Vec<_>>();
    songs.sort_unstable_by(|a, b| {
        b.totals
            .rank()
            .cmp(&a.totals.rank())
            .then_with(|| (&a.title, &a.artist).cmp(&(&b.title, &b.artist)))
    });
    songs.truncate(5);
    review.top_songs = songs;
    let mut artists = artist_stats.into_values().collect::<Vec<_>>();
    artists.sort_unstable_by_key(|a| (std::cmp::Reverse(a.totals.rank()), a.name));
    review.top_artists = artists
        .into_iter()
        .take(5)
        .map(|a| TopArtist {
            name: a.name.into(),
            image_url: None,
            totals: a.totals,
        })
        .collect();
    let mut genres = genre_stats.into_iter().collect::<Vec<_>>();
    genres.sort_unstable_by_key(|(name, total)| (std::cmp::Reverse(total.rank()), *name));
    review.top_genres = genres
        .into_iter()
        .take(5)
        .map(|(name, totals)| TopGenre {
            name: name.into(),
            totals,
        })
        .collect();
    Ok(review)
}
