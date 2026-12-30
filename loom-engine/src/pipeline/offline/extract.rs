//! Entity and fact extraction orchestration for the offline pipeline.
//!
//! Coordinates LLM calls via [`crate::llm::extraction`], deserializes
//! responses into strict Rust types via serde, and validates entity types
//! against the [`EntityType`] enum before returning results.
//!
//! The extractor writes its own predicates; there is no registry (ADR-019).

use std::collections::HashMap;
use std::time::Instant;

use pgvector::Vector;
use sqlx::PgPool;
use uuid::Uuid;

use crate::config::LlmConfig;
use crate::db::definitions::approved_definitions;
use crate::db::episodes as episodes_db;
use crate::db::facts as facts_db;
use crate::db::facts::NewFact;
use crate::llm::client::LlmClient;
use crate::llm::embeddings::{self, EmbeddingError, EmbeddingRole};
use crate::llm::extraction::{self, EntityExtractionResult, ExtractionError, FactExtractionResult};
use crate::llm::owner;
use crate::pipeline::offline::fact_check;
use crate::pipeline::offline::resolve::{self, ResolveError};
use crate::pipeline::offline::state;
use crate::pipeline::offline::supersede;
use crate::telemetry::active::{EpisodeProgress, Stage};
use crate::types::entity::{EntityType, ExtractedEntity, ResolutionResult};
use crate::types::episode::{Episode, ExtractionMetrics, RejectedFact};
use crate::types::fact::ExtractedFact;

// ---------------------------------------------------------------------------
// Full pipeline error
// ---------------------------------------------------------------------------

