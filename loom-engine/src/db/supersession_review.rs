//! The user's final say on supersessions (ADR-021).
//!
//! The judge's supersessions apply at once. The user can restore a retired
//! fact, which also stops the same new fact from retiring it again, or keep
//! the supersession, and can change either decision later.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

#[derive(Debug, thiserror::Error)]
pub enum ReviewError {
    #[error("fact not found")]
    NotFound,
    /// The page was stale: another change already replaced this supersession.
    #[error("that fact is no longer superseded by this one; reload the page")]
    Stale,
    #[error("database error: {0}")]
    Sqlx(#[from] sqlx::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, sqlx::Type)]
#[serde(rename_all = "snake_case")]
#[sqlx(type_name = "text", rename_all = "snake_case")]
pub enum Decision {
    Kept,
    Restored,
}

/// One supersession: the retired fact, the fact that retired it, and what the
/// user decided. `*_asserted_at` is when the source interaction happened.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct SupersessionReview {
    pub namespace: String,
    pub old_fact_id: Uuid,
    pub old_subject: String,
    pub old_predicate: String,
    pub old_object: String,
    pub old_asserted_at: DateTime<Utc>,
    pub old_episodes: Vec<Uuid>,
    pub new_fact_id: Uuid,
    pub new_subject: String,
    pub new_predicate: String,
    pub new_object: String,
    pub new_asserted_at: DateTime<Utc>,
    pub new_episodes: Vec<Uuid>,
    /// `None` until the user decides.
    pub decision: Option<Decision>,
}

/// Every supersession in force, plus the ones the user undid, newest first.
pub async fn list_supersessions(pool: &PgPool) -> Result<Vec<SupersessionReview>, sqlx::Error> {
    sqlx::query_as(
        r#"
        WITH pair AS (
            SELECT id AS old_id, superseded_by AS new_id
            FROM loom_facts
            WHERE deleted_at IS NULL AND superseded_by IS NOT NULL
            UNION
            SELECT r.old_fact_id, r.new_fact_id
            FROM loom_supersession_reviews r
            JOIN loom_facts o ON o.id = r.old_fact_id AND o.deleted_at IS NULL
            JOIN loom_facts n ON n.id = r.new_fact_id AND n.deleted_at IS NULL
            WHERE r.decision = 'restored'
        )
        SELECT o.namespace,
               o.id AS old_fact_id, os.name AS old_subject,
               o.predicate AS old_predicate, oo.name AS old_object,
               COALESCE((SELECT MAX(e.occurred_at) FROM loom_episodes e
                         WHERE e.id = ANY(o.source_episodes)), o.valid_from) AS old_asserted_at,
               o.source_episodes AS old_episodes,
               n.id AS new_fact_id, ns.name AS new_subject,
               n.predicate AS new_predicate, no.name AS new_object,
               COALESCE((SELECT MAX(e.occurred_at) FROM loom_episodes e
                         WHERE e.id = ANY(n.source_episodes)), n.valid_from) AS new_asserted_at,
               n.source_episodes AS new_episodes,
               loom_supersession_decision(o.id, n.id) AS decision
        FROM pair
        JOIN loom_facts o ON o.id = pair.old_id
        JOIN loom_facts n ON n.id = pair.new_id
        JOIN loom_entities os ON os.id = o.subject_id
        JOIN loom_entities oo ON oo.id = o.object_id
        JOIN loom_entities ns ON ns.id = n.subject_id
        JOIN loom_entities no ON no.id = n.object_id
        ORDER BY new_asserted_at DESC, o.id
        "#,
    )
    .fetch_all(pool)
    .await
}

/// Record the user's decision and make the facts match it.
///
/// Restoring makes the old fact current, unless its exact triple is already
/// current again as another row. Keeping retires it again if an earlier
/// decision had restored it.
pub async fn decide(
    pool: &PgPool,
    namespace: &str,
    old_fact_id: Uuid,
    new_fact_id: Uuid,
    decision: Decision,
) -> Result<(), ReviewError> {
    let mut tx = pool.begin().await?;

    let superseded_by: Option<Uuid> = sqlx::query_scalar(
        "SELECT superseded_by FROM loom_facts
         WHERE id = $1 AND namespace = $2 AND deleted_at IS NULL
         FOR UPDATE",
    )
    .bind(old_fact_id)
    .bind(namespace)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(ReviewError::NotFound)?;

    let decided_before: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM loom_supersession_reviews
                        WHERE old_fact_id = $1 AND new_fact_id = $2)",
    )
    .bind(old_fact_id)
    .bind(new_fact_id)
    .fetch_one(&mut *tx)
    .await?;
    if superseded_by != Some(new_fact_id) && !decided_before {
        return Err(ReviewError::Stale);
    }

    match decision {
        Decision::Restored => {
            sqlx::query(
                "UPDATE loom_facts old
                 SET valid_until = NULL,
                     superseded_by = NULL,
                     evidence_status = 'extracted'
                 WHERE old.id = $1
                   AND old.superseded_by = $2
                   AND NOT EXISTS (
                     SELECT 1 FROM loom_facts cur
                     WHERE cur.namespace = old.namespace
                       AND cur.subject_id = old.subject_id
                       AND cur.predicate = old.predicate
                       AND cur.object_id = old.object_id
                       AND cur.deleted_at IS NULL
                       AND cur.valid_until IS NULL
                   )",
            )
            .bind(old_fact_id)
            .bind(new_fact_id)
            .execute(&mut *tx)
            .await?;
        }
        Decision::Kept => {
            let retired = sqlx::query(
                "UPDATE loom_facts old
                 SET valid_until = new.valid_from,
                     superseded_by = new.id,
                     evidence_status = 'superseded'
                 FROM loom_facts new
                 WHERE old.id = $1
                   AND old.valid_until IS NULL
                   AND new.id = $2
                   AND new.deleted_at IS NULL",
            )
            .bind(old_fact_id)
            .bind(new_fact_id)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            if retired > 0 {
                sqlx::query(
                    "UPDATE loom_summaries SET invalidated_at = now()
                     WHERE $1 = ANY(source_facts)
                       AND deleted_at IS NULL AND invalidated_at IS NULL",
                )
                .bind(old_fact_id)
                .execute(&mut *tx)
                .await?;
            }
        }
    }

    sqlx::query(
        "INSERT INTO loom_supersession_reviews (old_fact_id, new_fact_id, decision)
         VALUES ($1, $2, $3)
         ON CONFLICT (old_fact_id, new_fact_id)
         DO UPDATE SET decision = EXCLUDED.decision, decided_at = now()",
    )
    .bind(old_fact_id)
    .bind(new_fact_id)
    .bind(decision)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;

    tracing::info!(namespace, %old_fact_id, %new_fact_id, ?decision, "supersession reviewed");
    Ok(())
}

/// Whether the user has ruled that `new_fact_id` does not retire `old_fact_id`.
pub async fn is_overruled(
    pool: &PgPool,
    old_fact_id: Uuid,
    new_fact_id: Uuid,
) -> Result<bool, sqlx::Error> {
    let decision: Option<Decision> =
        sqlx::query_scalar("SELECT loom_supersession_decision($1, $2)")
            .bind(old_fact_id)
            .bind(new_fact_id)
            .fetch_one(pool)
            .await?;
    Ok(decision == Some(Decision::Restored))
}
