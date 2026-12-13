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
//! Everything runs in one transaction scoped to the conflict's namespace.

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

    let source_id: Uuid = sqlx::query_scalar(
        "SELECT id FROM loom_entities
         WHERE namespace = $1 AND name = $2 AND entity_type = $3
           AND deleted_at IS NULL AND id <> $4
         ORDER BY created_at DESC
         LIMIT 1
         FOR UPDATE",
    )
    .bind(&namespace)
    .bind(&name)
    .bind(&entity_type)
    .bind(target_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| {
        MergeError::SourceNotFound(name.clone(), entity_type.clone(), namespace.clone())
    })?;

    let mut report = MergeReport {
        merged_entity_id: source_id,
        target_entity_id: target_id,
        ..Default::default()
    };

    // Current facts between the two entities would become self-loops.
    let mut removed: Vec<Uuid> = sqlx::query_scalar(
        "UPDATE loom_facts SET deleted_at = now()
         WHERE namespace = $1 AND deleted_at IS NULL AND valid_until IS NULL
           AND ((subject_id = $2 AND object_id = $3) OR (subject_id = $3 AND object_id = $2))
         RETURNING id",
    )
    .bind(&namespace)
    .bind(source_id)
    .bind(target_id)
    .fetch_all(&mut *tx)
    .await?;
    report.facts_deleted = removed.len() as u64;

    // Remaining current facts: fold into an identical target fact if one
    // exists (the one-current-row-per-triple index forbids a duplicate),
    // otherwise repoint.
    let current: Vec<(Uuid, Uuid, String, Uuid, Vec<Uuid>)> = sqlx::query_as(
        "SELECT id, subject_id, predicate, object_id, source_episodes
         FROM loom_facts
         WHERE namespace = $1 AND deleted_at IS NULL AND valid_until IS NULL
           AND (subject_id = $2 OR object_id = $2)",
    )
    .bind(&namespace)
    .bind(source_id)
    .fetch_all(&mut *tx)
    .await?;

    for (fact_id, subject, predicate, object, sources) in current {
        let swap = |id: Uuid| if id == source_id { target_id } else { id };
        let (subject, object) = (swap(subject), swap(object));

        let existing: Option<Uuid> = sqlx::query_scalar(
            "SELECT id FROM loom_facts
             WHERE namespace = $1 AND subject_id = $2 AND predicate = $3 AND object_id = $4
               AND deleted_at IS NULL AND valid_until IS NULL",
        )
        .bind(&namespace)
        .bind(subject)
        .bind(&predicate)
        .bind(object)
        .fetch_optional(&mut *tx)
        .await?;

        if let Some(existing) = existing {
            sqlx::query(
                "UPDATE loom_facts
                 SET source_episodes = source_episodes || ARRAY(
                       SELECT ep FROM unnest($2::uuid[]) ep WHERE ep <> ALL(source_episodes))
                 WHERE id = $1",
            )
            .bind(existing)
            .bind(&sources)
            .execute(&mut *tx)
            .await?;
            sqlx::query("UPDATE loom_facts SET deleted_at = now() WHERE id = $1")
                .bind(fact_id)
                .execute(&mut *tx)
                .await?;
            removed.push(fact_id);
            report.facts_folded += 1;
        } else {
            sqlx::query("UPDATE loom_facts SET subject_id = $2, object_id = $3 WHERE id = $1")
                .bind(fact_id)
                .bind(subject)
                .bind(object)
                .execute(&mut *tx)
                .await?;
            report.facts_repointed += 1;
        }
    }

    // Historical and deleted facts are outside the uniqueness index; repoint
    // them so the entity's history moves with it.
    for column in [
        "UPDATE loom_facts SET subject_id = $2 WHERE namespace = $3 AND subject_id = $1",
        "UPDATE loom_facts SET object_id = $2 WHERE namespace = $3 AND object_id = $1",
    ] {
        sqlx::query(column)
            .bind(source_id)
            .bind(target_id)
            .bind(&namespace)
            .execute(&mut *tx)
            .await?;
    }

    report.summaries_invalidated = sqlx::query(
        "UPDATE loom_summaries SET invalidated_at = now()
         WHERE namespace = $1 AND invalidated_at IS NULL AND deleted_at IS NULL
           AND (source_facts && $2 OR subject_entity_id = $3)",
    )
    .bind(&namespace)
    .bind(&removed)
    .bind(source_id)
    .execute(&mut *tx)
    .await?
    .rows_affected();

    // The target inherits provenance and learns the merged names as aliases.
    sqlx::query(
        "UPDATE loom_entities t
         SET source_episodes = COALESCE(t.source_episodes, '{}') || ARRAY(
               SELECT ep FROM unnest(COALESCE(s.source_episodes, '{}')) ep
               WHERE ep <> ALL(COALESCE(t.source_episodes, '{}'))),
             properties = jsonb_set(
               COALESCE(t.properties, '{}'), '{aliases}',
               COALESCE((
                 SELECT jsonb_agg(DISTINCT a)
                 FROM (
                   SELECT jsonb_array_elements_text(
                            COALESCE(t.properties->'aliases', '[]'::jsonb)) AS a
                   UNION SELECT s.name
                   UNION SELECT jsonb_array_elements_text(
                            COALESCE(s.properties->'aliases', '[]'::jsonb))
                 ) names
                 WHERE a <> t.name
               ), '[]'::jsonb))
         FROM loom_entities s
         WHERE t.id = $1 AND s.id = $2",
    )
    .bind(target_id)
    .bind(source_id)
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "UPDATE loom_entities
         SET deleted_at = now(),
             properties = jsonb_set(COALESCE(properties, '{}'), '{merged_into}', to_jsonb($2::text))
         WHERE id = $1",
    )
    .bind(source_id)
    .bind(target_id.to_string())
    .execute(&mut *tx)
    .await?;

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