/// Errors that can occur during the full extraction pipeline.
#[derive(Debug, thiserror::Error)]
pub enum PipelineError {
    /// An error generating an episode or entity embedding.
    #[error("embedding error: {0}")]
    Embedding(#[from] EmbeddingError),

    /// An error from the entity/fact extraction LLM calls.
    #[error("extraction error: {0}")]
    Extraction(#[from] ExtractionError),

    /// An error from the fact extraction pipeline (DB + LLM).
    #[error("fact extraction pipeline error: {0}")]
    FactPipeline(#[from] FactExtractionPipelineError),

    /// An error from entity resolution.
    #[error("entity resolution error: {0}")]
    Resolution(#[from] ResolveError),

    /// An error from derived state computation or episode updates.
    #[error("state error: {0}")]
    State(#[from] state::StateError),

    /// An underlying database error.
    #[error("database error: {0}")]
    Database(String),
}

/// Most facts, or entities, without an embedding to embed in one pipeline
/// run. Bounds the embedding load when a namespace has a large backlog.
pub const EMBED_BATCH: i64 = 200;

/// The text a fact is embedded as: a plain sentence, so it lands near the
/// questions that ask about it ("Loom uses PostgreSQL").
fn fact_embedding_text(subject: &str, predicate: &str, object: &str) -> String {
    format!("{subject} {} {object}", predicate.replace('_', " "))
}

/// Embed live facts in `namespace` that have no serving embedding yet.
///
/// Fact-lookup retrieval only considers facts with an embedding. Working
/// from "every fact still missing one" instead of "this episode's facts"
/// backfills older facts and heals after a failed embedding call on a later
/// run. An embedding failure is logged and left for that later run rather
/// than failing the episode: the facts are already stored and reachable
/// through graph retrieval, and failing would re-run LLM extraction.
pub async fn embed_pending_facts(
    pool: &PgPool,
    client: &LlmClient,
    config: &LlmConfig,
    namespace: &str,
) -> Result<usize, PipelineError> {
    let pending: Vec<(Uuid, String, String, String)> = sqlx::query_as(
        r#"
        SELECT f.id, subj.name, f.predicate, obj.name
        FROM loom_facts f
        JOIN loom_fact_state fs ON fs.fact_id = f.id
        JOIN loom_entities subj ON subj.id = f.subject_id
        JOIN loom_entities obj ON obj.id = f.object_id
        WHERE f.namespace = $1
          AND f.deleted_at IS NULL
          AND fs.embedding IS NULL
        ORDER BY f.created_at DESC
        LIMIT $2
        "#,
    )
    .bind(namespace)
    .bind(EMBED_BATCH)
    .fetch_all(pool)
    .await
    .map_err(|e| PipelineError::Database(e.to_string()))?;

    let pending = pending
        .into_iter()
        .map(|(id, s, p, o)| (id, fact_embedding_text(&s, &p, &o)))
        .collect::<Vec<_>>();
    store_embeddings(
        pool,
        client,
        config,
        &pending,
        EmbeddingRole::Document,
        "UPDATE loom_fact_state SET embedding = $2, updated_at = now() WHERE fact_id = $1",
        "fact",
    )
    .await
}

/// Embed live entities in `namespace` whose serving embedding is missing:
/// new entities whose embedding call failed, and all entities after
/// migration 022 cleared the old episode-context embeddings. Same failure
/// handling as [`embed_pending_facts`].
pub async fn embed_pending_entities(
    pool: &PgPool,
    client: &LlmClient,
    config: &LlmConfig,
    namespace: &str,
) -> Result<usize, PipelineError> {
    let pending: Vec<(Uuid, String, String)> = sqlx::query_as(
        r#"
        SELECT e.id, e.name, e.entity_type
        FROM loom_entities e
        JOIN loom_entity_state es ON es.entity_id = e.id
        WHERE e.namespace = $1
          AND e.deleted_at IS NULL
          AND es.embedding IS NULL
        ORDER BY e.created_at DESC
        LIMIT $2
        "#,
    )
    .bind(namespace)
    .bind(EMBED_BATCH)
    .fetch_all(pool)
    .await
    .map_err(|e| PipelineError::Database(e.to_string()))?;

    let pending = pending
        .into_iter()
        .map(|(id, name, entity_type)| (id, embeddings::entity_embedding_text(&name, &entity_type)))
        .collect::<Vec<_>>();
    store_embeddings(
        pool,
        client,
        config,
        &pending,
        EmbeddingRole::Symmetric,
        "UPDATE loom_entity_state SET embedding = $2, updated_at = now() WHERE entity_id = $1",
        "entity",
    )
    .await
}

/// Embed completed episodes in `namespace` whose embedding is missing, as
/// after migration 030 cleared them for the nomic task prefixes. Same
/// failure handling as [`embed_pending_facts`].
pub async fn embed_pending_episodes(
    pool: &PgPool,
    client: &LlmClient,
    config: &LlmConfig,
    namespace: &str,
) -> Result<usize, PipelineError> {
    let pending: Vec<(Uuid, String)> = sqlx::query_as(
        r#"
        SELECT id, content
        FROM loom_episodes
        WHERE namespace = $1
          AND deleted_at IS NULL
          AND processing_status = 'completed'
          AND embedding IS NULL
        ORDER BY occurred_at DESC
        LIMIT $2
        "#,
    )
    .bind(namespace)
    .bind(EMBED_BATCH)
    .fetch_all(pool)
    .await
    .map_err(|e| PipelineError::Database(e.to_string()))?;

    let pending = pending
        .into_iter()
        .map(|(id, content)| (id, embeddings::truncate_for_embedding(&content).to_owned()))
        .collect::<Vec<_>>();
    store_embeddings(
        pool,
        client,
        config,
        &pending,
        EmbeddingRole::Document,
        "UPDATE loom_episodes SET embedding = $2 WHERE id = $1",
        "episode",
    )
    .await
}

/// Embed each `(id, text)` and store it with `update_sql` (`$1` id, `$2`
/// vector). Stops at the first embedding failure and leaves the rest for a
/// later run.
async fn store_embeddings(
    pool: &PgPool,
    client: &LlmClient,
    config: &LlmConfig,
    pending: &[(Uuid, String)],
    role: EmbeddingRole,
    update_sql: &'static str,
    kind: &'static str,
) -> Result<usize, PipelineError> {
    let mut embedded = 0;
    for (id, text) in pending {
        let vector = match embeddings::generate_embedding(client, config, role, text).await {
            Ok(v) => Vector::from(v),
            Err(e) => {
                tracing::warn!(
                    kind,
                    id = %id,
                    error = %e,
                    remaining = pending.len() - embedded,
                    "embedding failed; the rest will be embedded on a later run"
                );
                break;
            }
        };
        sqlx::query(update_sql)
            .bind(id)
            .bind(&vector)
            .execute(pool)
            .await
            .map_err(|e| PipelineError::Database(e.to_string()))?;
        embedded += 1;
    }

    tracing::debug!(kind, embedded, pending = pending.len(), "embeddings stored");
    Ok(embedded)
}

impl From<crate::db::episodes::EpisodeError> for PipelineError {
    fn from(err: crate::db::episodes::EpisodeError) -> Self {
        Self::Database(err.to_string())
    }
}

// ---------------------------------------------------------------------------
// Full pipeline result
// ---------------------------------------------------------------------------

/// Result of the full extraction pipeline for a single episode.
#[derive(Debug, Clone)]
pub struct FullPipelineResult {
    /// The episode that was processed.
    pub episode_id: Uuid,
    /// Number of entities extracted and resolved.
    pub entity_count: usize,
    /// Number of facts inserted.
    pub fact_count: usize,
    /// Number of facts skipped due to invalid entity references.
    pub facts_skipped: usize,
    /// Number of old facts superseded.
    pub superseded_count: usize,
    /// Number of resolution conflicts flagged.
    pub conflict_count: usize,
    /// The computed extraction metrics.
    pub metrics: ExtractionMetrics,
}

// ---------------------------------------------------------------------------
// Full extraction pipeline orchestrator
// ---------------------------------------------------------------------------

/// Run the complete offline extraction pipeline for a single episode.
///
/// Orchestrates the full flow:
/// 1. Generate episode embedding via nomic-embed-text and store it.
/// 2. Extract entities via Gemma 4 26B MoE.
/// 3. Resolve each entity through the 3-pass algorithm, building an
///    entity map (name → UUID).
/// 4. Extract facts.
/// 5. Validate entity references and check the facts against the episode
///    text (ADR-020).
/// 6. Insert the supported facts.
/// 7. Resolve fact supersessions.
/// 8. Initialize fact serving state (salience, tier).
/// 9. Compute [`ExtractionMetrics`] and store as JSONB on the episode.
/// 10. Mark the episode as processed.
///
/// Uses the offline connection pool for all database operations.
///
/// # Errors
///
/// Returns [`PipelineError`] if any step fails. The episode will not be
/// marked as processed on failure, allowing retry on the next poll cycle.
#[tracing::instrument(
    skip(pool, client, config, episode, progress),
    fields(
        episode_id = %episode.id,
        namespace = %episode.namespace,
    )
)]
pub async fn run_full_extraction_pipeline(
    pool: &PgPool,
    client: &LlmClient,
    config: &LlmConfig,
    episode: &Episode,
    progress: &EpisodeProgress,
) -> Result<FullPipelineResult, PipelineError> {
    let start = Instant::now();
    let episode_id = episode.id;
    let namespace = &episode.namespace;

    tracing::info!(
        episode_id = %episode_id,
        namespace = %namespace,
        content_len = episode.content.len(),
        "starting full extraction pipeline"
    );

    // -- Step 1: Generate and store episode embedding -----------------------
    tracing::debug!(episode_id = %episode_id, "step 1: generating episode embedding");

    let embedding_vec =
        embeddings::generate_episode_embedding(client, config, &episode.content).await?;
    let embedding = Vector::from(embedding_vec);

    episodes_db::store_episode_embedding(pool, episode_id, &embedding).await?;

    tracing::info!(episode_id = %episode_id, "episode embedding stored");

    // -- Step 2: Extract entities via LLM -----------------------------------
    tracing::debug!(episode_id = %episode_id, "step 2: extracting entities");
    progress.stage(Stage::ExtractEntities);

    let owner_name = namespace_owner(pool, namespace)
        .await
        .map_err(|e| PipelineError::Database(e.to_string()))?;
    let owner_note = owner::owner_note(owner_name.as_deref(), &episode.content);
    let entity_result =
        extract_entities_from_episode(client, config, &episode.content, owner_note.as_deref())
            .await?;

    let extraction_model = entity_result.model.clone();
    let extracted_entities = entity_result.entities;
    progress.entities_extracted(extracted_entities.len());

    tracing::info!(
        episode_id = %episode_id,
        entity_count = extracted_entities.len(),
        rejected = entity_result.rejected_count,
        model = %extraction_model,
        "entity extraction complete"
    );

    // -- Step 3: Resolve each entity through 3-pass algorithm ---------------
    tracing::debug!(episode_id = %episode_id, "step 3: resolving entities");
    progress.stage(Stage::ResolveEntities);

    // Pass 3 can only match entities that have an embedding.
    embed_pending_entities(pool, client, config, namespace).await?;

    let mut entity_map: HashMap<String, Uuid> = HashMap::new();
    let mut resolution_results: Vec<ResolutionResult> = Vec::new();

    for extracted in &extracted_entities {
        let result =
            resolve::resolve_entity(pool, client, config, extracted, episode_id, namespace).await?;

        // Track conflicts: new entities created due to semantic ambiguity.
        if result.method == "new" {
            // Check if this was a conflict-triggered creation by looking at
            // whether a conflict was logged. We approximate by counting
            // "new" entities — the actual conflict logging happens inside
            // resolve_entity.
        }

        entity_map.insert(extracted.name.clone(), result.entity_id);

        // Also map aliases to the same entity ID for fact reference resolution.
        for alias in &extracted.aliases {
            entity_map.entry(alias.clone()).or_insert(result.entity_id);
        }

        resolution_results.push(result);
    }

    // Count conflicts from resolution results.
    let conflict_count = count_conflict_flagged(&resolution_results);

    tracing::info!(
        episode_id = %episode_id,
        resolved = entity_map.len(),
        conflicts = conflict_count,
        "entity resolution complete"
    );

    // -- Steps 4-7: Fact extraction, checking, and supersession -------------
    tracing::debug!(episode_id = %episode_id, "steps 4-7: extracting and processing facts");
    progress.stage(Stage::ExtractFacts);

    let fact_result = orchestrate_fact_extraction(
        client,
        config,
        pool,
        episode,
        &entity_map,
        owner_note.as_deref(),
        progress,
    )
    .await?;

    tracing::info!(
        episode_id = %episode_id,
        inserted = fact_result.inserted_count,
        skipped = fact_result.skipped_count,
        rejected = fact_result.rejected_facts.len(),
        superseded = fact_result.superseded_count,
        "fact extraction and supersession complete"
    );

    // -- Step 8: Initialize fact serving state ------------------------------
    tracing::debug!(episode_id = %episode_id, "step 8: initializing fact serving state");
    progress.stage(Stage::ServingState);

    state::initialize_fact_serving_state(pool, &fact_result.created_fact_ids).await?;
    let restated: Vec<Uuid> = fact_result
        .inserted_fact_ids
        .iter()
        .filter(|id| !fact_result.created_fact_ids.contains(id))
        .copied()
        .collect();
    state::reinforce_facts(pool, &restated).await?;
    embed_pending_facts(pool, client, config, namespace).await?;

    // -- Step 9: Flag candidate procedures ----------------------------------
    tracing::debug!(episode_id = %episode_id, "step 9: flagging candidate procedures");
    progress.stage(Stage::Procedures);

    let procedure_result = crate::pipeline::offline::procedures::flag_candidate_procedures(
        pool,
        client,
        config,
        &fact_result.valid_extracted_facts,
        namespace,
        episode_id,
    )
    .await;

    match &procedure_result {
        Ok(pr) => {
            tracing::info!(
                episode_id = %episode_id,
                new_procedures = pr.new_count,
                updated_procedures = pr.updated_count,
                promoted_procedures = pr.promoted_count,
                "procedure flagging complete"
            );
        }
        Err(e) => {
            // Procedure flagging is optional — log the error but don't fail
            // the pipeline.
            tracing::warn!(
                episode_id = %episode_id,
                error = %e,
                "procedure flagging failed (non-fatal)"
            );
        }
    }

    // -- Step 10: Compute and store extraction metrics ----------------------
    tracing::debug!(episode_id = %episode_id, "step 10: computing extraction metrics");
    progress.stage(Stage::Finalize);

    // Collect evidence strength values for the inserted facts.
    // We query the inserted facts from the DB to get their evidence_strength.
    let mut actual_evidence: Vec<Option<String>> = Vec::new();
    for &fact_id in &fact_result.inserted_fact_ids {
        match facts_db::get_fact_by_id(pool, fact_id).await {
            Ok(Some(fact)) => actual_evidence.push(fact.evidence_strength.clone()),
            Ok(None) => actual_evidence.push(None),
            Err(e) => {
                tracing::warn!(
                    fact_id = %fact_id,
                    error = %e,
                    "failed to read fact for evidence strength"
                );
                actual_evidence.push(None);
            }
        }
    }

    let elapsed = start.elapsed();
    let processing_time_ms = elapsed.as_millis() as i64;

    let metrics = state::compute_extraction_metrics(
        &resolution_results,
        conflict_count as i32,
        Some(&fact_result),
        &actual_evidence,
        processing_time_ms,
        &extraction_model,
    );

    state::store_metrics_and_mark_processed(pool, episode_id, &metrics, &extraction_model).await?;

    tracing::info!(
        episode_id = %episode_id,
        namespace = %namespace,
        entities = entity_map.len(),
        facts = fact_result.inserted_count,
        superseded = fact_result.superseded_count,
        processing_time_ms,
        "full extraction pipeline complete"
    );

    Ok(FullPipelineResult {
        episode_id,
        entity_count: entity_map.len(),
        fact_count: fact_result.inserted_count,
        facts_skipped: fact_result.skipped_count,
        superseded_count: fact_result.superseded_count,
        conflict_count,
        metrics,
    })
}

/// Count entities that were flagged as conflicts during resolution.
///
/// This is a heuristic: we can't distinguish "new because no match" from
/// "new because of conflict" purely from the resolution result. However,
/// the actual conflict logging happens in `resolve_entity` and is stored
/// in `loom_resolution_conflicts`. For metrics purposes, we report 0 here
/// and rely on the caller to provide the actual conflict count if available.
fn count_conflict_flagged(_results: &[ResolutionResult]) -> usize {
    // The resolve_entity function logs conflicts to the DB directly.
    // We can't distinguish conflict-new from no-match-new from the
    // ResolutionResult alone. The caller should query the DB or track
    // conflicts separately. For now, return 0 — the actual count is
    // tracked via the loom_resolution_conflicts table.
    0
}

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// The namespace's `owner_name`, `None` if it is unset (ADR-022).
async fn namespace_owner(pool: &PgPool, namespace: &str) -> Result<Option<String>, sqlx::Error> {
    let owner: Option<Option<String>> =
        sqlx::query_scalar("SELECT owner_name FROM loom_namespace_config WHERE namespace = $1")
            .bind(namespace)
            .fetch_optional(pool)
            .await?;
    Ok(owner.flatten())
}

/// Extract entities from episode content, validate entity types, and return
/// only those with valid [`EntityType`] values.
///
/// Orchestration steps:
/// 1. Call the LLM via [`extraction::extract_entities`] with the entity
///    extraction prompt (compiled into the binary).
/// 2. Deserialize the JSON response into `Vec<ExtractedEntity>` via serde.
/// 3. Validate each entity's `entity_type` string against the [`EntityType`]
///    enum, filtering out any that don't match the 10 allowed types.
/// 4. Log extraction counts and any rejected entities.
///
/// # Errors
///
/// Returns [`ExtractionError`] if the LLM call fails or the response cannot
/// be deserialized.
pub async fn extract_entities_from_episode(
    client: &LlmClient,
    config: &LlmConfig,
    episode_content: &str,
    owner_note: Option<&str>,
) -> Result<ValidatedExtractionResult, ExtractionError> {
    let raw_result =
        extraction::extract_entities(client, config, episode_content, owner_note).await?;

    let validated = validate_entity_types(raw_result);

    tracing::info!(
        valid_count = validated.entities.len(),
        rejected_count = validated.rejected_count,
        model = %validated.model,
        "entity extraction validated"
    );

    Ok(validated)
}

// ---------------------------------------------------------------------------
// Fact extraction
// ---------------------------------------------------------------------------

/// Errors produced by the fact extraction pipeline.
///
/// Wraps both database errors and LLM extraction errors into a single type
/// for the orchestration layer.
#[derive(Debug, thiserror::Error)]
pub enum FactExtractionPipelineError {
    /// A database error occurred while writing or reading facts.
    #[error("database error during fact extraction: {0}")]
    Database(String),

    /// The underlying LLM extraction call failed.
    #[error(transparent)]
    Extraction(#[from] ExtractionError),
}

impl From<sqlx::Error> for FactExtractionPipelineError {
    fn from(err: sqlx::Error) -> Self {
        Self::Database(err.to_string())
    }
}

/// Extract facts from an episode via [`extraction::extract_facts`].
///
/// # Errors
///
/// Returns [`FactExtractionPipelineError`] if the LLM call or
/// deserialization fails.
pub async fn extract_facts_from_episode(
    client: &LlmClient,
    config: &LlmConfig,
    namespace: &str,
    episode_content: &str,
    entity_names: &[String],
    owner_note: Option<&str>,
) -> Result<FactExtractionResult, FactExtractionPipelineError> {
    let result =
        extraction::extract_facts(client, config, episode_content, entity_names, owner_note)
            .await?;

    tracing::info!(
        fact_count = result.facts.len(),
        model = %result.model,
        namespace,
        "fact extraction from episode complete"
    );

    Ok(result)
}

// ---------------------------------------------------------------------------
// Fact extraction orchestration
// ---------------------------------------------------------------------------

/// Result of the full fact extraction orchestration flow.
///
/// Contains counts and details for inserted facts, skipped facts (invalid
/// entity references), rejected facts, and supersession resolution.
#[derive(Debug, Clone)]
pub struct FactOrchestrationResult {
    /// Number of facts successfully inserted into `loom_facts`.
    pub inserted_count: usize,
    /// Number of facts skipped due to invalid entity references.
    pub skipped_count: usize,
    /// Facts the episode text does not support, which were not inserted.
    pub rejected_facts: Vec<RejectedFact>,
    /// UUIDs of the facts this episode asserted: newly created ones plus
    /// existing current facts it corroborated (merged into).
    pub inserted_fact_ids: Vec<Uuid>,
    /// The subset of `inserted_fact_ids` that are new rows. Only these get
    /// fresh serving state; merged facts keep theirs.
    pub created_fact_ids: Vec<Uuid>,
    /// Total number of old facts superseded by the new batch.
    pub superseded_count: usize,
    /// The model identifier used for extraction.
    pub model: String,
    /// The validated extracted facts (with valid entity references).
    /// Used downstream by procedure flagging for pattern detection.
    pub valid_extracted_facts: Vec<ExtractedFact>,
}

/// Orchestrate the full fact extraction flow for a single episode.
///
/// Steps:
/// 1. Call [`extract_facts_from_episode`] to get raw extracted facts from
///    the LLM.
/// 2. Validate entity references: for each fact, check that subject and
///    object names exist in the provided `entity_map`. Skip facts with
///    invalid references.
/// 3. Drop the facts [`fact_check::find_unsupported_facts`] finds no support
///    for in the episode text (ADR-020), or that an approved definition rules
///    out (ADR-023).
/// 4. Insert the rest into `loom_facts` via [`facts_db::insert_fact`].
/// 5. Call [`supersede::resolve_supersessions`] to judge which existing
///    facts the inserted ones supersede.
/// 6. Return a [`FactOrchestrationResult`] with counts and details.
///
/// # Errors
///
/// Returns [`FactExtractionPipelineError`] if the extraction call, database
/// inserts, or supersession's database writes fail. A failed fact check or
/// supersession judge call is logged, not returned.
#[tracing::instrument(
    skip(client, config, pool, episode, entity_map, owner_note, progress),
    fields(
        namespace = %episode.namespace,
        episode_id = %episode.id,
        entity_count = entity_map.len(),
    )
)]
pub async fn orchestrate_fact_extraction(
    client: &LlmClient,
    config: &LlmConfig,
    pool: &PgPool,
    episode: &Episode,
    entity_map: &HashMap<String, Uuid>,
    owner_note: Option<&str>,
    progress: &EpisodeProgress,
) -> Result<FactOrchestrationResult, FactExtractionPipelineError> {
    let (episode_id, namespace) = (episode.id, episode.namespace.as_str());

    // Step 1: Extract raw facts from the LLM.
    let entity_names: Vec<String> = entity_map.keys().cloned().collect();

    let extraction_result = extract_facts_from_episode(
        client,
        config,
        namespace,
        &episode.content,
        &entity_names,
        owner_note,
    )
    .await?;

    let model = extraction_result.model.clone();
    let facts = extraction_result.facts;
    let total_extracted = facts.len();
    progress.facts_extracted(total_extracted);

    tracing::info!(
        total_extracted,
        episode_id = %episode_id,
        "raw fact extraction complete, validating entity references"
    );

    // Step 2: Validate entity references.
    let mut resolved: Vec<(&ExtractedFact, Uuid, Uuid)> = Vec::new();
    let mut skipped_count: usize = 0;

    for fact in &facts {
        let subject_id = entity_map.get(&fact.subject);
        let object_id = entity_map.get(&fact.object);

        match (subject_id, object_id) {
            (Some(&subj_id), Some(&obj_id)) if subj_id == obj_id => {
                tracing::warn!(
                    subject = %fact.subject,
                    predicate = %fact.predicate,
                    object = %fact.object,
                    episode_id = %episode_id,
                    "skipping self-referential fact"
                );
                skipped_count += 1;
            }
            (Some(&subj_id), Some(&obj_id)) => {
                // Validate cross-namespace isolation: subject, object, and
                // fact must all be in the same namespace (Requirement 7.4).
                if let Err(e) = crate::pipeline::online::namespace::validate_fact_namespace(
                    pool, subj_id, obj_id, namespace,
                )
                .await
                {
                    tracing::warn!(
                        subject_id = %subj_id,
                        object_id = %obj_id,
                        namespace = %namespace,
                        error = %e,
                        "skipping fact due to cross-namespace reference"
                    );
                    skipped_count += 1;
                    continue;
                }

                resolved.push((fact, subj_id, obj_id));
            }
            _ => {
                tracing::warn!(
                    subject = %fact.subject,
                    object = %fact.object,
                    predicate = %fact.predicate,
                    episode_id = %episode_id,
                    subject_found = subject_id.is_some(),
                    object_found = object_id.is_some(),
                    "skipping fact with invalid entity reference"
                );
                skipped_count += 1;
            }
        }
    }

    // Step 3: Drop facts the episode text does not support.
    progress.stage(Stage::CheckFacts);
    let to_check: Vec<&ExtractedFact> = resolved.iter().map(|(fact, _, _)| *fact).collect();
    let definitions = approved_definitions(pool, namespace)
        .await
        .map_err(|e| FactExtractionPipelineError::Database(e.to_string()))?;
    let unsupported = fact_check::find_unsupported_facts(
        client,
        config,
        &episode.content,
        &to_check,
        owner_note,
        &definitions,
    )
    .await;

    // Step 4: Insert the supported facts with provenance.
    progress.stage(Stage::WriteFacts);
    let mut inserted_fact_ids: Vec<Uuid> = Vec::new();
    let mut created_fact_ids: Vec<Uuid> = Vec::new();
    let mut valid_facts: Vec<ExtractedFact> = Vec::new();
    let mut rejected_facts: Vec<RejectedFact> = Vec::new();

    for (idx, &(fact, subject_id, object_id)) in resolved.iter().enumerate() {
        if unsupported.contains(&idx) {
            tracing::info!(
                subject = %fact.subject,
                predicate = %fact.predicate,
                object = %fact.object,
                episode_id = %episode_id,
                "fact rejected by the fact check"
            );
            rejected_facts.push(RejectedFact {
                subject: fact.subject.clone(),
                predicate: fact.predicate.clone(),
                object: fact.object.clone(),
            });
            continue;
        }

        let new_fact = NewFact {
            subject_id,
            predicate: fact.predicate.clone(),
            object_id,
            namespace: namespace.to_string(),
            source_episodes: vec![episode_id],
            evidence_status: "extracted".to_string(),
            evidence_strength: fact.evidence_strength.clone(),
            properties: None,
        };

        let facts_db::InsertedFact {
            fact: inserted,
            created,
        } = facts_db::insert_fact(pool, &new_fact)
            .await
            .map_err(|e| FactExtractionPipelineError::Database(e.to_string()))?;

        tracing::debug!(
            fact_id = %inserted.id,
            subject = %fact.subject,
            predicate = %fact.predicate,
            object = %fact.object,
            created,
            "fact inserted"
        );
        if created {
            created_fact_ids.push(inserted.id);
        }

        inserted_fact_ids.push(inserted.id);
        valid_facts.push(fact.clone());
    }

    tracing::info!(
        inserted = inserted_fact_ids.len(),
        skipped = skipped_count,
        rejected = rejected_facts.len(),
        episode_id = %episode_id,
        "facts written"
    );

    // Step 5: Judge supersessions for the facts this episode asserted.
    progress.stage(Stage::Supersede);
    let superseded_count =
        supersede::resolve_supersessions(pool, client, config, namespace, &inserted_fact_ids)
            .await
            .map_err(|e| FactExtractionPipelineError::Database(e.to_string()))?;

    tracing::info!(
        inserted = inserted_fact_ids.len(),
        skipped = skipped_count,
        superseded = superseded_count,
        model = %model,
        episode_id = %episode_id,
        "fact extraction orchestration complete"
    );

    Ok(FactOrchestrationResult {
        inserted_count: inserted_fact_ids.len(),
        skipped_count,
        rejected_facts,
        inserted_fact_ids,
        created_fact_ids,
        superseded_count,
        model,
        valid_extracted_facts: valid_facts,
    })
}

// ---------------------------------------------------------------------------
// Result type
// ---------------------------------------------------------------------------

/// Validated entity extraction result with provenance and rejection stats.
#[derive(Debug, Clone)]
pub struct ValidatedExtractionResult {
    /// Entities that passed entity-type validation.
    pub entities: Vec<ExtractedEntity>,
    /// The model identifier used for extraction.
    pub model: String,
    /// Number of entities rejected due to invalid entity type.
    pub rejected_count: usize,
}

// ---------------------------------------------------------------------------
// Validation
// ---------------------------------------------------------------------------

/// The 10 allowed entity type strings, matching [`EntityType`] variants.
const ALLOWED_ENTITY_TYPES: &[&str] = &[
    "person",
    "organization",
    "project",
    "service",
    "technology",
    "pattern",
    "environment",
    "document",
    "metric",
    "decision",
];

/// Validate each extracted entity's `entity_type` against the [`EntityType`]
/// enum. Entities with unrecognised types are logged and filtered out.
fn validate_entity_types(raw: EntityExtractionResult) -> ValidatedExtractionResult {
    let total = raw.entities.len();
    let mut valid: Vec<ExtractedEntity> = Vec::with_capacity(total);

    for entity in raw.entities {
        if is_valid_entity_type(&entity.entity_type) {
            valid.push(entity);
        } else {
            tracing::warn!(
                name = %entity.name,
                entity_type = %entity.entity_type,
                "rejected entity with invalid type"
            );
        }
    }

    let rejected_count = total - valid.len();

    ValidatedExtractionResult {
        entities: valid,
        model: raw.model,
        rejected_count,
    }
}

/// Check whether an entity type string matches one of the 10 allowed types.
///
/// Comparison is case-insensitive to tolerate minor LLM formatting
/// variations.
fn is_valid_entity_type(entity_type: &str) -> bool {
    let lower = entity_type.to_lowercase();
    // Also accept if it parses into the EntityType enum directly.
    if lower.parse::<EntityType>().is_ok() {
        return true;
    }
    ALLOWED_ENTITY_TYPES.contains(&lower.as_str())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::extraction::EntityExtractionResult;
    use crate::types::entity::ExtractedEntity;
    use serde_json::json;

    // -- is_valid_entity_type -----------------------------------------------

    #[test]
    fn valid_entity_types_accepted() {
        for ty in ALLOWED_ENTITY_TYPES {
            assert!(is_valid_entity_type(ty), "should accept {ty}");
        }
    }

    #[test]
    fn valid_entity_types_case_insensitive() {
        assert!(is_valid_entity_type("Person"));
        assert!(is_valid_entity_type("TECHNOLOGY"));
        assert!(is_valid_entity_type("Decision"));
    }

    #[test]
    fn invalid_entity_types_rejected() {
        assert!(!is_valid_entity_type("animal"));
        assert!(!is_valid_entity_type("concept"));
        assert!(!is_valid_entity_type(""));
        assert!(!is_valid_entity_type("completely_made_up_type"));
    }

    // -- validate_entity_types ----------------------------------------------

    #[test]
    fn validate_filters_invalid_types() {
        let raw = EntityExtractionResult {
            entities: vec![
                ExtractedEntity {
                    name: "Rust".to_string(),
                    entity_type: "technology".to_string(),
                    aliases: vec!["rust-lang".to_string()],
                    properties: json!({}),
                },
                ExtractedEntity {
                    name: "FooBar".to_string(),
                    entity_type: "unknown_type".to_string(),
                    aliases: vec![],
                    properties: json!({}),
                },
                ExtractedEntity {
                    name: "Alice".to_string(),
                    entity_type: "person".to_string(),
                    aliases: vec![],
                    properties: json!({}),
                },
            ],
            model: "test-model".to_string(),
        };

        let result = validate_entity_types(raw);
        assert_eq!(result.entities.len(), 2);
        assert_eq!(result.rejected_count, 1);
        assert_eq!(result.entities[0].name, "Rust");
        assert_eq!(result.entities[1].name, "Alice");
        assert_eq!(result.model, "test-model");
    }

    #[test]
    fn validate_all_valid_entities_pass() {
        let raw = EntityExtractionResult {
            entities: vec![
                ExtractedEntity {
                    name: "PostgreSQL".to_string(),
                    entity_type: "technology".to_string(),
                    aliases: vec!["Postgres".to_string()],
                    properties: json!({}),
                },
                ExtractedEntity {
                    name: "Platform Team".to_string(),
                    entity_type: "organization".to_string(),
                    aliases: vec![],
                    properties: json!({}),
                },
            ],
            model: "gemma4:26b".to_string(),
        };

        let result = validate_entity_types(raw);
        assert_eq!(result.entities.len(), 2);
        assert_eq!(result.rejected_count, 0);
    }

    #[test]
    fn validate_empty_entities_returns_empty() {
        let raw = EntityExtractionResult {
            entities: vec![],
            model: "test-model".to_string(),
        };

        let result = validate_entity_types(raw);
        assert!(result.entities.is_empty());
        assert_eq!(result.rejected_count, 0);
    }

    #[test]
    fn validate_all_invalid_entities_returns_empty() {
        let raw = EntityExtractionResult {
            entities: vec![
                ExtractedEntity {
                    name: "Foo".to_string(),
                    entity_type: "widget".to_string(),
                    aliases: vec![],
                    properties: json!({}),
                },
                ExtractedEntity {
                    name: "Bar".to_string(),
                    entity_type: "gadget".to_string(),
                    aliases: vec![],
                    properties: json!({}),
                },
            ],
            model: "test-model".to_string(),
        };

        let result = validate_entity_types(raw);
        assert!(result.entities.is_empty());
        assert_eq!(result.rejected_count, 2);
    }

    #[test]
    fn validate_preserves_aliases_and_properties() {
        let raw = EntityExtractionResult {
            entities: vec![ExtractedEntity {
                name: "Kubernetes".to_string(),
                entity_type: "technology".to_string(),
                aliases: vec!["K8s".to_string(), "kube".to_string()],
                properties: json!({"version": "1.28"}),
            }],
            model: "test-model".to_string(),
        };

        let result = validate_entity_types(raw);
        assert_eq!(result.entities.len(), 1);
        let entity = &result.entities[0];
        assert_eq!(entity.aliases, vec!["K8s", "kube"]);
        assert_eq!(entity.properties["version"], "1.28");
    }

    // -- All 10 entity types pass validation --------------------------------

    #[test]
    fn all_ten_entity_types_pass_validation() {
        let types = vec![
            "person",
            "organization",
            "project",
            "service",
            "technology",
            "pattern",
            "environment",
            "document",
            "metric",
            "decision",
        ];

        let entities: Vec<ExtractedEntity> = types
            .iter()
            .enumerate()
            .map(|(i, ty)| ExtractedEntity {
                name: format!("Entity{i}"),
                entity_type: ty.to_string(),
                aliases: vec![],
                properties: json!({}),
            })
            .collect();

        let raw = EntityExtractionResult {
            entities,
            model: "test-model".to_string(),
        };

        let result = validate_entity_types(raw);
        assert_eq!(result.entities.len(), 10);
        assert_eq!(result.rejected_count, 0);
    }

    // -- End-to-end with wiremock -------------------------------------------

    #[tokio::test]
    async fn extract_entities_from_episode_end_to_end() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;

        let llm_content = json!({
            "entities": [
                {
                    "name": "Rust",
                    "entity_type": "technology",
                    "aliases": ["rust-lang"],
                    "properties": {}
                },
                {
                    "name": "Alice",
                    "entity_type": "person",
                    "aliases": [],
                    "properties": {}
                },
                {
                    "name": "SomeWeirdThing",
                    "entity_type": "alien",
                    "aliases": [],
                    "properties": {}
                }
            ]
        });

        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{
                    "message": { "content": llm_content.to_string() }
                }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let config = crate::config::LlmConfig {
            ollama_url: server.uri(),
            extraction_model: "test-model".to_string(),
            classification_model: "test-model".to_string(),
            embedding_model: "nomic-embed-text".to_string(),
            azure_openai_url: None,
            azure_openai_key: None,
            extraction_timeout_secs: None,
        };

        let client = crate::llm::client::LlmClient::new(&config).expect("should build client");

        let result = extract_entities_from_episode(
            &client,
            &config,
            "Alice uses Rust for programming",
            None,
        )
        .await
        .expect("should extract entities");

        // "alien" type should be rejected.
        assert_eq!(result.entities.len(), 2);
        assert_eq!(result.rejected_count, 1);
        assert_eq!(result.entities[0].name, "Rust");
        assert_eq!(result.entities[0].entity_type, "technology");
        assert_eq!(result.entities[1].name, "Alice");
        assert_eq!(result.entities[1].entity_type, "person");
        assert_eq!(result.model, "test-model");
    }

    #[tokio::test]
    async fn extract_entities_from_episode_llm_error() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{
                    "message": { "content": "not valid json at all" }
                }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let config = crate::config::LlmConfig {
            ollama_url: server.uri(),
            extraction_model: "test-model".to_string(),
            classification_model: "test-model".to_string(),
            embedding_model: "nomic-embed-text".to_string(),
            azure_openai_url: None,
            azure_openai_key: None,
            extraction_timeout_secs: None,
        };

        let client = crate::llm::client::LlmClient::new(&config).expect("should build client");

        let err = extract_entities_from_episode(&client, &config, "some content", None)
            .await
            .unwrap_err();

        assert!(matches!(err, ExtractionError::Deserialization(_)));
    }

