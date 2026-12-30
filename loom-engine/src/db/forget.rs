//! Forgetting on request: purge an episode or delete a fact, and cascade to
//! the knowledge derived from it.
//!
//! Episodes keep a tombstone row (id, timestamps, `deletion_reason`) for
//! audit, but every column that can carry the original words is cleared:
//! `content`, `embedding`, `metadata`, `participants`, `tags`,
//! `processing_last_error`, and `rejected_facts` in `extraction_metrics`.
//! See ADR-012.
//!
//! Hot-tier snapshots drop the forgotten items, and audit entries whose
//! package surfaced them (hot or warm tier) lose their `query_text`. A forgotten fact that had
//! replaced an older value hands its slot back: the older fact becomes
//! current again, so forgetting "X owned_by Bob" restores "X owned_by Alice".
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
    /// Older facts made current again because the fact that superseded
    /// them was forgotten.
    pub facts_restored: u64,
    /// Summaries invalidated because they cite a deleted fact.
    pub summaries_invalidated: u64,
    /// Procedures soft-deleted because their only source was forgotten.
    pub procedures_deleted: u64,
    /// Verbatim passages of the forgotten episode, deleted outright.
    pub passages_deleted: u64,
    /// Entities soft-deleted because nothing references them any more.
    pub entities_deleted: u64,
    /// Hot-tier snapshots that had forgotten items removed.
    pub snapshots_scrubbed: u64,
    /// Audit entries whose query text was cleared because their package
    /// surfaced something forgotten.
    pub audit_queries_cleared: u64,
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
             processing_last_error = NULL,
             extraction_metrics = extraction_metrics - 'rejected_facts'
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

    let deleted_passages: Vec<Uuid> =
        sqlx::query_scalar("DELETE FROM loom_episode_passages WHERE episode_id = $1 RETURNING id")
            .bind(episode_id)
            .fetch_all(&mut *tx)
            .await?;
    report.passages_deleted = deleted_passages.len() as u64;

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

    report.facts_restored = restore_predecessors(&mut tx, namespace, &deleted_facts).await?;
    report.summaries_invalidated = invalidate_summaries(&mut tx, namespace, &deleted_facts).await?;

    let deleted_procedures: Vec<Uuid> = sqlx::query_scalar(
        "UPDATE loom_procedures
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
    report.procedures_deleted = deleted_procedures.len() as u64;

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

    let deleted_entities: Vec<Uuid> = sqlx::query_scalar(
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
           )
         RETURNING e.id",
    )
    .bind(&touched_entities)
    .bind(episode_id)
    .fetch_all(&mut *tx)
    .await?;
    report.entities_deleted = deleted_entities.len() as u64;

    let forgotten = Forgotten {
        episodes: &[episode_id],
        passages: &deleted_passages,
        facts: &deleted_facts,
        procedures: &deleted_procedures,
        entities: &deleted_entities,
    };
    report.snapshots_scrubbed = scrub_snapshots(&mut tx, namespace, &forgotten).await?;
    report.audit_queries_cleared = clear_audit_queries(&mut tx, namespace, &forgotten).await?;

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

    let forgotten = Forgotten {
        facts: &deleted,
        ..Default::default()
    };
    let report = ForgetReport {
        facts_deleted: 1,
        facts_restored: restore_predecessors(&mut tx, namespace, &deleted).await?,
        summaries_invalidated: invalidate_summaries(&mut tx, namespace, &deleted).await?,
        snapshots_scrubbed: scrub_snapshots(&mut tx, namespace, &forgotten).await?,
        audit_queries_cleared: clear_audit_queries(&mut tx, namespace, &forgotten).await?,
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

/// Hand a forgotten fact's slot back to the facts it superseded.
///
/// A predecessor of a forgotten fact that was itself superseded is re-pointed
/// at that fact's successor; a predecessor of a forgotten *current* fact
/// becomes current again. Repeats so a chain forgotten in one go (Alice →
/// Bob → Carol, Bob and Carol from the same episode) unwinds back to Alice.
/// A predecessor whose exact triple is already current again stays retired;
/// restoring it would duplicate that fact.
async fn restore_predecessors(
    tx: &mut Transaction<'_, Postgres>,
    namespace: &str,
    fact_ids: &[Uuid],
) -> Result<u64, sqlx::Error> {
    if fact_ids.is_empty() {
        return Ok(0);
    }
    let mut restored = 0u64;
    loop {
        let rows: Vec<bool> = sqlx::query_scalar(
            "UPDATE loom_facts AS old
             SET superseded_by = gone.superseded_by,
                 valid_until = CASE WHEN gone.superseded_by IS NULL THEN NULL
                                    ELSE old.valid_until END,
                 evidence_status = CASE WHEN gone.superseded_by IS NULL THEN 'extracted'
                                        ELSE old.evidence_status END
             FROM loom_facts AS gone
             WHERE gone.id = ANY($2)
               AND old.superseded_by = gone.id
               AND old.namespace = $1
               AND old.deleted_at IS NULL
               AND (gone.superseded_by IS NOT NULL OR NOT EXISTS (
                 SELECT 1 FROM loom_facts cur
                 WHERE cur.namespace = old.namespace
                   AND cur.subject_id = old.subject_id
                   AND cur.predicate = old.predicate
                   AND cur.object_id = old.object_id
                   AND cur.deleted_at IS NULL
                   AND cur.valid_until IS NULL
               ))
             RETURNING gone.superseded_by IS NULL",
        )
        .bind(namespace)
        .bind(fact_ids)
        .fetch_all(&mut **tx)
        .await?;
        if rows.is_empty() {
            return Ok(restored);
        }
        restored += rows.iter().filter(|r| **r).count() as u64;
    }
}

/// Ids of everything one forget request removed.
#[derive(Default)]
struct Forgotten<'a> {
    episodes: &'a [Uuid],
    passages: &'a [Uuid],
    facts: &'a [Uuid],
    procedures: &'a [Uuid],
    entities: &'a [Uuid],
}

