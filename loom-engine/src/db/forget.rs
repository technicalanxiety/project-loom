//! Forgetting on request: purge an episode or delete a fact, and cascade to
//! the knowledge derived from it.
//!
//! Episodes keep a tombstone row (id, timestamps, `deletion_reason`) for
//! audit, but every column that can carry the original words is cleared:
//! `content`, `embedding`, `metadata`, `participants`, `tags`, and
//! `processing_last_error`. See ADR-012.
//!
//! Every statement is scoped to the caller's namespace, and the whole
//! cascade runs in one transaction.

use serde::Serialize;
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

#[derive(Debug, thiserror::Error)]
pub enum ForgetError {
    #[error("{0} {1} not found in namespace {2}")]
    NotFound(&'static str, Uuid, String),
    /// The worker has claimed this episode; forgetting now could race with
    /// facts it is about to insert.
    #[error("episode {0} is being processed; retry once processing finishes")]
    Processing(Uuid),
    #[error("database error: {0}")]
    Sqlx(#[from] sqlx::Error),
}

/// What a forget request removed.
#[derive(Debug, Default, Serialize, PartialEq, Eq)]
pub struct ForgetReport {
    /// Episodes purged (0 or 1).
    pub episodes_purged: u64,
    /// Facts soft-deleted because their only source was forgotten, or
    /// because the fact itself was forgotten.
    pub facts_deleted: u64,
    /// Facts kept (other sources remain) with the episode removed from
    /// their provenance.
    pub facts_detached: u64,
    /// Summaries invalidated because they cite a deleted fact.
    pub summaries_invalidated: u64,
    /// Procedures soft-deleted because their only source was forgotten.
    pub procedures_deleted: u64,
    /// Entities soft-deleted because nothing references them any more.
    pub entities_deleted: u64,
}

/// Purge an episode and cascade to derived knowledge.
pub async fn forget_episode(
    pool: &PgPool,
    namespace: &str,
    episode_id: Uuid,
    reason: &str,
) -> Result<ForgetReport, ForgetError> {
    let mut tx = pool.begin().await?;

    let status: Option<String> = sqlx::query_scalar(
        "SELECT processing_status FROM loom_episodes
         WHERE id = $1 AND namespace = $2 AND deleted_at IS NULL
         FOR UPDATE",
    )
    .bind(episode_id)
    .bind(namespace)
    .fetch_optional(&mut *tx)
    .await?;

    match status.as_deref() {
        None => {
            return Err(ForgetError::NotFound(
                "episode",
                episode_id,
                namespace.to_string(),
            ))
        }
        Some("processing") => return Err(ForgetError::Processing(episode_id)),
        Some(_) => {}
    }

    sqlx::query(
        "UPDATE loom_episodes
         SET deleted_at = now(),
             deletion_reason = $2,
             content = '',
             content_hash = 'forgotten:' || id::text,
             embedding = NULL,
             metadata = '{}'::jsonb,
             participants = NULL,
             tags = NULL,
             processing_last_error = NULL
         WHERE id = $1",
    )
    .bind(episode_id)
    .bind(reason)
    .execute(&mut *tx)
    .await?;

    let mut report = ForgetReport {
        episodes_purged: 1,
        ..Default::default()
    };

    let deleted_facts: Vec<Uuid> = sqlx::query_scalar(
        "UPDATE loom_facts
         SET deleted_at = now()
         WHERE namespace = $2
           AND deleted_at IS NULL
           AND $1 = ANY(source_episodes)
           AND cardinality(array_remove(source_episodes, $1)) = 0
         RETURNING id",
    )
    .bind(episode_id)
    .bind(namespace)
    .fetch_all(&mut *tx)
    .await?;
    report.facts_deleted = deleted_facts.len() as u64;

    report.facts_detached = sqlx::query(
        "UPDATE loom_facts
         SET source_episodes = array_remove(source_episodes, $1)
         WHERE namespace = $2
           AND deleted_at IS NULL
           AND $1 = ANY(source_episodes)",
    )
    .bind(episode_id)
    .bind(namespace)
    .execute(&mut *tx)
    .await?
    .rows_affected();

    report.summaries_invalidated = invalidate_summaries(&mut tx, namespace, &deleted_facts).await?;

    report.procedures_deleted = sqlx::query(
        "UPDATE loom_procedures
         SET deleted_at = now()
         WHERE namespace = $2
           AND deleted_at IS NULL
           AND $1 = ANY(source_episodes)
           AND cardinality(array_remove(source_episodes, $1)) = 0",
    )
    .bind(episode_id)
    .bind(namespace)
    .execute(&mut *tx)
    .await?
    .rows_affected();

    sqlx::query(
        "UPDATE loom_procedures
         SET source_episodes = array_remove(source_episodes, $1)
         WHERE namespace = $2
           AND deleted_at IS NULL
           AND $1 = ANY(source_episodes)",
    )
    .bind(episode_id)
    .bind(namespace)
    .execute(&mut *tx)
    .await?;

    // Entities this episode mentioned lose it from their provenance. Any of
    // them left with no other source episode and no current fact pointing
    // at them is no longer known from anywhere, so it goes too.
    let touched_entities: Vec<Uuid> = sqlx::query_scalar(
        "UPDATE loom_entities
         SET source_episodes = array_remove(source_episodes, $1)
         WHERE namespace = $2
           AND deleted_at IS NULL
           AND $1 = ANY(source_episodes)
         RETURNING id",
    )
    .bind(episode_id)
    .bind(namespace)
    .fetch_all(&mut *tx)
    .await?;

    report.entities_deleted = sqlx::query(
        "UPDATE loom_entities e
         SET deleted_at = now(),
             properties = jsonb_set(COALESCE(e.properties, '{}'), '{deletion_reason}',
                                    to_jsonb('forgotten with episode ' || $2::text))
         WHERE e.id = ANY($1)
           AND cardinality(COALESCE(e.source_episodes, '{}')) = 0
           AND NOT EXISTS (
             SELECT 1 FROM loom_facts f
             WHERE f.deleted_at IS NULL
               AND (f.subject_id = e.id OR f.object_id = e.id)
           )",
    )
    .bind(&touched_entities)
    .bind(episode_id)
    .execute(&mut *tx)
    .await?
    .rows_affected();

    tx.commit().await?;

    tracing::info!(
        namespace,
        episode_id = %episode_id,
        ?report,
        "episode forgotten"
    );

    Ok(report)
}

/// Delete a single fact and invalidate summaries that cite it.
pub async fn forget_fact(
    pool: &PgPool,
    namespace: &str,
    fact_id: Uuid,
) -> Result<ForgetReport, ForgetError> {
    let mut tx = pool.begin().await?;

    let deleted: Vec<Uuid> = sqlx::query_scalar(
        "UPDATE loom_facts
         SET deleted_at = now()
         WHERE id = $1 AND namespace = $2 AND deleted_at IS NULL
         RETURNING id",
    )
    .bind(fact_id)
    .bind(namespace)
    .fetch_all(&mut *tx)
    .await?;

    if deleted.is_empty() {
        return Err(ForgetError::NotFound(
            "fact",
            fact_id,
            namespace.to_string(),
        ));
    }

    let report = ForgetReport {
        facts_deleted: 1,
        summaries_invalidated: invalidate_summaries(&mut tx, namespace, &deleted).await?,
        ..Default::default()
    };

    tx.commit().await?;

    tracing::info!(namespace, fact_id = %fact_id, ?report, "fact forgotten");

    Ok(report)
}

async fn invalidate_summaries(
    tx: &mut Transaction<'_, Postgres>,
    namespace: &str,
    fact_ids: &[Uuid],
) -> Result<u64, sqlx::Error> {
    if fact_ids.is_empty() {
        return Ok(0);
    }
    Ok(sqlx::query(
        "UPDATE loom_summaries
         SET invalidated_at = now()
         WHERE namespace = $1
           AND invalidated_at IS NULL
           AND deleted_at IS NULL
           AND source_facts && $2",
    )
    .bind(namespace)
    .bind(fact_ids)
    .execute(&mut **tx)
    .await?
    .rows_affected())
}
