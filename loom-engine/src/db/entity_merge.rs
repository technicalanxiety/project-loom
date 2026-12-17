//! Merging an entity-resolution conflict: fold the entity that resolution
//! created separately into the candidate the operator picked.
//!
//! A conflict records the new entity by name, type and namespace (resolution
//! created it because the candidates were too close to call). Merging moves
//! everything known about that entity onto the target and soft-deletes it:
//!
//! - current facts are repointed; one that would duplicate a target fact is
//!   folded into it (sources unioned), and one between the two entities
//!   (which would become a self-loop) is deleted;
//! - historical facts are repointed so history stays attached;
//! - the target gains the entity's source episodes, and its name and aliases
//!   as aliases, so later mentions resolve to the target by alias;
//! - summaries citing removed facts, or about the merged entity, are
//!   invalidated.
//!
//! The merge itself is the SQL function `loom_merge_entities` (migration
//! 028), shared with the migration that merged same-name entities. Everything
//! runs in one transaction scoped to the conflict's namespace.

use serde::Serialize;
use sqlx::PgPool;
use uuid::Uuid;

#[derive(Debug, thiserror::Error)]
pub enum MergeError {
    #[error("conflict {0} not found")]
    ConflictNotFound(Uuid),
    #[error("conflict {0} is already resolved")]
    AlreadyResolved(Uuid),
    #[error("merge target {0} is not a live entity in namespace {1}")]
    InvalidTarget(Uuid, String),
    /// The separately created entity no longer exists (forgotten or merged
    /// some other way), so there is nothing to merge.
    #[error("no live {1} entity named {0:?} to merge in namespace {2}")]
    SourceNotFound(String, String, String),
    #[error("database error: {0}")]
    Sqlx(#[from] sqlx::Error),
}

/// What a merge changed.
#[derive(Debug, Default, Serialize, PartialEq, Eq)]
pub struct MergeReport {
    /// The entity that was merged away (now soft-deleted).
    pub merged_entity_id: Uuid,
    /// The entity it was merged into.
    pub target_entity_id: Uuid,
    /// Facts now pointing at the target instead of the merged entity.
    pub facts_repointed: u64,
    /// Facts folded into an identical target fact.
    pub facts_folded: u64,
    /// Facts deleted because they linked the two entities to each other.
    pub facts_deleted: u64,
    /// Summaries invalidated.
    pub summaries_invalidated: u64,
}

/// Merge the entity behind `conflict_id` into `target_id` and mark the
/// conflict resolved as `merged:<target_id>`.
pub async fn merge_conflict(
    pool: &PgPool,
    conflict_id: Uuid,
    target_id: Uuid,
) -> Result<MergeReport, MergeError> {
    let mut tx = pool.begin().await?;

    let conflict: Option<(String, String, String, Option<bool>)> = sqlx::query_as(
        "SELECT entity_name, entity_type, namespace, resolved
         FROM loom_resolution_conflicts WHERE id = $1 FOR UPDATE",
    )
    .bind(conflict_id)
    .fetch_optional(&mut *tx)
    .await?;
    let (name, entity_type, namespace, resolved) =
        conflict.ok_or(MergeError::ConflictNotFound(conflict_id))?;
    if resolved == Some(true) {
        return Err(MergeError::AlreadyResolved(conflict_id));
    }

    let target_ok: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM loom_entities
         WHERE id = $1 AND namespace = $2 AND deleted_at IS NULL)",
    )
    .bind(target_id)
    .bind(&namespace)
    .fetch_one(&mut *tx)
    .await?;
    if !target_ok {
        return Err(MergeError::InvalidTarget(target_id, namespace));
    }

    // Names are unique among live entities in a namespace (migration 028).
    let source_id: Uuid = sqlx::query_scalar(
        "SELECT id FROM loom_entities
         WHERE namespace = $1 AND lower(name) = lower($2)
           AND deleted_at IS NULL AND id <> $3
         FOR UPDATE",
    )
    .bind(&namespace)
    .bind(&name)
    .bind(target_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| {
        MergeError::SourceNotFound(name.clone(), entity_type.clone(), namespace.clone())
    })?;

    let (facts_repointed, facts_folded, facts_deleted, summaries_invalidated): (
        i64,
        i64,
        i64,
        i64,
    ) = sqlx::query_as("SELECT * FROM loom_merge_entities($1, $2)")
        .bind(source_id)
        .bind(target_id)
        .fetch_one(&mut *tx)
        .await?;
    let report = MergeReport {
        merged_entity_id: source_id,
        target_entity_id: target_id,
        facts_repointed: facts_repointed as u64,
        facts_folded: facts_folded as u64,
        facts_deleted: facts_deleted as u64,
        summaries_invalidated: summaries_invalidated as u64,
    };

    sqlx::query(
        "UPDATE loom_resolution_conflicts
         SET resolved = true, resolution = $2, resolved_at = now()
         WHERE id = $1",
    )
    .bind(conflict_id)
    .bind(format!("merged:{target_id}"))
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;

    tracing::info!(
        conflict_id = %conflict_id,
        namespace,
        ?report,
        "conflict resolved by merging entities"
    );

    Ok(report)
}
