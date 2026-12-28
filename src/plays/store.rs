use sqlx::{PgPool, Postgres, Transaction};
use std::collections::BTreeMap;

use super::Upload;

pub(crate) async fn ensure(tx: &mut Transaction<'_, Postgres>) -> Result<(), sqlx::Error> {
    sqlx::raw_sql(
        "CREATE TABLE IF NOT EXISTS play_history_clear (
            user_id BIGINT PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
            cleared_at TIMESTAMPTZ NOT NULL
        );
        CREATE TABLE IF NOT EXISTS play_pauses (
            user_id BIGINT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
            started_at TIMESTAMPTZ NOT NULL,
            ended_at TIMESTAMPTZ,
            PRIMARY KEY (user_id, started_at)
        );
        CREATE UNIQUE INDEX IF NOT EXISTS play_one_open_pause ON play_pauses(user_id)
            WHERE ended_at IS NULL;
        CREATE TABLE IF NOT EXISTS plays (
            user_id BIGINT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
            id TEXT NOT NULL,
            source TEXT NOT NULL,
            track_id TEXT NOT NULL,
            title TEXT NOT NULL,
            artist TEXT NOT NULL,
            credit_key TEXT,
            album TEXT,
            duration_ms BIGINT,
            image_url TEXT,
            started_at TIMESTAMPTZ NOT NULL,
            ended_at TIMESTAMPTZ NOT NULL,
            utc_offset_minutes INTEGER NOT NULL,
            local_started_at TIMESTAMP GENERATED ALWAYS AS
                ((started_at AT TIME ZONE 'UTC') + utc_offset_minutes * INTERVAL '1 minute') STORED,
            listened_ms BIGINT NOT NULL,
            PRIMARY KEY (user_id, id)
        );
        CREATE INDEX IF NOT EXISTS plays_by_local_time ON plays(user_id, local_started_at);
        CREATE INDEX IF NOT EXISTS plays_by_track_time ON plays(user_id, source, track_id, started_at);
        CREATE INDEX IF NOT EXISTS plays_by_credit ON plays(credit_key, user_id, started_at, id);
        CREATE TABLE IF NOT EXISTS play_uploads (
            user_id BIGINT NOT NULL,
            id TEXT NOT NULL,
            client_id TEXT NOT NULL,
            play_id TEXT NOT NULL,
            PRIMARY KEY (user_id, id),
            FOREIGN KEY (user_id, play_id) REFERENCES plays(user_id, id) ON DELETE CASCADE
        );
        CREATE INDEX IF NOT EXISTS play_uploads_by_client ON play_uploads(user_id, play_id, client_id);
        CREATE TABLE IF NOT EXISTS play_artist_credits (
            credit_key TEXT PRIMARY KEY,
            credit TEXT NOT NULL,
            artists JSONB,
            retry_at TIMESTAMPTZ DEFAULT now(),
            failures INTEGER NOT NULL DEFAULT 0
        );
        CREATE INDEX IF NOT EXISTS play_artist_credits_due ON play_artist_credits(retry_at)
            WHERE retry_at IS NOT NULL;",
    )
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn lock_user(
    pool: &PgPool,
    user: i64,
) -> Result<Transaction<'static, Postgres>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::query_scalar::<_, i64>("SELECT id FROM users WHERE id=$1 FOR NO KEY UPDATE")
        .bind(user)
        .fetch_one(&mut *tx)
        .await?;
    Ok(tx)
}