    #[test]
    fn fact_extraction_pipeline_error_display() {
        let err = FactExtractionPipelineError::Database("connection refused".into());
        assert!(err.to_string().contains("connection refused"));

        let inner = ExtractionError::Validation("bad field".into());
        let err = FactExtractionPipelineError::Extraction(inner);
        assert!(err.to_string().contains("bad field"));
    }

    #[test]
    fn fact_extraction_pipeline_error_from_sqlx() {
        let sqlx_err = sqlx::Error::RowNotFound;
        let err: FactExtractionPipelineError = sqlx_err.into();
        assert!(matches!(err, FactExtractionPipelineError::Database(_)));
    }

    // -- FactOrchestrationResult --------------------------------------------

    #[test]
    fn fact_orchestration_result_empty() {
        let result = FactOrchestrationResult {
            inserted_count: 0,
            skipped_count: 0,
            rejected_facts: vec![],
            inserted_fact_ids: vec![],
            created_fact_ids: vec![],
            superseded_count: 0,
            model: "test-model".to_string(),
            valid_extracted_facts: vec![],
        };
        assert_eq!(result.inserted_count, 0);
        assert_eq!(result.skipped_count, 0);
        assert!(result.inserted_fact_ids.is_empty());
        assert_eq!(result.superseded_count, 0);
    }

