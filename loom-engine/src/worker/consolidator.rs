//! Knowledge consolidation and active forgetting pipeline.
//!
//! This module orchestrates the consolidation pipeline: identifying fact clusters,
//! synthesizing knowledge summaries, and pruning stale derived artifacts.
//! Runs on a scheduled basis (configurable per namespace) during off-peak hours.

use pgvector::Vector;
use schemars::schema_for;
use sqlx::PgPool;
use std::collections::BTreeSet;
use std::time::Instant;
use uuid::Uuid;

use crate::config::LlmConfig;
use crate::db::{consolidation, entities, procedures};
use crate::llm::client::{LlmClient, Thinking};
use crate::llm::embeddings::{generate_embedding, EmbeddingRole};
use crate::llm::extraction::sanitize_schema_for_ollama;
use crate::types::summary::{ConsolidationResult, CoverageItem, SynthesisResponse};

const CONSOLIDATION_PROMPT: &str = include_str!("../../prompts/consolidation.txt");

/// Recorded on each summary; bump when the prompt or its output contract changes.
const CONSOLIDATION_PROMPT_VERSION: &str = "consolidation_v2";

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
    /// Synthesis cited a fact label that is not in the cluster.
    #[error("summary cites unknown fact label: {0}")]
    HallucinatedFactReference(String),
    /// Synthesis cited no cluster fact, so there is nothing to store it against.
    #[error("summary cites no cluster facts")]
    NoCitedFacts,
}

/// A cluster of facts about a single entity ready for consolidation.
pub struct FactCluster {
    pub entity_id: Uuid,
    entity_name: String,
    entity_type: String,
    namespace: String,
    pub fact_ids: Vec<Uuid>,
    facts: Vec<FactWithText>,
}

/// A fact record with its full text (subject, predicate, object). Its UUID is
/// the entry at the same index in [`FactCluster::fact_ids`].
struct FactWithText {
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
/// Synthesis uses the configured extraction model: one model, one set of
/// prompts to tune, and it is the one validated on this host. Summaries are
/// embedded with the configured embedding model, like every other artifact.
///
/// Clusters that fail synthesis are counted in `error_detail` with the first
/// failure's reason, which marks the run `'failed'` in the log.
pub async fn run_consolidation_phase(
    pool: &PgPool,
    llm: &LlmClient,
    config: &LlmConfig,
    namespace: &str,
    min_cluster_size: i32,
) -> Result<consolidation::NewConsolidationLog, ConsolidationError> {
    let start = Instant::now();

    // Identify fact clusters
    let clusters = identify_clusters(pool, namespace, min_cluster_size as usize)
        .await
        .map_err(|e| ConsolidationError::Database(e.to_string()))?;

    let clusters_found = clusters.len() as i32;
    let mut summaries_created = 0;
    let mut summaries_refreshed = 0;
    let mut failures = 0;
    let mut first_failure: Option<String> = None;

    for cluster in clusters {
        // Stamped before the attempt, so an entity that keeps failing moves
        // behind the rest of the queue instead of taking a slot every night.
        entities::mark_consolidation_attempt(pool, cluster.entity_id)
            .await
            .map_err(|e| ConsolidationError::Database(e.to_string()))?;

        match synthesize_cluster(pool, llm, config, &cluster).await {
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
                failures += 1;
                first_failure.get_or_insert_with(|| {
                    format!("{} ({}): {e}", cluster.entity_name, cluster.entity_id)
                });
            }
        }
    }

    let duration_ms = start.elapsed().as_millis() as i32;
    let error_detail = first_failure
        .map(|first| format!("{failures} of {clusters_found} clusters failed; first: {first}"));

    Ok(consolidation::NewConsolidationLog {
        namespace: namespace.to_string(),
        run_type: "consolidation".to_string(),
        clusters_found: Some(clusters_found),
        summaries_created: Some(summaries_created),
        summaries_refreshed: Some(summaries_refreshed),
        procedures_pruned: None,
        conflicts_resolved: None,
        summaries_invalidated: None,
        error_detail,
        duration_ms: Some(duration_ms),
    })
}

