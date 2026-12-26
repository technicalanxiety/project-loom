/**
 * TypeScript types mirroring loom-engine Rust dashboard API response types.
 *
 * These interfaces match the serialized JSON output from the
 * `/dashboard/api/*` endpoints defined in `loom-engine/src/api/dashboard.rs`.
 */

// ---------------------------------------------------------------------------
// Base domain types (kept for backward compatibility)
// ---------------------------------------------------------------------------

/** An ingested episode record. */
export interface Episode {
  id: string;
  source: string;
  content: string;
  content_hash: string;
  occurred_at: string;
  namespace: string;
  processed: boolean;
}

/** A knowledge-graph entity. */
export interface Entity {
  id: string;
  name: string;
  entity_type: string;
  namespace: string;
  properties: Record<string, unknown>;
}

/** A knowledge-graph fact (relationship between two entities). */
export interface Fact {
  id: string;
  subject_id: string;
  predicate: string;
  object_id: string;
  namespace: string;
  valid_from: string;
  valid_until: string | null;
  evidence_status: string;
}

/** A compilation audit-log entry. */
export interface AuditLogEntry {
  id: string;
  created_at: string;
  task_class: string;
  namespace: string;
  query_text: string;
  compiled_tokens: number;
  latency_total_ms: number;
}

/** An unresolved entity-resolution conflict. */
export interface ResolutionConflict {
  id: string;
  entity_name: string;
  entity_type: string;
  namespace: string;
  candidates: unknown;
  resolved: boolean;
}

// ---------------------------------------------------------------------------
// Dashboard API response types
// ---------------------------------------------------------------------------

/** A key-count pair used in aggregate breakdowns. */
export interface CountByKey {
  key: string;
  count: number;
}

/** Pipeline health overview response. */
export interface PipelineHealthResponse {
  episodes_by_source: CountByKey[];
  episodes_by_namespace: CountByKey[];
  entities_by_type: CountByKey[];
  facts_current: number;
  facts_superseded: number;
  queue_depth: number;
  extraction_model: string | null;
  classification_model: string | null;
}

/** Namespace configuration info. */
export interface NamespaceInfo {
  namespace: string;
  hot_tier_budget: number;
  warm_tier_budget: number;
  description: string | null;
}

/** Summary of a compilation trace entry. */
export interface CompilationSummary {
  id: string;
  created_at: string;
  namespace: string;
  query_text: string | null;
  task_class: string;
  primary_confidence: number | null;
  profiles_executed: string[] | null;
  candidates_found: number | null;
  candidates_selected: number | null;
  compiled_tokens: number | null;
  latency_total_ms: number | null;
}

/** Full detail of a single compilation trace. */
export interface CompilationDetail extends CompilationSummary {
  secondary_class: string | null;
  secondary_confidence: number | null;
  hot_items: unknown;
  selected_items: unknown;
  rejected_items: unknown;
  output_format: string | null;
  user_rating: number | null;
  latency_classify_ms: number | null;
  latency_retrieve_ms: number | null;
  latency_rank_ms: number | null;
  latency_compile_ms: number | null;
}

/** Summary of an entity for list views. */
export interface EntitySummary {
  id: string;
  name: string;
  entity_type: string;
  namespace: string;
  aliases: string[];
  tier: string | null;
  salience_score: number | null;
}

/** Full entity detail including facts. */
export interface EntityDetail extends EntitySummary {
  properties: Record<string, unknown>;
  source_episodes: string[] | null;
  created_at: string;
  facts: FactSummary[];
}

/** Summary of a fact for list views. */
export interface FactSummary {
  id: string;
  subject_name: string;
  predicate: string;
  object_name: string;
  namespace: string;
  evidence_status: string;
  valid_from: string;
  valid_until: string | null;
  tier: string | null;
}

/** Summary of an unresolved entity conflict. */
export interface ConflictSummary {
  id: string;
  entity_name: string;
  entity_type: string;
  namespace: string;
  candidates: unknown;
  resolved: boolean;
  resolution: string | null;
  created_at: string;
}

// ---------------------------------------------------------------------------
// Metrics types
// ---------------------------------------------------------------------------

/** A date-value metric data point. */
export interface DailyMetric {
  date: string;
  value: number;
}

/** Retrieval quality metrics. */
export interface RetrievalMetrics {
  daily_precision: DailyMetric[];
  latency_p50: number | null;
  latency_p95: number | null;
  latency_p99: number | null;
}

/** Per-model extraction metrics. */
export interface ModelMetric {
  model: string;
  episode_count: number;
  avg_entity_count: number | null;
  avg_fact_count: number | null;
}