    #[test]
    fn fact_orchestration_result_with_counts() {
        let id1 = Uuid::new_v4();
        let id2 = Uuid::new_v4();
        let result = FactOrchestrationResult {
            inserted_count: 2,
            skipped_count: 1,
            rejected_facts: vec![],
            inserted_fact_ids: vec![id1, id2],
            created_fact_ids: vec![],
            superseded_count: 1,
            model: "gemma4:26b".to_string(),
            valid_extracted_facts: vec![],
        };
        assert_eq!(result.inserted_count, 2);
        assert_eq!(result.skipped_count, 1);
        assert_eq!(result.inserted_fact_ids.len(), 2);
        assert_eq!(result.superseded_count, 1);
        assert_eq!(result.model, "gemma4:26b");
    }

    #[test]
    fn fact_orchestration_result_debug_format() {
        let result = FactOrchestrationResult {
            inserted_count: 3,
            skipped_count: 0,
            rejected_facts: vec![],
            inserted_fact_ids: vec![Uuid::new_v4()],
            created_fact_ids: vec![],
            superseded_count: 0,
            model: "test".to_string(),
            valid_extracted_facts: vec![],
        };
        let debug = format!("{result:?}");
        assert!(debug.contains("inserted_count: 3"));
        assert!(debug.contains("model: \"test\""));
    }

