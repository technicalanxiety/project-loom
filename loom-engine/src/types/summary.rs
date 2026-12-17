//! Knowledge summary types for consolidation pipeline.
//!
//! Summaries are derived abstractions synthesized from clusters of facts.
//! They sit between facts and procedures in the authority hierarchy and
//! participate in ranking and retrieval like all memory artifacts.

use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// A knowledge summary record matching the `loom_summaries` table schema.
///
/// Summaries are produced by the consolidation pipeline when it identifies
/// clusters of related facts about the same entity. They represent compressed,
/// generalized knowledge that is traceable back to source facts.
#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct KnowledgeSummary {
    /// Unique summary identifier.
    pub id: Uuid,
    /// Namespace isolation boundary.
    pub namespace: String,
    /// The entity this summary describes.
    pub subject_entity_id: Uuid,
    /// The consolidated summary text (single paragraph).
    pub summary_text: String,
    /// UUIDs of facts this summary was synthesized from.
    pub source_facts: Vec<Uuid>,
    /// Denormalized count of source facts for query optimization.
    pub fact_count: i32,
    /// Reliability classification: 'extracted' or 'confirmed'.
    pub evidence_status: String,
    /// Whether any source fact has evidence_status='sole_source_flagged'.
    pub contains_sole_source: bool,
    /// Model used to synthesize this summary (the configured extraction model).
    pub synthesis_model: String,
    /// Version of the consolidation prompt (e.g., 'consolidation_v1').
    pub synthesis_prompt_ver: String,
    /// Tier placement: 'hot' or 'warm'.
    pub tier: String,
    /// Salience score for ranking.
    pub salience_score: f64,
    /// When this summary was created.
    pub created_at: DateTime<Utc>,
    /// When this summary was last re-synthesized.
    pub refreshed_at: DateTime<Utc>,
    /// Set when a source fact is superseded; summary is stale until re-consolidated.
    pub invalidated_at: Option<DateTime<Utc>>,
    /// Soft-delete timestamp.
    pub deleted_at: Option<DateTime<Utc>>,
}

/// Summary serving state matching the `loom_summary_state` table schema.
///
/// Derived and recomputable. Tracks embedding, token budget, and access
/// patterns for retrieval ranking, same pattern as FactState.
#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct SummaryState {
    /// References `loom_summaries.id`.
    pub summary_id: Uuid,
    /// 768-dimension embedding from nomic-embed-text.
    #[serde(skip)]
    pub embedding: Option<pgvector::Vector>,
    /// Estimated token count for budget accounting.
    pub token_count: Option<i32>,
    /// Number of times this summary was accessed in compilations.
    pub access_count: Option<i32>,
    /// Last time this summary was accessed.
    pub last_accessed: Option<DateTime<Utc>>,
    /// Last state update timestamp.
    pub updated_at: DateTime<Utc>,
}

// The synthesis response from the consolidation LLM call, sent to the model
// as a JSON Schema (ADR-011). Doc comments on these types become schema
// descriptions the model reads; keep rationale in `//` comments. Field order
// must match the example in prompts/consolidation.txt.
//
// Facts are cited by the short labels the prompt assigns (F1, F2, ...), not
// UUIDs: copying 36-character UUIDs is error-prone, and one mistyped
// character fails the coverage guard twice. The consolidator maps labels
// back to fact UUIDs.

/// A consolidated summary of the listed facts, with the facts each claim cites.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SynthesisResponse {
    /// One coherent paragraph summarizing every listed fact.
    pub summary_text: String,
    /// Each claim in the summary with the labels of the facts it rests on.
    pub coverage: Vec<CoverageItem>,
    /// Contradictions among the listed facts; empty if there are none.
    pub conflicts_detected: Vec<ConflictItem>,
}

/// One claim in the summary.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct CoverageItem {
    /// Short description of the claim.
    pub claim: String,
    /// Labels of the facts supporting the claim, such as "F1".
    pub source_fact_ids: Vec<String>,
}

/// A contradiction between listed facts.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ConflictItem {
    /// What conflicts, such as "F2 says X, F5 says Y".
    pub description: String,
    /// Labels of the conflicting facts.
    pub fact_ids: Vec<String>,
}

/// Result of a consolidation operation on a single cluster.
pub enum ConsolidationResult {
    /// A new summary was created for this entity.
    Created(Uuid),
    /// An existing summary was refreshed with new source facts.
    Refreshed(Uuid),
}