/** Extraction pipeline metrics. */
export interface ExtractionMetrics {
  by_model: ModelMetric[];
  resolution_distribution: CountByKey[];
}

/** A confidence score bucket for distribution charts. */
export interface ConfidenceBucket {
  bucket: string;
  count: number;
}

/** Classification confidence distribution metrics. */
export interface ClassificationMetrics {
  confidence_distribution: ConfidenceBucket[];
  class_distribution: CountByKey[];
}

/** Hot-tier utilization metrics for a single namespace. */
export interface HotTierNamespaceMetric {
  namespace: string;
  hot_entity_count: number;
  hot_fact_count: number;
  budget_tokens: number;
  utilization_pct: number;
}

/** Hot-tier utilization metrics across all namespaces. */
export interface HotTierMetrics {
  by_namespace: HotTierNamespaceMetric[];
}

// ---------------------------------------------------------------------------
// Ingestion-mode observability types (ADR 004)
// ---------------------------------------------------------------------------

/** One row in the parser-health view: how many episodes a given
 *  (parser_version, parser_source_schema) pair has produced, and when. */
export interface ParserHealthRow {
  parser_version: string;
  parser_source_schema: string;
  episode_count: number;
  last_ingested_at: string | null;
}

/** Parser-health response payload. */
export interface ParserHealthMetrics {
  parsers: ParserHealthRow[];
}

/** One cell of the ingestion-mode distribution grid. */
export interface IngestionDistributionRow {
  namespace: string;
  ingestion_mode: 'user_authored_seed' | 'vendor_import' | 'live_mcp_capture';
  episode_count: number;
}

/** A namespace whose episodes are 100% user_authored_seed — every compiled
 *  fact will carry sole_source=true. */
export interface SeedOnlyNamespace {
  namespace: string;
  seed_episode_count: number;
}

/** Ingestion-distribution response payload. */
export interface IngestionDistributionMetrics {
  rows: IngestionDistributionRow[];
  seed_only_namespaces: SeedOnlyNamespace[];
}

// ---------------------------------------------------------------------------
// Graph types
// ---------------------------------------------------------------------------

/** Graph traversal response for entity neighborhood. */
export interface GraphResponse {
  root_entity_id: string;
  nodes: GraphNode[];
  edges: GraphEdge[];
}

/** A node in the entity graph. */
export interface GraphNode {
  entity_id: string;
  entity_name: string;
  entity_type: string;
  hop_depth: number;
}

/** An edge in the entity graph. */
export interface GraphEdge {
  fact_id: string;
  predicate: string;
  evidence_status: string;
}

// ---------------------------------------------------------------------------
// Request / response types for mutations
// ---------------------------------------------------------------------------

/** Request body for resolving an entity conflict. */
export interface ResolveConflictRequest {
  resolution: string;
  merged_into?: string;
}

/** Response after resolving an entity conflict. */
export interface ResolveConflictResponse {
  id: string;
  resolved: boolean;
  resolution: string;
  resolved_at: string;
  /** Present for `merged`: what the merge changed. */
  merge?: {
    merged_entity_id: string;
    target_entity_id: string;
    facts_repointed: number;
    facts_folded: number;
    facts_deleted: number;
    summaries_invalidated: number;
  };
}

/** Response after bulk-requeuing every episode in `failed` state. */
export interface RequeueAllFailedResponse {
  /** Number of episodes transitioned from `failed` back to `pending`. */
  requeued: number;
}

/** What a forget request removed (mirrors `db::forget::ForgetReport`). */
export interface ForgetReport {
  episodes_purged: number;
  facts_deleted: number;
  facts_detached: number;
  facts_restored: number;
  summaries_invalidated: number;
  procedures_deleted: number;
  passages_deleted: number;
  entities_deleted: number;
  snapshots_scrubbed: number;
  audit_queries_cleared: number;
}

// ---------------------------------------------------------------------------
// Benchmark types
// ---------------------------------------------------------------------------

/** A benchmark evaluation run. */
export interface BenchmarkRun {
  /** Run identifier. */
  id: string;
  /** Human-readable run name. */
  name: string;
  /** When the run was created. */
  created_at: string;
  /** Current status: pending, running, completed, failed. */
  status: string;
}

/** Diagnostic blob returned in `BenchmarkTaskResult.details`.
 *
 * Every condition writes the original `query`. Conditions B and C add
 * retrieval-side metrics (`retrieval_precision`) and the LLM `answer`. A failed LLM call sets
 * `error` instead of `answer`. Treat any field as optional — the engine
 * may add new diagnostics over time. */