    #[test]
    fn fact_orchestration_result_clone() {
        let result = FactOrchestrationResult {
            inserted_count: 1,
            skipped_count: 2,
            rejected_facts: vec![],
            inserted_fact_ids: vec![Uuid::new_v4()],
            created_fact_ids: vec![],
            superseded_count: 0,
            model: "test".to_string(),
            valid_extracted_facts: vec![],
        };
        let cloned = result.clone();
        assert_eq!(cloned.inserted_count, result.inserted_count);
        assert_eq!(cloned.skipped_count, result.skipped_count);
        assert_eq!(cloned.inserted_fact_ids, result.inserted_fact_ids);
        assert_eq!(cloned.superseded_count, result.superseded_count);
        assert_eq!(cloned.model, result.model);
    }

    // -- Temporal marker extraction -----------------------------------------

    #[test]
    fn temporal_markers_deserialized_from_json() {
        let json_str = r#"{
            "subject": "ServiceA",
            "predicate": "deployed_to",
            "object": "Production",
            "evidence_strength": "explicit",
            "temporal_markers": {
                "valid_from": "2025-01-15T10:00:00Z",
                "valid_until": "2025-06-15T10:00:00Z"
            }
        }"#;

        let fact: crate::types::fact::ExtractedFact =
            serde_json::from_str(json_str).expect("should deserialize");

