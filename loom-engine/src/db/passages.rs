//! Storage for verbatim episode passages (ADR-017).

use pgvector::Vector;
use sqlx::PgPool;
use uuid::Uuid;

/// A live episode that has no passages yet.
#[derive(Debug, sqlx::FromRow)]
pub struct PendingEpisode {
    pub id: Uuid,
    pub namespace: String,
    pub content: String,
}

/// A passage ready to insert, with its embedding.
#[derive(Debug)]
pub struct NewPassage {
    pub seq: i32,
    pub char_start: i32,
    pub char_end: i32,
    pub content: String,
    pub embedding: Vector,
}

/// Live, non-empty episodes with no passages, oldest first.
pub async fn episodes_without_passages(
    pool: &PgPool,
    limit: i64,
) -> Result<Vec<PendingEpisode>, sqlx::Error> {
    sqlx::query_as::<_, PendingEpisode>(
        r#"
        SELECT e.id, e.namespace, e.content
        FROM loom_episodes e
        WHERE e.deleted_at IS NULL
          AND btrim(e.content) <> ''
          AND NOT EXISTS (SELECT 1 FROM loom_episode_passages p WHERE p.episode_id = e.id)
        ORDER BY e.ingested_at
        LIMIT $1
        "#,
    )
    .bind(limit)
    .fetch_all(pool)
    .await
}

/// Replace an episode's passages in one transaction, so a re-run never
/// leaves a partial set.
pub async fn replace_passages(
    pool: &PgPool,
    episode_id: Uuid,
    namespace: &str,
    passages: &[NewPassage],
) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::query("DELETE FROM loom_episode_passages WHERE episode_id = $1")
        .bind(episode_id)
        .execute(&mut *tx)
        .await?;
    for p in passages {
        sqlx::query(
            r#"
            INSERT INTO loom_episode_passages
                (episode_id, namespace, seq, char_start, char_end, content, embedding)
            VALUES ($1, $2, $3, $4, $5, $6, $7)
            "#,
        )
        .bind(episode_id)
        .bind(namespace)
        .bind(p.seq)
        .bind(p.char_start)
        .bind(p.char_end)
        .bind(&p.content)
        .bind(&p.embedding)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await
}