export interface BenchmarkTaskDetails {
  query?: string;
  condition_description?: string;
  /** LLM response text. Populated when the chat call succeeded. */
  answer?: string;
  /** Fraction of expected entities mentioned in `answer`. Equal to the
   * top-level `precision` field on the result row; duplicated here for
   * symmetry with the retrieval-side metrics. */
  answer_precision?: number;
  /** Entity recall over the items that survived the compilation budget.
   * B and C only. */
  retrieval_precision?: number;
  candidates_found?: number;
  candidates_selected?: number;
  candidates_considered?: number;
  task_class?: string;
  profiles?: string[];
  /** Set when an embedding, retrieval, or LLM call errored. The condition
   * still recorded what it could; `answer` will be absent. */
  error?: string;
  [key: string]: unknown;
}

/** A single benchmark task result for one condition. */
export interface BenchmarkTaskResult {
  /** Result identifier. */
  id: string;
  /** Name of the benchmark task. */
  task_name: string;
  /** Condition tested: A, B, or C. */
  condition: string;
  /** Answer-side precision: fraction of the task's expected entities
   * mentioned in the LLM's response. Comparable across A/B/C. */
  precision: number;
  /** Tokens in the compiled context (input cost). 0 for condition A,
   * which has no compiled context. */
  token_count: number;
  /** Whether the task was considered successful. True when at least one
   * expected entity appears in the LLM answer. */
  task_success: boolean;
  /** End-to-end latency in milliseconds, including LLM call. */
  latency_ms: number;
  /** Diagnostic payload — see `BenchmarkTaskDetails`. */
  details?: BenchmarkTaskDetails;
}

/** Aggregated metrics for a single benchmark condition. */
export interface ConditionSummary {
  /** Average precision across all tasks. */
  avg_precision: number;
  /** Average token count across all tasks. */
  avg_token_count: number;
  /** Fraction of tasks that succeeded. */
  success_rate: number;
  /** Average latency in milliseconds. */
  avg_latency_ms: number;
}

/** Result of seeding the `benchmark` namespace via
 * `POST /dashboard/api/benchmarks/seed`. The two counts always sum to the
 * embedded seed corpus size (currently 10), so calling the endpoint a second
 * time on a populated namespace returns `{inserted: 0, duplicates: 10}`. */
export interface SeedSummary {
  /** Episodes newly inserted into the namespace by this call. */
  inserted: number;
  /** Episodes that already existed (matched by content hash or
   * source_event_id) and were skipped. */
  duplicates: number;
}

/** Result of `POST /dashboard/api/benchmarks/{id}/cancel`. */
export interface CancelBenchmarkResponse {
  /** The run id that was targeted. */
  id: string;
  /** True when the row was `running` and got flipped to `failed`. False
   * when the run was already in a terminal state — the call was a no-op. */
  cancelled: boolean;
}

/** Full benchmark comparison for the dashboard view. */
export interface BenchmarkComparison {
  /** The benchmark run metadata. */
  run: BenchmarkRun;
  /** All individual task results. */
  results: BenchmarkTaskResult[];
  /** Per-condition aggregated summaries. */
  summary: {
    condition_a: ConditionSummary;
    condition_b: ConditionSummary;
    condition_c: ConditionSummary;
  };
}

// ---------------------------------------------------------------------------
// Streaming telemetry (/dashboard/api/stream/telemetry)
// ---------------------------------------------------------------------------

/** A single (timestamp, value) sample for sparkline rendering. */
export interface DataPoint {
  /** Unix milliseconds. */
  ts: number;
  v: number;
}

/** A recent extraction failure surfaced on the Runtime page. */
export interface ExtractionError {
  episode_id: string;
  source: string;
  error: string;
  /** Unix milliseconds. */
  occurred_at: number;
}

// ---------------------------------------------------------------------------
// Consolidation (/dashboard/api/consolidation/*)
// ---------------------------------------------------------------------------

/** A knowledge summary entry. */
export interface KnowledgeSummary {
  id: string;
  namespace: string;
  subject_entity_id: string;
  summary_text: string;
  fact_count: number;
  evidence_status: string;
  contains_sole_source: boolean;
  synthesis_model: string;
  tier: string;
  created_at: string;
  refreshed_at: string;
}

