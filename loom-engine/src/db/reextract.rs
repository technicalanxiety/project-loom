//! Re-extracting a namespace: clear what extraction derived and reprocess
//! every episode with the current prompts and model.
//!
//! Requeueing alone is not enough: an exact triple that the new extraction
//! produces again dedups onto the old row, and a wrong fact it no longer
//! produces is never removed. So facts, procedures and summaries are
//! soft-deleted first. Episodes keep their content (unlike `loom_forget`),
//! and entities are kept, so merges and aliases survive and new extractions
//! resolve onto them. Pinned facts are kept too.

use serde::Serialize;
use sqlx::PgPool;
use uuid::Uuid;

#[derive(Debug, thiserror::Error)]
pub enum ReextractError {
    #[error("namespace {0} not found")]
    NotFound(String),
    /// Clearing facts under a claimed episode would race with the facts it
    /// is about to insert, and the claim would keep it from being requeued.
    #[error("episode {0} is being processed; retry once processing finishes")]
    Processing(Uuid),
    #[error("database error: {0}")]
    Sqlx(#[from] sqlx::Error),
}

/// What a re-extract cleared and requeued.
#[derive(Debug, Default, Serialize, PartialEq, Eq)]
pub struct ReextractReport {
    pub facts_deleted: u64,
    pub procedures_deleted: u64,
    pub summaries_deleted: u64,
    pub episodes_requeued: u64,
}

/// Soft-delete a namespace's facts (except pinned ones), procedures and
/// summaries, and requeue every live episode through the same reset as
/// `requeue_episode`. Runs in one transaction.
pub async fn reextract_namespace(
    pool: &PgPool,
    namespace: &str,
) -> Result<ReextractReport, ReextractError> {
    let mut tx = pool.begin().await?;

    let known: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM loom_namespace_config WHERE namespace = $1)",
    )
    .bind(namespace)
    .fetch_one(&mut *tx)
    .await?;
    if !known {
        return Err(ReextractError::NotFound(namespace.to_string()));
    }

    // Locking the rows makes a concurrent worker claim wait for this
    // transaction, so no episode can start processing in between.
    let processing: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT id, processing_status FROM loom_episodes
         WHERE namespace = $1 AND deleted_at IS NULL
         FOR UPDATE",
    )
    .bind(namespace)
    .fetch_all(&mut *tx)
    .await?;
    if let Some((id, _)) = processing.iter().find(|(_, s)| s == "processing") {
        return Err(ReextractError::Processing(*id));
    }

    let facts_deleted = sqlx::query(
        "UPDATE loom_facts f SET deleted_at = now()
         WHERE f.namespace = $1 AND f.deleted_at IS NULL
           AND NOT EXISTS (
               SELECT 1 FROM loom_fact_state fs
               WHERE fs.fact_id = f.id AND fs.pinned
           )",
    )
    .bind(namespace)
    .execute(&mut *tx)
    .await?
    .rows_affected();

    let procedures_deleted = sqlx::query(
        "UPDATE loom_procedures SET deleted_at = now()
         WHERE namespace = $1 AND deleted_at IS NULL",
    )
    .bind(namespace)
    .execute(&mut *tx)
    .await?
    .rows_affected();

    let summaries_deleted = sqlx::query(
        "UPDATE loom_summaries SET deleted_at = now()
         WHERE namespace = $1 AND deleted_at IS NULL",
    )
    .bind(namespace)
    .execute(&mut *tx)
    .await?
    .rows_affected();

    let episodes_requeued = sqlx::query(
        "UPDATE loom_episodes
         SET processing_status       = 'pending',
             processing_attempts     = 0,
             processing_last_attempt = NULL,
             processing_last_error   = NULL,
             processed               = false
         WHERE namespace = $1 AND deleted_at IS NULL",
    )
    .bind(namespace)
    .execute(&mut *tx)
    .await?
    .rows_affected();

    tx.commit().await?;

    Ok(ReextractReport {
        facts_deleted,
        procedures_deleted,
        summaries_deleted,
        episodes_requeued,
    })
}