pub(super) async fn upload(pool: &PgPool, user: i64, input: Upload) -> Result<(), sqlx::Error> {
    let mut tx = lock_user(pool, user).await?;
    let mut credits = BTreeMap::new();
    for play in input.plays {
        let credit_key = super::credit_key(&play.artist);
        // The receipt remembers every client that contributed to a canonical row, not just the
        // first one. Otherwise that client's next replay could get absorbed by its own mirror.
        let inserted: bool = sqlx::query_scalar(
            "WITH eligible AS (
                SELECT 1 WHERE NOT EXISTS (SELECT 1 FROM play_uploads WHERE user_id=$1 AND id=$2)
                  AND NOT EXISTS (SELECT 1 FROM play_history_clear WHERE user_id=$1 AND cleared_at >= $4)
                  AND NOT EXISTS (SELECT 1 FROM play_pauses WHERE user_id=$1 AND started_at <= $4
                      AND (ended_at IS NULL OR ended_at > $4))
            ), mirror AS (
                SELECT p.id FROM plays p JOIN eligible ON true
                WHERE p.user_id=$1 AND p.source=$6 AND p.track_id=$7
                  AND p.started_at < $5 AND p.ended_at > $4 AND $4 < $5
                  AND p.started_at < p.ended_at
                  AND NOT EXISTS (SELECT 1 FROM play_uploads u
                      WHERE u.user_id=$1 AND u.play_id=p.id AND u.client_id=$3)
                ORDER BY LEAST(p.ended_at, $5) - GREATEST(p.started_at, $4) DESC, p.started_at, p.id
                LIMIT 1
            ), updated AS (
                UPDATE plays SET listened_ms=GREATEST(listened_ms, $14)
                WHERE user_id=$1 AND id=(SELECT id FROM mirror) RETURNING id
            ), inserted AS (
                INSERT INTO plays(user_id,id,source,track_id,title,artist,credit_key,album,duration_ms,
                                  image_url,started_at,ended_at,utc_offset_minutes,listened_ms)
                SELECT $1,$2,$6,$7,$8,$9,$10,$11,$12,$13,$4,$5,$15,$14 FROM eligible
                WHERE NOT EXISTS (SELECT 1 FROM mirror) RETURNING id
            ), receipt AS (
                INSERT INTO play_uploads(user_id,id,client_id,play_id)
                SELECT $1,$2,$3,id FROM (SELECT id FROM updated UNION ALL SELECT id FROM inserted) retained
            )
            SELECT EXISTS (SELECT 1 FROM inserted)",
        )
        .bind(user)
        .bind(&play.id)
        .bind(&input.client_id)
        .bind(play.started_at)
        .bind(play.ended_at)
        .bind(&play.source)
        .bind(&play.track_id)
        .bind(&play.title)
        .bind(&play.artist)
        .bind(credit_key.as_deref())
        .bind(&play.album)
        .bind(play.duration_ms)
        .bind(&play.image_url)
        .bind(play.listened_ms)
        .bind(play.utc_offset_minutes)
        .fetch_one(&mut *tx)
        .await?;
        if inserted && let Some(key) = credit_key {
            credits.entry(key).or_insert(play.artist);
        }
    }
    if !credits.is_empty() {
        // Keep shared-credit writes in the same order across users to prevent deadlocks.
        let (keys, credits): (Vec<_>, Vec<_>) = credits.into_iter().unzip();
        sqlx::query(
            "INSERT INTO play_artist_credits(credit_key,credit)
             SELECT key,credit FROM unnest($1::text[], $2::text[]) AS credits(key,credit)
             ORDER BY key COLLATE \"C\"
             ON CONFLICT (credit_key) DO NOTHING",
        )
        .bind(keys)
        .bind(credits)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await
}

pub(super) async fn paused(pool: &PgPool, user: i64) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM play_pauses WHERE user_id=$1 AND ended_at IS NULL)",
    )
    .bind(user)
    .fetch_one(pool)
    .await
}

pub(super) async fn set_paused(pool: &PgPool, user: i64, paused: bool) -> Result<(), sqlx::Error> {
    let mut tx = lock_user(pool, user).await?;
    if paused {
        sqlx::query(
            "INSERT INTO play_pauses(user_id,started_at) VALUES ($1,clock_timestamp())
             ON CONFLICT (user_id) WHERE ended_at IS NULL DO NOTHING",
        )
        .bind(user)
        .execute(&mut *tx)
        .await?;
    } else {
        sqlx::query("UPDATE play_pauses SET ended_at=clock_timestamp() WHERE user_id=$1 AND ended_at IS NULL")
            .bind(user)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await
}

pub(super) async fn clear(pool: &PgPool, user: i64) -> Result<(), sqlx::Error> {
    let mut tx = lock_user(pool, user).await?;
    sqlx::query(
        "INSERT INTO play_history_clear(user_id,cleared_at) VALUES ($1,clock_timestamp())
         ON CONFLICT (user_id) DO UPDATE SET cleared_at=EXCLUDED.cleared_at",
    )
    .bind(user)
    .execute(&mut *tx)
    .await?;
    sqlx::query("DELETE FROM plays WHERE user_id=$1")
        .bind(user)
        .execute(&mut *tx)
        .await?;
    tx.commit().await
}