/// Identify entities with fact clusters eligible for consolidation.
///
/// Returns entities with >= min_cluster_size facts older than 48 hours whose
/// eligible facts were not all in the cluster of one active summary, at most
/// 20 per run. A summarized entity drops out until it gains a fact or
/// its summary is invalidated, so the cap rotates through every entity instead
/// of re-synthesizing the same 20 each night. Never-attempted entities come
/// first, then the least recently attempted, so failures go to the back.
pub async fn identify_clusters(
    pool: &PgPool,
    namespace: &str,
    min_cluster_size: usize,
) -> Result<Vec<FactCluster>, sqlx::Error> {
    // Query for entities with enough facts
    let rows = sqlx::query_as::<_, (Uuid, String, String, i64)>(
        r#"
        SELECT e.id, e.name, e.entity_type, COUNT(f.id) as fact_count
        FROM loom_entities e
        JOIN loom_facts f ON f.subject_id = e.id
            AND f.deleted_at IS NULL
            AND f.superseded_by IS NULL
            AND f.created_at < now() - INTERVAL '48 hours'
        WHERE e.namespace = $1 AND e.deleted_at IS NULL
        GROUP BY e.id, e.name, e.entity_type, e.consolidation_attempted_at
        HAVING COUNT(f.id) >= $2
           AND NOT EXISTS (
               SELECT 1 FROM loom_summaries s
               WHERE s.subject_entity_id = e.id
                 AND s.deleted_at IS NULL
                 AND s.invalidated_at IS NULL
                 AND s.cluster_facts @> array_agg(f.id)
           )
        ORDER BY e.consolidation_attempted_at ASC NULLS FIRST, COUNT(f.id) DESC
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
            .map(|(_, subj, pred, obj, status)| FactWithText {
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
/// Asks the extraction model for a schema-constrained summary, checks its
/// coverage, embeds it, then replaces the entity's active summary. Every LLM
/// call happens before any write, so a failed synthesis or embedding leaves
/// the entity's stored state untouched and eligible for the next run.
async fn synthesize_cluster(
    pool: &PgPool,
    llm: &LlmClient,
    config: &LlmConfig,
    cluster: &FactCluster,
) -> Result<ConsolidationResult, ConsolidationError> {
    let model = &config.extraction_model;
    let user_prompt = format_cluster_prompt(cluster);

    let mut schema = serde_json::to_value(schema_for!(SynthesisResponse))?;
    sanitize_schema_for_ollama(&mut schema);

    let response = llm
        .call_llm_with_schema(
            model,
            CONSOLIDATION_PROMPT,
            &user_prompt,
            "consolidation",
            &schema,
            Thinking::Off,
        )
        .await
        .map_err(|e| ConsolidationError::Llm(e.to_string()))?;

    let synthesis: SynthesisResponse = serde_json::from_value(response)?;

    // Only cited facts become the summary's sources: recall suppresses a
    // summary's sources, and an uncited fact must stay visible on its own.
    let source_facts: Vec<Uuid> = validate_coverage(&synthesis.coverage, cluster.fact_ids.len())?
        .into_iter()
        .map(|i| cluster.fact_ids[i])
        .collect();
    let uncited = cluster.fact_ids.len() - source_facts.len();
    if uncited > 0 {
        tracing::info!(
            entity_id = %cluster.entity_id,
            cited = source_facts.len(),
            uncited,
            "summary leaves cluster facts uncited; they stay out of its sources"
        );
    }

    let embedding = generate_embedding(
        llm,
        config,
        EmbeddingRole::Document,
        &synthesis.summary_text,
    )
    .await
    .map_err(|e| ConsolidationError::Llm(e.to_string()))?;

    let contains_sole_source = cluster
        .facts
        .iter()
        .any(|f| f.evidence_status == "sole_source_flagged");
    let token_count = estimate_tokens(&synthesis.summary_text);

    // Retire the entity's previous summary before storing its replacement.
    // In this order, a failed insert leaves the entity with no active summary,
    // so the next run picks it up again rather than seeing it as covered.
    let replaced = entities::invalidate_entity_summaries(pool, cluster.entity_id)
        .await
        .map_err(|e| ConsolidationError::Database(e.to_string()))?;

    let summary = entities::insert_summary(
        pool,
        &entities::NewSummary {
            namespace: cluster.namespace.clone(),
            subject_entity_id: cluster.entity_id,
            summary_text: synthesis.summary_text,
            source_facts,
            cluster_facts: cluster.fact_ids.clone(),
            // All summaries start as "extracted" regardless of sole-source flagging.
            evidence_status: "extracted".to_string(),
            contains_sole_source,
            synthesis_model: model.clone(),
            synthesis_prompt_ver: CONSOLIDATION_PROMPT_VERSION.to_string(),
        },
    )
    .await
    .map_err(|e| ConsolidationError::Database(e.to_string()))?;

    entities::update_summary_state(
        pool,
        summary.id,
        Some(&Vector::from(embedding)),
        token_count,
        0,
        None,
    )
    .await
    .map_err(|e| ConsolidationError::Database(e.to_string()))?;

    if replaced > 0 {
        Ok(ConsolidationResult::Refreshed(summary.id))
    } else {
        Ok(ConsolidationResult::Created(summary.id))
    }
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

/// The label the prompt gives the fact at `index` in the cluster: F1, F2, ...
fn fact_label(index: usize) -> String {
    format!("F{}", index + 1)
}

/// Index into the cluster's facts for a label the model cited.
///
/// Tolerates surrounding whitespace and a lowercase "f"; anything else is
/// treated as a citation of a fact outside the cluster.
fn label_index(label: &str, fact_count: usize) -> Option<usize> {
    let n: usize = label.trim().strip_prefix(['F', 'f'])?.parse().ok()?;
    (1..=fact_count).contains(&n).then(|| n - 1)
}

/// The user message for synthesizing one cluster: the entity and its facts,
/// each under the short label the model cites it by.
fn format_cluster_prompt(cluster: &FactCluster) -> String {
    let facts = cluster
        .facts
        .iter()
        .enumerate()
        .map(|(i, f)| {
            format!(
                "{}: {} {} {} (evidence: {})",
                fact_label(i),
                f.subject_name,
                f.predicate,
                f.object_name,
                f.evidence_status
            )
        })
        .collect::<Vec<_>>()
        .join("\n");

    format!(
        "Entity: {} (type: {})\nNamespace: {}\n\nFacts:\n{facts}",
        cluster.entity_name, cluster.entity_type, cluster.namespace
    )
}

/// Check that the coverage map cites only cluster facts and at least one of
/// them; return the cited fact indices in cluster order.
///
/// This checks citations, not the summary text: the model writes both, so a
/// passing map does not prove the paragraph is faithful to its facts.
fn validate_coverage(
    coverage: &[CoverageItem],
    fact_count: usize,
) -> Result<Vec<usize>, ConsolidationError> {
    let mut cited = BTreeSet::new();
    for label in coverage.iter().flat_map(|item| &item.source_fact_ids) {
        let index = label_index(label, fact_count)
            .ok_or_else(|| ConsolidationError::HallucinatedFactReference(label.clone()))?;
        cited.insert(index);
    }

    if cited.is_empty() {
        return Err(ConsolidationError::NoCitedFacts);
    }
    Ok(cited.into_iter().collect())
}

/// Estimate token count for text (simple heuristic: ~4 chars per token).
fn estimate_tokens(text: &str) -> i32 {
    (text.len() / 4) as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(labels: &[&str]) -> CoverageItem {
        CoverageItem {
            claim: "claim".to_string(),
            source_fact_ids: labels.iter().map(|l| l.to_string()).collect(),
        }
    }

    #[test]
    fn full_coverage_passes() {
        let coverage = [item(&["F1", "F2"]), item(&["F2", "F3"])];
        assert!(validate_coverage(&coverage, 3).is_ok());
    }

    #[test]
    fn label_whitespace_and_case_are_tolerated() {
        assert!(validate_coverage(&[item(&[" f1", "F2 "])], 2).is_ok());
    }

    #[test]
    fn label_outside_the_cluster_is_rejected() {
        for stray in [
            "F3",
            "F0",
            "3",
            "Fx",
            "550e8400-e29b-41d4-a716-446655440000",
        ] {
            let err = validate_coverage(&[item(&["F1", "F2", stray])], 2).unwrap_err();
            assert!(
                matches!(&err, ConsolidationError::HallucinatedFactReference(l) if l == stray),
                "{stray}: {err}"
            );
        }
    }

    #[test]
    fn partial_coverage_returns_only_cited_facts() {
        let cited = validate_coverage(&[item(&["F3", "F1"]), item(&["F1"])], 4).unwrap();
        assert_eq!(cited, [0, 2]);
    }

    #[test]
    fn empty_coverage_is_rejected() {
        let err = validate_coverage(&[], 1).unwrap_err();
        assert!(matches!(err, ConsolidationError::NoCitedFacts));
    }

    #[test]
    fn prompt_labels_facts_in_cluster_order() {
        let fact = |predicate: &str| FactWithText {
            subject_name: "Loom".to_string(),
            predicate: predicate.to_string(),
            object_name: "Postgres".to_string(),
            evidence_status: "extracted".to_string(),
        };
        let facts = vec![fact("uses"), fact("stores_in")];
        let cluster = FactCluster {
            entity_id: Uuid::new_v4(),
            entity_name: "Loom".to_string(),
            entity_type: "project".to_string(),
            namespace: "ns".to_string(),
            fact_ids: vec![Uuid::new_v4(), Uuid::new_v4()],
            facts,
        };
        let prompt = format_cluster_prompt(&cluster);
        assert!(prompt.contains("F1: Loom uses Postgres (evidence: extracted)"));
        assert!(prompt.contains("F2: Loom stores_in Postgres"));
        assert!(!prompt.contains(&cluster.fact_ids[0].to_string()));
    }

    // The grammar forbids omitted keys, so the schema must list every key the
    // prompt example shows, in the same order (ADR-011).
    #[test]
    fn schema_keys_match_the_prompt_example_in_order() {
        let mut schema = serde_json::to_value(schema_for!(SynthesisResponse)).unwrap();
        sanitize_schema_for_ollama(&mut schema);
        let keys = |v: &serde_json::Value| -> Vec<String> {
            v["properties"]
                .as_object()
                .unwrap()
                .keys()
                .cloned()
                .collect()
        };
        assert_eq!(
            keys(&schema),
            ["summary_text", "coverage", "conflicts_detected"]
        );
        assert_eq!(
            keys(&schema["definitions"]["CoverageItem"]),
            ["claim", "source_fact_ids"]
        );
        assert_eq!(
            keys(&schema["definitions"]["ConflictItem"]),
            ["description", "fact_ids"]
        );

        // The rules above the example also mention "coverage" and
        // "conflicts_detected", so search the example only.
        let example = &CONSOLIDATION_PROMPT[CONSOLIDATION_PROMPT.find("{\n").unwrap()..];
        let order = |keys: &[&str]| -> Vec<usize> {
            keys.iter()
                .map(|k| example.find(&format!("\"{k}\"")).unwrap())
                .collect()
        };
        let positions = order(&[
            "summary_text",
            "coverage",
            "claim",
            "source_fact_ids",
            "conflicts_detected",
            "description",
            "fact_ids",
        ]);
        assert!(positions.windows(2).all(|w| w[0] < w[1]), "{positions:?}");
    }
}
