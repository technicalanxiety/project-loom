//! Knowledge consolidation and active forgetting pipeline.
//!
//! This module orchestrates the consolidation pipeline: identifying fact clusters,
//! synthesizing knowledge summaries, and pruning stale derived artifacts.
//! Runs on a scheduled basis (configurable per namespace) during off-peak hours.

use pgvector::Vector;
use sqlx::PgPool;
use std::collections::HashSet;
use std::time::Instant;
use uuid::Uuid;

use crate::db::{consolidation, entities, procedures};
use crate::llm::client::LlmClient;
use crate::types::summary::{ConsolidationResult, CoverageItem, SynthesisResponse};

/// Errors that can occur during consolidation.
#[derive(Debug, thiserror::Error)]
pub enum ConsolidationError {
    /// Database error.
    #[error("database error: {0}")]
    Database(String),
    /// LLM error.
    #[error("LLM error: {0}")]
    Llm(String),
    /// JSON parsing error.
    #[error("JSON parse error: {0}")]
    JsonParse(#[from] serde_json::Error),
    /// Hallucination detected in synthesis.
    #[error("summary references non-existent fact: {0}")]
    HallucinatedFactReference(Uuid),
    /// Synthesis left cluster facts uncited. The summary would still suppress
    /// them at recall (it stores the whole cluster as `source_facts`), so they
    /// would vanish from packages without the summary saying anything about them.
    #[error("summary leaves {count} cluster fact(s) uncited, first: {first}")]
    UncitedClusterFacts { count: usize, first: Uuid },
}

/// A cluster of facts about a single entity ready for consolidation.
struct FactCluster {
    entity_id: Uuid,
    entity_name: String,
    entity_type: String,
    namespace: String,
    fact_ids: Vec<Uuid>,
    facts: Vec<FactWithText>,
}

/// A fact record with its full text (subject, predicate, object).
struct FactWithText {
    id: Uuid,
    subject_name: String,
    predicate: String,
    object_name: String,
    evidence_status: String,
}

// ---------------------------------------------------------------------------
// Consolidation Phase
// ---------------------------------------------------------------------------

/// Run the consolidation phase: identify clusters and synthesize summaries.
///
/// Called at the start of a consolidation cycle. Identifies entities with
/// 5+ stable facts, synthesizes summaries via LLM, and stores results.
pub async fn run_consolidation_phase(
    pool: &PgPool,
    llm: &LlmClient,
    namespace: &str,
    min_cluster_size: i32,
) -> Result<consolidation::NewConsolidationLog, ConsolidationError> {
    let start = Instant::now();

    // Get namespace configuration
    let config = get_namespace_config(pool, namespace)
        .await
        .map_err(|e| ConsolidationError::Database(e.to_string()))?;

    // Identify fact clusters
    let clusters = identify_clusters(pool, namespace, min_cluster_size as usize)
        .await
        .map_err(|e| ConsolidationError::Database(e.to_string()))?;

    let clusters_found = clusters.len() as i32;
    let mut summaries_created = 0;
    let mut summaries_refreshed = 0;

    // Synthesize summaries for each cluster
    for cluster in clusters {
        match synthesize_cluster(pool, llm, &cluster, &config.synthesis_model).await {
            Ok(ConsolidationResult::Created(_)) => {
                summaries_created += 1;
            }
            Ok(ConsolidationResult::Refreshed(_)) => {
                summaries_refreshed += 1;
            }
            Err(e) => {
                tracing::warn!(
                    cluster_entity_id = %cluster.entity_id,
                    error = %e,
                    "failed to synthesize cluster"
                );
            }
        }
    }

    let duration_ms = start.elapsed().as_millis() as i32;

    Ok(consolidation::NewConsolidationLog {
        namespace: namespace.to_string(),
        run_type: "consolidation".to_string(),
        clusters_found: Some(clusters_found),
        summaries_created: Some(summaries_created),
        summaries_refreshed: Some(summaries_refreshed),
        procedures_pruned: None,
        conflicts_resolved: None,
        summaries_invalidated: None,
        error_detail: None,
        duration_ms: Some(duration_ms),
    })
}

/// Identify entities with fact clusters eligible for consolidation.
///
/// Returns entities with >= min_cluster_size facts that haven't been
/// consolidated in the last 48 hours, ordered by fact count descending.
async fn identify_clusters(
    pool: &PgPool,
    namespace: &str,
    min_cluster_size: usize,
) -> Result<Vec<FactCluster>, sqlx::Error> {
    // Query for entities with enough facts
    let rows = sqlx::query_as::<_, (Uuid, String, String, i64)>(
        r#"
        SELECT e.id, e.name, e.entity_type, COUNT(f.id) as fact_count
        FROM loom_entities e
        JOIN loom_facts f ON f.subject_entity_id = e.id
            AND f.deleted_at IS NULL
            AND f.superseded_by IS NULL
            AND f.created_at < now() - INTERVAL '48 hours'
        WHERE e.namespace = $1 AND e.deleted_at IS NULL
        GROUP BY e.id, e.name, e.entity_type
        HAVING COUNT(f.id) >= $2
        ORDER BY COUNT(f.id) DESC
        LIMIT 20
        "#,
    )
    .bind(namespace)
    .bind(min_cluster_size as i64)
    .fetch_all(pool)
    .await?;

    let mut clusters = Vec::new();

    for (entity_id, entity_name, entity_type, _) in rows {
        // Fetch full fact details for this entity
        let facts = sqlx::query_as::<_, (Uuid, String, String, String, String)>(
            r#"
            SELECT f.id,
                   (SELECT name FROM loom_entities WHERE id = f.subject_id LIMIT 1) as subject_name,
                   f.predicate,
                   (SELECT name FROM loom_entities WHERE id = f.object_id LIMIT 1) as object_name,
                   f.evidence_status
            FROM loom_facts f
            WHERE f.subject_id = $1
              AND f.namespace = $2
              AND f.deleted_at IS NULL
              AND f.superseded_by IS NULL
              AND f.created_at < now() - INTERVAL '48 hours'
            "#,
        )
        .bind(entity_id)
        .bind(namespace)
        .fetch_all(pool)
        .await?;

        let fact_ids: Vec<Uuid> = facts.iter().map(|(id, _, _, _, _)| *id).collect();
        let facts_with_text: Vec<FactWithText> = facts
            .into_iter()
            .map(|(id, subj, pred, obj, status)| FactWithText {
                id,
                subject_name: subj,
                predicate: pred,
                object_name: obj,
                evidence_status: status,
            })
            .collect();

        clusters.push(FactCluster {
            entity_id,
            entity_name,
            entity_type,
            namespace: namespace.to_string(),
            fact_ids,
            facts: facts_with_text,
        });
    }

    Ok(clusters)
}

/// Synthesize or refresh a knowledge summary for a fact cluster.
///
/// Calls Ollama to consolidate facts, validates coverage, and upserts
/// the summary record. Returns whether a new summary was created or an
/// existing one was refreshed.
async fn synthesize_cluster(
    pool: &PgPool,
    llm: &LlmClient,
    cluster: &FactCluster,
    model: &str,
) -> Result<ConsolidationResult, ConsolidationError> {
    // Format facts for prompt
    let fact_list = cluster
        .facts
        .iter()
        .map(|f| {
            format!(
                "- [{}] {} {} {} (evidence: {})",
                f.id, f.subject_name, f.predicate, f.object_name, f.evidence_status
            )
        })
        .collect::<Vec<_>>()
        .join("\n");

    // Load and format consolidation prompt
    let system_prompt = include_str!("../../prompts/consolidation.txt");
    let user_prompt = format_consolidation_prompt(
        &cluster.entity_name,
        &cluster.entity_type,
        &cluster.namespace,
        &fact_list,
    );

    // Call LLM
    let response = llm
        .call_llm(model, system_prompt, &user_prompt)
        .await
        .map_err(|e| ConsolidationError::Llm(e.to_string()))?;

    let synthesis: SynthesisResponse = serde_json::from_value(response)?;

    validate_coverage(&synthesis.coverage, &cluster.fact_ids)?;

    // All summaries start as "extracted" regardless of sole-source flagging.
    let evidence_status = "extracted";

    let contains_sole_source = cluster
        .facts
        .iter()
        .any(|f| f.evidence_status == "sole_source_flagged");

    // Clone summary text before moving into NewSummary
    let summary_text = synthesis.summary_text.clone();

    // Upsert summary
    let summary = entities::insert_summary(
        pool,
        &entities::NewSummary {
            namespace: cluster.namespace.clone(),
            subject_entity_id: cluster.entity_id,
            summary_text: synthesis.summary_text,
            source_facts: cluster.fact_ids.clone(),
            evidence_status: evidence_status.to_string(),
            contains_sole_source,
            synthesis_model: model.to_string(),
            synthesis_prompt_ver: "consolidation_v1".to_string(),
        },
    )
    .await
    .map_err(|e| ConsolidationError::Database(e.to_string()))?;

    // Embed and store state
    let embedding_vec = llm
        .call_embeddings(model, &summary_text)
        .await
        .map_err(|e| ConsolidationError::Llm(e.to_string()))?;
    let embedding = Vector::from(embedding_vec);

    let token_count = estimate_tokens(&summary_text);

    entities::update_summary_state(pool, summary.id, Some(&embedding), token_count, 0, None)
        .await
        .map_err(|e| ConsolidationError::Database(e.to_string()))?;

    Ok(ConsolidationResult::Created(summary.id))
}

// ---------------------------------------------------------------------------
// Pruning Phase
// ---------------------------------------------------------------------------

/// Run the pruning phase: delete stale procedures, auto-resolve conflicts, clean summaries.
///
/// The three steps are independent: a failure in one is recorded in
/// `error_detail` and the others still run. The returned log is always
/// written, so a partial failure is visible as a `'failed'` run with the
/// counts that did succeed.
pub async fn run_pruning_phase(
    pool: &PgPool,
    namespace: &str,
    procedure_ttl_days: i32,
    conflict_ttl_days: i32,
    summary_ttl_days: i32,
) -> consolidation::NewConsolidationLog {
    let start = Instant::now();
    let mut errors: Vec<String> = Vec::new();

    let procedures_pruned =
        match procedures::delete_stale_procedures(pool, namespace, procedure_ttl_days).await {
            Ok(n) => Some(n as i32),
            Err(e) => {
                tracing::warn!(
                    namespace = %namespace,
                    error = %e,
                    "pruning: stale procedure deletion failed"
                );
                errors.push(format!("procedures: {e}"));
                None
            }
        };

    let conflicts_resolved =
        match auto_resolve_stale_conflicts(pool, namespace, conflict_ttl_days).await {
            Ok(n) => Some(n),
            Err(e) => {
                tracing::warn!(
                    namespace = %namespace,
                    error = %e,
                    "pruning: conflict auto-resolve failed"
                );
                errors.push(format!("conflicts: {e}"));
                None
            }
        };

    let summaries_invalidated =
        match delete_long_invalidated_summaries(pool, namespace, summary_ttl_days).await {
            Ok(n) => Some(n),
            Err(e) => {
                tracing::warn!(
                    namespace = %namespace,
                    error = %e,
                    "pruning: invalidated summary cleanup failed"
                );
                errors.push(format!("summaries: {e}"));
                None
            }
        };

    consolidation::NewConsolidationLog {
        namespace: namespace.to_string(),
        run_type: "pruning".to_string(),
        clusters_found: None,
        summaries_created: None,
        summaries_refreshed: None,
        procedures_pruned,
        conflicts_resolved,
        summaries_invalidated,
        error_detail: (!errors.is_empty()).then(|| errors.join("; ")),
        duration_ms: Some(start.elapsed().as_millis() as i32),
    }
}

async fn auto_resolve_stale_conflicts(
    pool: &PgPool,
    namespace: &str,
    ttl_days: i32,
) -> Result<i32, entities::EntityError> {
    let conflicts = entities::query_unresolved_conflicts_due(pool, namespace, ttl_days).await?;
    let mut resolved = 0;
    for conflict in conflicts {
        entities::auto_resolve_conflict(pool, conflict.id).await?;
        resolved += 1;
    }
    Ok(resolved)
}

async fn delete_long_invalidated_summaries(
    pool: &PgPool,
    namespace: &str,
    ttl_days: i32,
) -> Result<i32, sqlx::Error> {
    let result = sqlx::query(
        r#"
        UPDATE loom_summaries
        SET deleted_at = now()
        WHERE namespace = $1
          AND invalidated_at IS NOT NULL
          AND invalidated_at < now() - (INTERVAL '1 day' * $2)
          AND deleted_at IS NULL
        "#,
    )
    .bind(namespace)
    .bind(ttl_days as i64)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() as i32)
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Configuration for a namespace's consolidation behavior.
struct NamespaceConsolidationConfig {
    synthesis_model: String,
}

/// Get consolidation configuration for a namespace.
///
/// `min_cluster_size` is not read here — callers (e.g.
/// `scheduler::run_consolidation_cycle`) already fetch the per-namespace
/// `consolidation_min_cluster` value and pass it directly into
/// [`run_consolidation_phase`].
async fn get_namespace_config(
    pool: &PgPool,
    namespace: &str,
) -> Result<NamespaceConsolidationConfig, sqlx::Error> {
    let (hot_budget,): (Option<i32>,) =
        sqlx::query_as("SELECT hot_tier_budget FROM loom_namespace_config WHERE namespace = $1")
            .bind(namespace)
            .fetch_one(pool)
            .await?;

    // Determine synthesis model based on tier budget (simple heuristic)
    let synthesis_model = if hot_budget.unwrap_or(0) > 1000 {
        "qwen2.5:32b".to_string()
    } else {
        "qwen2.5:14b".to_string()
    };

    Ok(NamespaceConsolidationConfig { synthesis_model })
}

/// Format the consolidation prompt with cluster details.
fn format_consolidation_prompt(
    entity_name: &str,
    entity_type: &str,
    namespace: &str,
    fact_list: &str,
) -> String {
    let template = include_str!("../../prompts/consolidation.txt");

    template
        .replace("{{ENTITY_NAME}}", entity_name)
        .replace("{{ENTITY_TYPE}}", entity_type)
        .replace("{{NAMESPACE}}", namespace)
        .replace("{{FACT_LIST}}", fact_list)
}

/// Check that the coverage map cites only cluster facts, and cites all of them.
///
/// This checks citations, not the summary text: the model writes both, so a
/// passing map does not prove the paragraph is faithful to its facts.
fn validate_coverage(
    coverage: &[CoverageItem],
    cluster_fact_ids: &[Uuid],
) -> Result<(), ConsolidationError> {
    let cited: HashSet<Uuid> = coverage
        .iter()
        .flat_map(|item| item.source_fact_ids.iter().copied())
        .collect();

    if let Some(stray) = cited.iter().find(|id| !cluster_fact_ids.contains(id)) {
        return Err(ConsolidationError::HallucinatedFactReference(*stray));
    }

    let uncited: Vec<Uuid> = cluster_fact_ids
        .iter()
        .copied()
        .filter(|id| !cited.contains(id))
        .collect();
    if let Some(&first) = uncited.first() {
        return Err(ConsolidationError::UncitedClusterFacts {
            count: uncited.len(),
            first,
        });
    }

    Ok(())
}

/// Estimate token count for text (simple heuristic: ~4 chars per token).
fn estimate_tokens(text: &str) -> i32 {
    (text.len() / 4) as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(ids: &[Uuid]) -> CoverageItem {
        CoverageItem {
            claim: "claim".to_string(),
            source_fact_ids: ids.to_vec(),
        }
    }

    #[test]
    fn full_coverage_passes() {
        let (a, b, c) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let coverage = [item(&[a, b]), item(&[b, c])];
        assert!(validate_coverage(&coverage, &[a, b, c]).is_ok());
    }

    #[test]
    fn stray_citation_is_rejected() {
        let (a, stray) = (Uuid::new_v4(), Uuid::new_v4());
        let err = validate_coverage(&[item(&[a, stray])], &[a]).unwrap_err();
        assert!(matches!(err, ConsolidationError::HallucinatedFactReference(id) if id == stray));
    }

    #[test]
    fn uncited_cluster_fact_is_rejected() {
        let (a, b, c) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let err = validate_coverage(&[item(&[a])], &[a, b, c]).unwrap_err();
        assert!(matches!(
            err,
            ConsolidationError::UncitedClusterFacts { count: 2, first } if first == b
        ));
    }

    #[test]
    fn empty_coverage_is_rejected() {
        let a = Uuid::new_v4();
        let err = validate_coverage(&[], &[a]).unwrap_err();
        assert!(matches!(
            err,
            ConsolidationError::UncitedClusterFacts { count: 1, .. }
        ));
    }
}