/** A consolidation or pruning run. */
export interface ConsolidationRun {
  id: string;
  namespace: string;
  run_type: 'consolidation' | 'pruning';
  started_at: string;
  completed_at: string | null;
  status: 'running' | 'completed' | 'failed';
  clusters_found?: number;
  summaries_created?: number;
  summaries_refreshed?: number;
  procedures_pruned?: number;
  conflicts_resolved?: number;
  summaries_invalidated?: number;
  error_detail?: string;
  duration_ms?: number;
}

/** Consolidation health metrics. */
export interface ConsolidationHealthResponse {
  namespace: string;
  latest_consolidation_run: ConsolidationRun | null;
  latest_pruning_run: ConsolidationRun | null;
  total_summaries: number;
  active_summaries: number;
  invalidated_summaries: number;
  recent_runs: ConsolidationRun[];
}

/** Worker pipeline stage, in execution order. */
export type EpisodeStage =
  | 'embed_episode'
  | 'extract_entities'
  | 'resolve_entities'
  | 'extract_facts'
  | 'check_facts'
  | 'write_facts'
  | 'supersede'
  | 'serving_state'
  | 'procedures'
  | 'finalize';

/** An episode the worker is processing right now. */
export interface ActiveEpisode {
  episode_id: string;
  namespace: string;
  source: string;
  attempt: number;
  /** Unix milliseconds. */
  started_at: number;
  stage: EpisodeStage;
  /** Unix milliseconds. */
  stage_started_at: number;
  entities_extracted: number | null;
  facts_extracted: number | null;
}

export interface LoadedModel {
  name: string;
  on_gpu: boolean;
  vram_mib: number | null;
}

/**
 * Latest `/api/ps` poll. `busy` means Ollama accepted the connection but did
 * not answer, which it does while loading a large model. Unless `ok`, the
 * model list is the last one Ollama reported.
 */
export type OllamaStatus = 'unknown' | 'ok' | 'busy' | 'unreachable';

export type MemPressure = 'normal' | 'warning' | 'critical';

export interface LlmHostSample {
  name: string;
  chip: string;
  cpu_pct: number;
  mem_used_mib: number;
  mem_total_mib: number;
  mem_pressure: MemPressure;
  swap_used_mib: number;
  gpu_pct: number | null;
  gpu_mem_mib: number | null;
  gpu_cores: number | null;
}

/** Load on the machine that runs Ollama. */
export interface LlmHost {
  /** Last reading received; may be old, see `sampled_at`. */
  latest: LlmHostSample | null;
  /** Unix milliseconds. */
  sampled_at: number | null;
  sparkline_gpu: DataPoint[];
  sparkline_mem: DataPoint[];
  sparkline_cpu: DataPoint[];
}

/** Snapshot pushed over SSE once per second. */
export interface TelemetrySnapshot {
  ts: number;
  // The machine Loom runs on
  cpu_pct: number;
  mem_used_mib: number;
  mem_total_mib: number;
  // Ollama
  ollama_status: OllamaStatus;
  ollama_models: LoadedModel[];
  /** Null when no LLM host reporter is configured. */
  llm_host: LlmHost | null;
  // Pipeline stage latencies (p50, ms)
  latency_classify_p50_ms: number | null;
  latency_retrieve_p50_ms: number | null;
  latency_rank_p50_ms: number | null;
  latency_compile_p50_ms: number | null;
  latency_total_p50_ms: number | null;
  // Live counters
  active_ingestions: number;
  queue_depth: number;
  failed_episodes: number;
  // Sparklines (5-min rings, pushed every 5 s)
  sparkline_latency: DataPoint[];
  sparkline_ingestion_rate: DataPoint[];
  sparkline_compilation_rate: DataPoint[];
  // Error tail
  recent_errors: ExtractionError[];
  // In-flight episodes, oldest first
  active_episodes: ActiveEpisode[];
}

// ---------------------------------------------------------------------------
// Supersession review (ADR-021)
// ---------------------------------------------------------------------------

export type SupersessionDecision = 'kept' | 'restored';

/** A retired fact, the fact that retired it, and what the user decided. */
export interface SupersessionReview {
  namespace: string;
  old_fact_id: string;
  old_subject: string;
  old_predicate: string;
  old_object: string;
  old_asserted_at: string;
  old_episodes: string[];
  new_fact_id: string;
  new_subject: string;
  new_predicate: string;
  new_object: string;
  new_asserted_at: string;
  new_episodes: string[];
  decision: SupersessionDecision | null;
}

export interface DecideSupersessionRequest {
  namespace: string;
  old_fact_id: string;
  new_fact_id: string;
  decision: SupersessionDecision;
}

export interface EpisodeText {
  id: string;
  source: string;
  occurred_at: string;
  content: string;
}