        assert_eq!(fact.subject, "ServiceA");
        assert_eq!(fact.predicate, "deployed_to");

        let markers = fact.temporal_markers.expect("should have temporal markers");
        assert!(markers.valid_from.is_some());
        assert!(markers.valid_until.is_some());
    }

    #[test]
    fn temporal_markers_absent_when_not_provided() {
        let json_str = r#"{
            "subject": "ServiceA",
            "predicate": "uses",
            "object": "PostgreSQL",
            "evidence_strength": "explicit"
        }"#;

        let fact: crate::types::fact::ExtractedFact =
            serde_json::from_str(json_str).expect("should deserialize");

        assert!(fact.temporal_markers.is_none());
    }

    #[test]
    fn temporal_markers_partial_valid_from_only() {
        let json_str = r#"{
            "subject": "ServiceA",
            "predicate": "deployed_to",
            "object": "Staging",
            "evidence_strength": "explicit",
            "temporal_markers": {
                "valid_from": "2025-03-01T00:00:00Z",
                "valid_until": null
            }
        }"#;

        let fact: crate::types::fact::ExtractedFact =
            serde_json::from_str(json_str).expect("should deserialize");

        let markers = fact.temporal_markers.expect("should have temporal markers");
        assert!(markers.valid_from.is_some());
        assert!(markers.valid_until.is_none());
    }

    // -- PipelineError display ----------------------------------------------

    #[test]
    fn pipeline_error_embedding_displays_message() {
        let err =
            PipelineError::Embedding(crate::llm::embeddings::EmbeddingError::DimensionMismatch {
                expected: 768,
                actual: 512,
            });
        let msg = err.to_string();
        assert!(msg.contains("embedding error"), "got: {msg}");
    }

    #[test]
    fn pipeline_error_extraction_displays_message() {
        let err = PipelineError::Extraction(ExtractionError::Validation("bad".into()));
        let msg = err.to_string();
        assert!(msg.contains("extraction error"), "got: {msg}");
    }

    #[test]
    fn pipeline_error_database_displays_message() {
        let err = PipelineError::Database("connection refused".into());
        let msg = err.to_string();
        assert!(msg.contains("database error"), "got: {msg}");
    }

    #[test]
    fn pipeline_error_from_episode_error() {
        let ep_err = crate::db::episodes::EpisodeError::Sqlx(sqlx::Error::RowNotFound);
        let err: PipelineError = ep_err.into();
        assert!(matches!(err, PipelineError::Database(_)));
    }

    // -- FullPipelineResult -------------------------------------------------

    #[test]
    fn full_pipeline_result_debug_format() {
        let metrics = crate::types::episode::ExtractionMetrics {
            extracted: 3,
            resolved_exact: 1,
            resolved_alias: 1,
            resolved_semantic: 0,
            new: 1,
            conflict_flagged: 0,
            facts_extracted: 2,
            explicit: 1,
            implied: 1,
            processing_time_ms: 500,
            extraction_model: "test".to_string(),
            rejected_facts: vec![],
        };

        let result = FullPipelineResult {
            episode_id: Uuid::new_v4(),
            entity_count: 3,
            fact_count: 2,
            facts_skipped: 0,
            superseded_count: 0,
            conflict_count: 0,
            metrics,
        };

        let debug = format!("{result:?}");
        assert!(debug.contains("entity_count: 3"));
        assert!(debug.contains("fact_count: 2"));
    }

    #[test]
    fn full_pipeline_result_clone() {
        let metrics = crate::types::episode::ExtractionMetrics {
            extracted: 1,
            resolved_exact: 1,
            resolved_alias: 0,
            resolved_semantic: 0,
            new: 0,
            conflict_flagged: 0,
            facts_extracted: 1,
            explicit: 1,
            implied: 0,
            processing_time_ms: 100,
            extraction_model: "test".to_string(),
            rejected_facts: vec![],
        };

        let result = FullPipelineResult {
            episode_id: Uuid::new_v4(),
            entity_count: 1,
            fact_count: 1,
            facts_skipped: 0,
            superseded_count: 0,
            conflict_count: 0,
            metrics,
        };

        let cloned = result.clone();
        assert_eq!(cloned.episode_id, result.episode_id);
        assert_eq!(cloned.entity_count, result.entity_count);
        assert_eq!(cloned.fact_count, result.fact_count);
    }

    // -- count_conflict_flagged ---------------------------------------------

    #[test]
    fn count_conflict_flagged_returns_zero() {
        let results = vec![crate::types::entity::ResolutionResult {
            entity_id: Uuid::new_v4(),
            method: "new".to_string(),
            confidence: 1.0,
        }];
        assert_eq!(count_conflict_flagged(&results), 0);
    }

    #[test]
    fn fact_embedding_text_reads_as_a_sentence() {
        assert_eq!(
            fact_embedding_text("Loom", "implemented_by", "Rust"),
            "Loom implemented by Rust"
        );
    }
}