impl Forgotten<'_> {
    fn all(&self) -> Vec<Uuid> {
        [
            self.episodes,
            self.passages,
            self.facts,
            self.procedures,
            self.entities,
        ]
        .concat()
    }
}

/// Remove forgotten items from hot-tier snapshot history.
///
/// Snapshot arrays hold objects keyed by `id`; facts are also dropped when
/// either endpoint entity was forgotten.
async fn scrub_snapshots(
    tx: &mut Transaction<'_, Postgres>,
    namespace: &str,
    forgotten: &Forgotten<'_>,
) -> Result<u64, sqlx::Error> {
    if forgotten.facts.is_empty()
        && forgotten.procedures.is_empty()
        && forgotten.entities.is_empty()
    {
        return Ok(0);
    }
    Ok(sqlx::query(
        "WITH keep AS (
           SELECT s.id,
             (SELECT COALESCE(jsonb_agg(x), '[]'::jsonb) FROM jsonb_array_elements(COALESCE(s.hot_entities, '[]')) x
              WHERE (x->>'id')::uuid <> ALL($4)) AS entities,
             (SELECT COALESCE(jsonb_agg(x), '[]'::jsonb) FROM jsonb_array_elements(COALESCE(s.hot_facts, '[]')) x
              WHERE (x->>'id')::uuid <> ALL($2)
                AND (x->>'subject_id')::uuid <> ALL($4)
                AND (x->>'object_id')::uuid <> ALL($4)) AS facts,
             (SELECT COALESCE(jsonb_agg(x), '[]'::jsonb) FROM jsonb_array_elements(COALESCE(s.hot_procedures, '[]')) x
              WHERE (x->>'id')::uuid <> ALL($3)) AS procedures
           FROM loom_snapshots s
           WHERE s.namespace = $1
         )
         UPDATE loom_snapshots s
         SET hot_entities = keep.entities,
             hot_facts = keep.facts,
             hot_procedures = keep.procedures
         FROM keep
         WHERE s.id = keep.id
           AND (keep.entities IS DISTINCT FROM COALESCE(s.hot_entities, '[]')
             OR keep.facts IS DISTINCT FROM COALESCE(s.hot_facts, '[]')
             OR keep.procedures IS DISTINCT FROM COALESCE(s.hot_procedures, '[]'))",
    )
    .bind(namespace)
    .bind(forgotten.facts)
    .bind(forgotten.procedures)
    .bind(forgotten.entities)
    .execute(&mut **tx)
    .await?
    .rows_affected())
}

/// Clear the query text of audit entries whose package surfaced anything
/// forgotten, from the hot or warm tier. The query is the only free text
/// the audit log keeps; item references are bare ids and stay for the
/// trace. A query that mentioned the forgotten words without retrieving
/// them cannot be found this way, nor can a hot item surfaced before
/// migration 023 started recording `hot_items`.
async fn clear_audit_queries(
    tx: &mut Transaction<'_, Postgres>,
    namespace: &str,
    forgotten: &Forgotten<'_>,
) -> Result<u64, sqlx::Error> {
    let ids = forgotten.all();
    if ids.is_empty() {
        return Ok(0);
    }
    Ok(sqlx::query(
        "UPDATE loom_audit_log a
         SET query_text = NULL
         WHERE a.namespace = $1
           AND a.query_text IS NOT NULL
           AND EXISTS (
             SELECT 1 FROM jsonb_array_elements(
               COALESCE(a.selected_items, '[]') || COALESCE(a.hot_items, '[]')
             ) x
             WHERE (x->>'id')::uuid = ANY($2)
           )",
    )
    .bind(namespace)
    .bind(&ids)
    .execute(&mut **tx)
    .await?
    .rows_affected())
}
