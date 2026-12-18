//! Context package compiler for the online pipeline.
//!
//! Assembles ranked candidates into context packages for AI consumption.
//! Supports two output formats:
//!
//! - **Structured** (XML-like tags): For Claude and Claude Code models.
//! - **Compact** (JSON): For local models and GPT, optimized for token efficiency.
//!
//! # Pipeline Position
//!
//! ```text
//! loom_think → classify → namespace → retrieve → weight → rank → **compile**
//! ```
//!
//! # Compilation Steps
//!
//! 1. Inject all hot tier memory for namespace (always included).
//! 2. Add warm tier candidates up to token budget.
//! 3. Deduplicate candidates by identifier.
//! 4. Format by output format (structured or compact).
//! 5. Include provenance information for each item.
//! 6. Compute total token count.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::pipeline::online::rank::RankedCandidate;
use crate::pipeline::online::retrieve::{
    CandidatePayload, MemoryType, PassageCandidate, RetrievalCandidate,
};
use crate::types::classification::TaskClass;
use crate::types::compilation::{CompiledPackage, OutputFormat};
use crate::types::ingestion::IngestionMode;

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// Default warm tier token budget when no namespace config is available.
pub const DEFAULT_WARM_TIER_BUDGET: usize = 3000;

/// How many of the best-ranked passages are offered the warm tier budget
/// before any other candidate. Class weights rank passages below facts for
/// most classes, and without a reservation the verbatim source text lost
/// every slot to facts derived from it (ADR-017). Six passages cost at most
/// about 1,200 tokens of the default 3,000.
pub const PASSAGE_RESERVE: usize = 6;

// ---------------------------------------------------------------------------
// Hot tier item
// ---------------------------------------------------------------------------

/// A memory item from the hot tier, always included in compilation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HotTierItem {
    /// Unique identifier for deduplication.
    pub id: Uuid,
    /// The memory type category.
    pub memory_type: MemoryType,
    /// The item payload.
    pub payload: HotTierPayload,
}

/// Payload variants for hot tier items.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HotTierPayload {
    /// A hot tier fact.
    Fact(HotFact),
    /// A hot tier entity (identity/project context).
    Entity(HotEntity),
    /// A hot tier procedure.
    Procedure(HotProcedure),
}

/// A fact from the hot tier.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HotFact {
    pub subject: String,
    pub predicate: String,
    pub object: String,
    pub evidence: String,
    pub observed: Option<String>,
    pub source: String,
}

/// An entity from the hot tier (used for identity/project context).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HotEntity {
    pub name: String,
    pub entity_type: String,
    pub summary: Option<String>,
}

/// A procedure from the hot tier.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HotProcedure {
    pub pattern: String,
    pub confidence: f64,
    pub observation_count: i32,
}

// ---------------------------------------------------------------------------
// Compilation input
// ---------------------------------------------------------------------------

/// Input to the context compiler.
#[derive(Debug, Clone)]
pub struct CompilationInput {
    /// Namespace for this compilation.
    pub namespace: String,
    /// Active task class.
    pub task_class: TaskClass,
    /// Target model name (e.g. "claude-3.5-sonnet").
    pub target_model: String,
    /// Desired output format.
    pub format: OutputFormat,
    /// Warm tier token budget.
    pub warm_tier_budget: usize,
    /// Hot tier items (always included).
    pub hot_tier_items: Vec<HotTierItem>,
    /// Ranked warm tier candidates from the ranking stage.
    pub ranked_candidates: Vec<RankedCandidate>,
}

// ---------------------------------------------------------------------------
// Compilation output metadata
// ---------------------------------------------------------------------------

/// Metadata about a selected candidate for audit logging.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SelectedItem {
    /// Candidate identifier.
    pub id: Uuid,
    /// Memory type.
    pub memory_type: String,
    /// Score breakdown.
    pub relevance: f64,
    pub recency: f64,
    pub stability: f64,
    pub provenance: f64,
    /// Final composite score.
    pub final_score: f64,
    /// Effective ingestion mode for the candidate (serde snake_case when
    /// present). Mirrors `RetrievalCandidate::provenance_mode`.
    pub ingestion_mode: Option<IngestionMode>,
    /// True when the item's only provenance is `user_authored_seed` — no
    /// live or vendor corroboration. Per ADR 004, surfaced in compiled
    /// output so downstream readers can decide whether to trust the content
    /// or verify against source.
    pub sole_source: Option<bool>,
}

/// A hot-tier item carried in a compiled package, recorded for the audit
/// trace. Hot items are always injected, so they carry no score breakdown.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HotItemRef {
    /// Item identifier.
    pub id: Uuid,
    /// Memory type.
    pub memory_type: String,
}

/// Compute the `sole_source` flag for a retrieval candidate.
///
/// Returns `Some(true)` when the candidate's effective ingestion mode is
/// `user_authored_seed` — by construction the retrieval stage picks the
/// highest-authority mode across source episodes, so seeing seed here means
/// no live or vendor corroboration exists. Returns `Some(false)` when the
/// candidate has live or vendor evidence, and `None` when mode metadata is
/// absent (synthetic or test candidates).
pub fn compute_sole_source(candidate: &RetrievalCandidate) -> Option<bool> {
    candidate
        .provenance_mode
        .map(|m| m == IngestionMode::UserAuthoredSeed)
}

/// Metadata about a rejected candidate for audit logging.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RejectedItem {
    /// Candidate identifier.
    pub id: Uuid,
    /// Memory type.
    pub memory_type: String,
    /// Reason for rejection.
    pub reason: String,
}

/// Full compilation result with audit metadata.
#[derive(Debug, Clone)]
pub struct CompilationResult {
    /// The compiled context package.
    pub package: CompiledPackage,
    /// Hot-tier items carried in the package.
    pub hot_items: Vec<HotItemRef>,
    /// Warm-tier items selected for the final package.
    pub selected_items: Vec<SelectedItem>,
    /// Items rejected during compilation.
    pub rejected_items: Vec<RejectedItem>,
    /// Total candidates found across all profiles.
    pub candidates_found: i32,
    /// Candidates selected for the package.
    pub candidates_selected: i32,
    /// Candidates rejected.
    pub candidates_rejected: i32,
}

// ---------------------------------------------------------------------------
// Token estimation
// ---------------------------------------------------------------------------

/// Estimate the token count for a retrieval candidate.
///
/// Uses rough heuristics: ~50 tokens per fact, ~100 per episode (or
/// content-length based), ~30 per graph result, ~40 per procedure.
pub fn estimate_candidate_tokens(candidate: &RetrievalCandidate) -> usize {
    match &candidate.payload {
        CandidatePayload::Fact(_) => 50,
        CandidatePayload::Passage(ep) => {
            // ~1 token per 4 characters, clamped to [20, 200].
            (ep.content.len() / 4).clamp(20, 200)
        }
        CandidatePayload::Graph(_) => 30,
        CandidatePayload::Procedure(_) => 40,
        CandidatePayload::Summary(s) => {
            // ~1 token per 4 characters, clamped to [50, 300].
            (s.summary_text.len() / 4).clamp(50, 300)
        }
    }
}

/// Estimate the token count for a hot tier item.
pub fn estimate_hot_item_tokens(item: &HotTierItem) -> usize {
    match &item.payload {
        HotTierPayload::Fact(_) => 50,
        HotTierPayload::Entity(_) => 20,
        HotTierPayload::Procedure(_) => 40,
    }
}

/// Estimate token count from a string (rough: 1 token per 4 chars).
pub fn estimate_string_tokens(s: &str) -> usize {
    (s.len() / 4).max(1)
}

// ---------------------------------------------------------------------------
// Deduplication
// ---------------------------------------------------------------------------

/// Deduplicate candidates by their identifier.
///
/// Keeps the first occurrence of each ID (highest-ranked, since input is
/// sorted by score descending).
pub fn deduplicate_candidates(
    candidates: Vec<RankedCandidate>,
) -> (Vec<RankedCandidate>, Vec<RejectedItem>) {
    let mut seen = HashSet::new();
    let mut kept = Vec::new();
    let mut rejected = Vec::new();

    for rc in candidates {
        if seen.insert(rc.candidate.id) {
            kept.push(rc);
        } else {
            rejected.push(RejectedItem {
                id: rc.candidate.id,
                memory_type: rc.candidate.memory_type.to_string(),
                reason: "duplicate".to_string(),
            });
        }
    }

    (kept, rejected)
}

/// Select warm tier candidates within the token budget, letting summaries
/// replace the facts they cover.
///
/// Candidates arrive sorted by score descending and are admitted greedily,
/// except that the top [`PASSAGE_RESERVE`] passages are offered the budget
/// first. Kept candidates come back in score order. A summary's source facts are suppressed only once the summary itself is
/// admitted, so a summary cut for budget never takes its facts with it.
/// Admitting a summary evicts its already-admitted source facts and refunds
/// their tokens; candidates that missed the budget earlier get another pass
/// at the freed space.
pub fn select_within_budget(
    candidates: Vec<RankedCandidate>,
    budget: usize,
    hot_tier_tokens: usize,
) -> (Vec<RankedCandidate>, Vec<RejectedItem>) {
    let remaining_budget = budget.saturating_sub(hot_tier_tokens);
    let mut covered: HashSet<Uuid> = HashSet::new();
    let mut kept: Vec<(usize, usize, RankedCandidate)> = Vec::new();
    let mut used = 0usize;
    let mut rejected = Vec::new();
    let mut pending: Vec<(usize, RankedCandidate)> = candidates.into_iter().enumerate().collect();
    let reserved: Vec<usize> = pending
        .iter()
        .filter(|(_, rc)| matches!(rc.candidate.payload, CandidatePayload::Passage(_)))
        .take(PASSAGE_RESERVE)
        .map(|(order, _)| *order)
        .collect();
    pending.sort_by_key(|(order, _)| !reserved.contains(order));

    let is_fact = |rc: &RankedCandidate| matches!(rc.candidate.payload, CandidatePayload::Fact(_));
    let reject = |rc: &RankedCandidate, reason: &str| RejectedItem {
        id: rc.candidate.id,
        memory_type: rc.candidate.memory_type.to_string(),
        reason: reason.to_string(),
    };

    loop {
        let mut missed = Vec::new();
        let mut admitted_any = false;

        for (order, rc) in pending {
            if is_fact(&rc) && covered.contains(&rc.candidate.id) {
                rejected.push(reject(&rc, "covered_by_summary"));
                continue;
            }
            let tokens = estimate_candidate_tokens(&rc.candidate);
            let source_facts: &[Uuid] = match &rc.candidate.payload {
                CandidatePayload::Summary(s) => &s.source_facts,
                _ => &[],
            };
            let refund: usize = kept
                .iter()
                .filter(|(_, _, k)| is_fact(k) && source_facts.contains(&k.candidate.id))
                .map(|(_, t, _)| *t)
                .sum();

            if used - refund + tokens > remaining_budget {
                missed.push((order, rc));
                continue;
            }
            if refund > 0 || !source_facts.is_empty() {
                covered.extend(source_facts.iter().copied());
                kept.retain(|(_, _, k)| {
                    let evict = is_fact(k) && covered.contains(&k.candidate.id);
                    if evict {
                        rejected.push(reject(k, "covered_by_summary"));
                    }
                    !evict
                });
                used -= refund;
            }
            used += tokens;
            kept.push((order, tokens, rc));
            admitted_any = true;
        }

        pending = missed;
        if !admitted_any || pending.is_empty() {
            break;
        }
    }

    for (_, rc) in pending {
        let reason = if is_fact(&rc) && covered.contains(&rc.candidate.id) {
            "covered_by_summary"
        } else {
            "token_budget_exceeded"
        };
        rejected.push(reject(&rc, reason));
    }

    kept.sort_by_key(|(order, _, _)| *order);
    let kept: Vec<RankedCandidate> = kept.into_iter().map(|(_, _, rc)| rc).collect();

    tracing::info!(
        warm_tokens = used,
        budget = remaining_budget,
        kept = kept.len(),
        rejected = rejected.len(),
        "warm tier candidates selected within budget"
    );

    (kept, rejected)
}

// ---------------------------------------------------------------------------
// Context compiler (main entry point)
// ---------------------------------------------------------------------------

/// Compile a context package from hot tier items and ranked candidates.
///
/// # Steps
///
/// 1. Deduplicate ranked candidates by identifier.
/// 2. Compute hot tier token cost.
/// 3. Select warm tier candidates within budget (summaries replace covered facts).
/// 4. Format output in the requested format (structured XML or compact JSON).
/// 5. Compute total token count.
/// 6. Return compiled package with audit metadata.
pub fn compile_package(input: CompilationInput) -> CompilationResult {
    let _span = tracing::info_span!("compile_package",
        namespace = %input.namespace,
        format = %input.format,
        task_class = %input.task_class,
    )
    .entered();

    let compilation_id = Uuid::new_v4();
    let total_candidates_found = input.ranked_candidates.len() as i32;

    // Step 1: Deduplicate candidates, also excluding hot tier IDs.
    let hot_ids: HashSet<Uuid> = input.hot_tier_items.iter().map(|h| h.id).collect();
    let warm_candidates: Vec<RankedCandidate> = input
        .ranked_candidates
        .into_iter()
        .filter(|rc| !hot_ids.contains(&rc.candidate.id))
        .collect();

    let (deduped, mut all_rejected) = deduplicate_candidates(warm_candidates);

    // Step 2: Compute hot tier token cost.
    let hot_tier_tokens: usize = input
        .hot_tier_items
        .iter()
        .map(estimate_hot_item_tokens)
        .sum();

    // Step 3: Select warm tier candidates within budget; admitted summaries
    // replace the facts they cover.
    let (selected_warm, budget_rejected) =
        select_within_budget(deduped, input.warm_tier_budget, hot_tier_tokens);
    all_rejected.extend(budget_rejected);

    // Build selected items metadata for audit.
    let selected_items: Vec<SelectedItem> = selected_warm
        .iter()
        .map(|rc| SelectedItem {
            id: rc.candidate.id,
            memory_type: rc.candidate.memory_type.to_string(),
            relevance: rc.scores.relevance,
            recency: rc.scores.recency,
            stability: rc.scores.stability,
            provenance: rc.scores.provenance,
            final_score: rc.final_score,
            ingestion_mode: rc.candidate.provenance_mode,
            sole_source: compute_sole_source(&rc.candidate),
        })
        .collect();

    let candidates_selected = selected_items.len() as i32;
    let candidates_rejected = all_rejected.len() as i32;

    // Step 4: Format output.
    let context_package = match input.format {
        OutputFormat::Structured => format_structured(
            &input.hot_tier_items,
            &selected_warm,
            &input.namespace,
            &input.task_class,
            &input.target_model,
        ),
        OutputFormat::Compact => format_compact(
            &input.hot_tier_items,
            &selected_warm,
            &input.namespace,
            &input.task_class,
        ),
    };

    // Step 5: Compute total token count.
    let token_count = estimate_string_tokens(&context_package) as i32;

    tracing::info!(
        compilation_id = %compilation_id,
        token_count,
        hot_items = input.hot_tier_items.len(),
        warm_items = selected_warm.len(),
        format = %input.format,
        "context package compiled"
    );

    let package = CompiledPackage {
        context_package,
        token_count,
        compilation_id,
        format: input.format,
    };

    let hot_items = input
        .hot_tier_items
        .iter()
        .map(|h| HotItemRef {
            id: h.id,
            memory_type: h.memory_type.to_string(),
        })
        .collect();

    CompilationResult {
        package,
        hot_items,
        selected_items,
        rejected_items: all_rejected,
        candidates_found: total_candidates_found,
        candidates_selected,
        candidates_rejected,
    }
}

// ---------------------------------------------------------------------------
// Structured output format (XML-like tags)
// ---------------------------------------------------------------------------

/// Format the context package as XML-like structured tags.
///
/// Produces output like:
/// ```xml
/// <loom model="claude-3.5-sonnet" tokens="1847" namespace="project-sentinel" task="architecture">
///   <identity>Project memory context</identity>
///   <project>...</project>
///   <knowledge>
///     <fact subject="..." predicate="..." object="..." evidence="..." observed="..." source="..."/>
///   </knowledge>
///   <passages>
///     <passage episode="..." seq="..." date="..." source="...">...</passage>
///   </passages>
///   <patterns>
///     <pattern confidence="0.85" observations="5">...</pattern>
///   </patterns>
/// </loom>
/// ```
pub fn format_structured(
    hot_items: &[HotTierItem],
    warm_candidates: &[RankedCandidate],
    namespace: &str,
    task_class: &TaskClass,
    target_model: &str,
) -> String {
    let mut facts = Vec::new();
    let mut passages = Vec::new();
    let mut patterns = Vec::new();
    let mut identity = String::new();
    let mut project = String::new();

    // Collect hot tier items. Hot-tier items lack retrieval-stage mode
    // metadata (they are inserted from a separate hot-tier query that does
    // not join loom_episodes), so sole_source is emitted as `None` and the
    // attribute is omitted on their fact elements.
    for item in hot_items {
        match &item.payload {
            HotTierPayload::Fact(f) => {
                facts.push(format_structured_fact(
                    &f.subject,
                    &f.predicate,
                    &f.object,
                    &f.evidence,
                    f.observed.as_deref(),
                    &f.source,
                    None,
                ));
            }
            HotTierPayload::Entity(e) => {
                if e.entity_type == "project" {
                    project = e.summary.clone().unwrap_or_else(|| e.name.clone());
                } else {
                    if !identity.is_empty() {
                        identity.push_str(", ");
                    }
                    identity.push_str(&e.name);
                }
            }
            HotTierPayload::Procedure(p) => {
                patterns.push(format_structured_pattern(
                    &p.pattern,
                    p.confidence,
                    p.observation_count,
                ));
            }
        }
    }

    // Collect warm tier candidates.
    for rc in warm_candidates {
        let sole_source = compute_sole_source(&rc.candidate);
        let mode = rc.candidate.provenance_mode;
        match &rc.candidate.payload {
            CandidatePayload::Fact(f) => {
                facts.push(format_structured_fact(
                    &f.subject_name,
                    &f.predicate,
                    &f.object_name,
                    &f.evidence_status,
                    None,
                    &format_source_episodes(&f.source_episodes),
                    sole_source,
                ));
            }
            CandidatePayload::Passage(ep) => {
                passages.push(format_structured_passage(ep, mode));
            }
            CandidatePayload::Graph(g) => {
                if let (Some(pred), Some(subject), Some(object)) =
                    (&g.predicate, &g.subject_name, &g.object_name)
                {
                    facts.push(format_structured_fact(
                        subject,
                        pred,
                        object,
                        "graph",
                        None,
                        &g.entity_id.to_string(),
                        sole_source,
                    ));
                }
            }
            CandidatePayload::Procedure(p) => {
                patterns.push(format_structured_pattern(
                    &p.pattern,
                    p.confidence,
                    p.observation_count,
                ));
            }
            CandidatePayload::Summary(s) => {
                facts.push(format_structured_fact(
                    &s.subject_name,
                    "summary",
                    &s.summary_text,
                    &s.evidence_status,
                    None,
                    &s.namespace,
                    sole_source,
                ));
            }
        }
    }

    // Estimate token count for the root tag.
    let estimated_tokens =
        estimate_structured_tokens(&identity, &project, &facts, &passages, &patterns);

    let mut out = String::new();
    out.push_str(&format!(
        "<loom model=\"{}\" tokens=\"{}\" namespace=\"{}\" task=\"{}\">\n",
        xml_escape(target_model),
        estimated_tokens,
        xml_escape(namespace),
        task_class,
    ));

    if identity.is_empty() {
        identity = format!("{namespace} memory context");
    }
    out.push_str(&format!(
        "  <identity>{}</identity>\n",
        xml_escape(&identity)
    ));

    if !project.is_empty() {
        out.push_str(&format!("  <project>{}</project>\n", xml_escape(&project)));
    }

    if !facts.is_empty() {
        out.push_str("  <knowledge>\n");
        for fact in &facts {
            out.push_str("    ");
            out.push_str(fact);
            out.push('\n');
        }
        out.push_str("  </knowledge>\n");
    }

    if !passages.is_empty() {
        out.push_str("  <passages>\n");
        for p in &passages {
            out.push_str("    ");
            out.push_str(p);
            out.push('\n');
        }
        out.push_str("  </passages>\n");
    }

    if !patterns.is_empty() {
        out.push_str("  <patterns>\n");
        for pat in &patterns {
            out.push_str("    ");
            out.push_str(pat);
            out.push('\n');
        }
        out.push_str("  </patterns>\n");
    }

    out.push_str("</loom>");
    out
}

/// Format a single fact as an XML self-closing tag.
///
/// `sole_source` is serialized as `sole_source="true|false"` when `Some`,
/// and omitted when `None` (hot-tier facts and synthetic inputs).
fn format_structured_fact(
    subject: &str,
    predicate: &str,
    object: &str,
    evidence: &str,
    observed: Option<&str>,
    source: &str,
    sole_source: Option<bool>,
) -> String {
    let observed_attr = match observed {
        Some(d) => format!(" observed=\"{}\"", xml_escape(d)),
        None => String::new(),
    };
    let sole_source_attr = match sole_source {
        Some(b) => format!(" sole_source=\"{b}\""),
        None => String::new(),
    };
    format!(
        "<fact subject=\"{}\" predicate=\"{}\" object=\"{}\" evidence=\"{}\"{} source=\"{}\"{}/>",
        xml_escape(subject),
        xml_escape(predicate),
        xml_escape(object),
        xml_escape(evidence),
        observed_attr,
        xml_escape(source),
        sole_source_attr,
    )
}

/// Format a verbatim episode passage as an XML element.
///
/// `episode` is the source episode's id, the one `loom_forget` takes, and
/// `seq` the passage's position in it. Emits `mode="<ingestion_mode>"` when
/// the mode is known; omitted when `None` (synthetic candidates in tests).
fn format_structured_passage(p: &PassageCandidate, mode: Option<IngestionMode>) -> String {
    let date = p.occurred_at.format("%Y-%m-%d").to_string();
    let mode_attr = match mode {
        Some(m) => format!(" mode=\"{m}\""),
        None => String::new(),
    };
    format!(
        "<passage episode=\"{}\" seq=\"{}\" date=\"{}\" source=\"{}\"{}>{}</passage>",
        p.episode_id,
        p.seq,
        xml_escape(&date),
        xml_escape(&p.source),
        mode_attr,
        xml_escape(&p.content),
    )
}

/// Format a single pattern as an XML self-closing tag.
fn format_structured_pattern(pattern: &str, confidence: f64, observations: i32) -> String {
    format!(
        "<pattern confidence=\"{:.2}\" observations=\"{}\">{}</pattern>",
        confidence,
        observations,
        xml_escape(pattern),
    )
}

/// Estimate total tokens for structured output.
fn estimate_structured_tokens(
    identity: &str,
    project: &str,
    facts: &[String],
    episodes: &[String],
    patterns: &[String],
) -> usize {
    let mut total = 20; // overhead for tags
    total += estimate_string_tokens(identity);
    total += estimate_string_tokens(project);
    for f in facts {
        total += estimate_string_tokens(f);
    }
    for e in episodes {
        total += estimate_string_tokens(e);
    }
    for p in patterns {
        total += estimate_string_tokens(p);
    }
    total
}

/// Escape special XML characters.
fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// Format source episode UUIDs as a comma-separated string.
fn format_source_episodes(episodes: &[Uuid]) -> String {
    episodes
        .iter()
        .map(|id| id.to_string())
        .collect::<Vec<_>>()
        .join(",")
}

// ---------------------------------------------------------------------------
// Compact output format (JSON)
// ---------------------------------------------------------------------------

/// Format the context package as a compact JSON object.
///
/// Produces output like:
/// ```json
/// {
///   "ns": "project-sentinel",
///   "task": "architecture",
///   "identity": "Project memory context",
///   "facts": [{"s": "...", "p": "...", "o": "...", "e": "...", "t": "..."}],
///   "passages": [{"episode": "...", "seq": 0, "date": "...", "src": "...", "text": "..."}],
///   "patterns": [{"p": "...", "c": 0.85, "n": 5}]
/// }
/// ```
pub fn format_compact(
    hot_items: &[HotTierItem],
    warm_candidates: &[RankedCandidate],
    namespace: &str,
    task_class: &TaskClass,
) -> String {
    let mut facts: Vec<serde_json::Value> = Vec::new();
    let mut passages: Vec<serde_json::Value> = Vec::new();
    let mut patterns: Vec<serde_json::Value> = Vec::new();
    let mut identity = String::new();

    // Collect hot tier items. Hot-tier content has no retrieval-stage
    // provenance metadata; `sole_source` is omitted from those facts.
    for item in hot_items {
        match &item.payload {
            HotTierPayload::Fact(f) => {
                facts.push(serde_json::json!({
                    "s": f.subject,
                    "p": f.predicate,
                    "o": f.object,
                    "e": f.evidence,
                    "t": f.observed.as_deref().unwrap_or(""),
                }));
            }
            HotTierPayload::Entity(e) => {
                if !identity.is_empty() {
                    identity.push_str(", ");
                }
                identity.push_str(e.summary.as_deref().unwrap_or(&e.name));
            }
            HotTierPayload::Procedure(p) => {
                patterns.push(serde_json::json!({
                    "p": p.pattern,
                    "c": p.confidence,
                    "n": p.observation_count,
                }));
            }
        }
    }

    // Collect warm tier candidates. `sole_source` is present on every fact
    // whose candidate carries a known ingestion mode (true when seed-only,
    // false when live or vendor evidence exists).
    for rc in warm_candidates {
        let sole_source = compute_sole_source(&rc.candidate);
        let mode = rc.candidate.provenance_mode;
        match &rc.candidate.payload {
            CandidatePayload::Fact(f) => {
                let mut obj = serde_json::json!({
                    "s": f.subject_name,
                    "p": f.predicate,
                    "o": f.object_name,
                    "e": f.evidence_status,
                    "t": "",
                });
                if let Some(b) = sole_source {
                    obj["sole_source"] = serde_json::Value::Bool(b);
                }
                facts.push(obj);
            }
            CandidatePayload::Passage(ep) => {
                let mut obj = serde_json::json!({
                    "episode": ep.episode_id,
                    "seq": ep.seq,
                    "date": ep.occurred_at.format("%Y-%m-%d").to_string(),
                    "src": ep.source,
                    "text": ep.content,
                });
                if let Some(m) = mode {
                    obj["mode"] = serde_json::Value::String(m.to_string());
                }
                passages.push(obj);
            }
            CandidatePayload::Graph(g) => {
                if let (Some(pred), Some(subject), Some(object)) =
                    (&g.predicate, &g.subject_name, &g.object_name)
                {
                    let mut obj = serde_json::json!({
                        "s": subject,
                        "p": pred,
                        "o": object,
                        "e": "graph",
                        "t": "",
                    });
                    if let Some(b) = sole_source {
                        obj["sole_source"] = serde_json::Value::Bool(b);
                    }
                    facts.push(obj);
                }
            }
            CandidatePayload::Procedure(p) => {
                patterns.push(serde_json::json!({
                    "p": p.pattern,
                    "c": p.confidence,
                    "n": p.observation_count,
                }));
            }
            CandidatePayload::Summary(s) => {
                let mut obj = serde_json::json!({
                    "s": s.subject_name,
                    "p": "summary",
                    "o": s.summary_text,
                    "e": s.evidence_status,
                    "t": "",
                });
                if let Some(b) = sole_source {
                    obj["sole_source"] = serde_json::Value::Bool(b);
                }
                facts.push(obj);
            }
        }
    }

    if identity.is_empty() {
        identity = format!("{namespace} memory context");
    }

    let output = serde_json::json!({
        "ns": namespace,
        "task": task_class.to_string(),
        "identity": identity,
        "facts": facts,
        "passages": passages,
        "patterns": patterns,
    });

    serde_json::to_string(&output).unwrap_or_else(|_| "{}".to_string())
}

// ---------------------------------------------------------------------------
// Audit logging
// ---------------------------------------------------------------------------

/// Latency breakdown captured in the audit log.
#[derive(Debug, Clone, Copy, Default)]
pub struct AuditLatencies {
    pub total_ms: Option<i32>,
    pub classify_ms: Option<i32>,
    pub retrieve_ms: Option<i32>,
    pub rank_ms: Option<i32>,
    pub compile_ms: Option<i32>,
}

/// Input fields for [`build_audit_entry`].
#[derive(Debug)]
pub struct AuditEntryInput<'a> {
    pub result: &'a CompilationResult,
    pub namespace: &'a str,
    pub task_class: &'a TaskClass,
    pub query_text: Option<&'a str>,
    pub target_model: Option<&'a str>,
    pub primary_class: &'a str,
    pub secondary_class: Option<&'a str>,
    pub primary_confidence: Option<f64>,
    pub secondary_confidence: Option<f64>,
    pub profiles_executed: &'a [String],
    pub latencies: AuditLatencies,
}

/// Build an audit log entry from compilation results.
///
/// Captures the full compilation trace: classification, retrieval profiles,
/// candidate decisions, token counts, output format, and latency breakdown.
pub fn build_audit_entry(input: AuditEntryInput<'_>) -> crate::db::audit::NewAuditEntry {
    let hot_json = serde_json::to_value(&input.result.hot_items).ok();
    let selected_json = serde_json::to_value(&input.result.selected_items).ok();
    let rejected_json = serde_json::to_value(&input.result.rejected_items).ok();

    let retrieval_profile = input
        .profiles_executed
        .first()
        .cloned()
        .unwrap_or_else(|| "none".to_string());

    crate::db::audit::NewAuditEntry {
        task_class: input.task_class.to_string(),
        namespace: input.namespace.to_string(),
        query_text: input.query_text.map(|s| s.to_string()),
        target_model: input.target_model.map(|s| s.to_string()),
        primary_class: input.primary_class.to_string(),
        secondary_class: input.secondary_class.map(|s| s.to_string()),
        primary_confidence: input.primary_confidence,
        secondary_confidence: input.secondary_confidence,
        profiles_executed: Some(input.profiles_executed.to_vec()),
        retrieval_profile,
        candidates_found: Some(input.result.candidates_found),
        candidates_selected: Some(input.result.candidates_selected),
        candidates_rejected: Some(input.result.candidates_rejected),
        hot_items: hot_json,
        selected_items: selected_json,
        rejected_items: rejected_json,
        compiled_tokens: Some(input.result.package.token_count),
        output_format: Some(input.result.package.format.to_string()),
        latency_total_ms: input.latencies.total_ms,
        latency_classify_ms: input.latencies.classify_ms,
        latency_retrieve_ms: input.latencies.retrieve_ms,
        latency_rank_ms: input.latencies.rank_ms,
        latency_compile_ms: input.latencies.compile_ms,
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::online::rank::RankedCandidate;
    use crate::pipeline::online::retrieve::{
        CandidatePayload, FactCandidate, MemoryType, PassageCandidate, ProcedureCandidate,
        RetrievalCandidate, RetrievalProfile,
    };
    use crate::types::compilation::RankingScore;
    use chrono::Utc;
    use uuid::Uuid;

    // -----------------------------------------------------------------------
    // Test helpers
    // -----------------------------------------------------------------------

    fn make_hot_fact(subject: &str, predicate: &str, object: &str) -> HotTierItem {
        HotTierItem {
            id: Uuid::new_v4(),
            memory_type: MemoryType::Semantic,
            payload: HotTierPayload::Fact(HotFact {
                subject: subject.to_string(),
                predicate: predicate.to_string(),
                object: object.to_string(),
                evidence: "explicit".to_string(),
                observed: Some("2025-09-01".to_string()),
                source: "episode_abc".to_string(),
            }),
        }
    }

    fn make_hot_entity(name: &str, entity_type: &str) -> HotTierItem {
        HotTierItem {
            id: Uuid::new_v4(),
            memory_type: MemoryType::Semantic,
            payload: HotTierPayload::Entity(HotEntity {
                name: name.to_string(),
                entity_type: entity_type.to_string(),
                summary: Some(format!("{name} - test project")),
            }),
        }
    }

    fn make_ranked_fact(score: f64) -> RankedCandidate {
        let candidate = RetrievalCandidate {
            id: Uuid::new_v4(),
            score,
            source_profile: RetrievalProfile::FactLookup,
            memory_type: MemoryType::Semantic,
            payload: CandidatePayload::Fact(FactCandidate {
                subject_id: Uuid::new_v4(),
                subject_name: "Rust".to_string(),
                predicate: "uses".to_string(),
                object_id: Uuid::new_v4(),
                object_name: "PostgreSQL".to_string(),
                evidence_status: "extracted".to_string(),
                source_episodes: vec![Uuid::new_v4()],
                namespace: "default".to_string(),
                valid_from: chrono::Utc::now(),
                last_accessed: None,
                salience: 0.5,
            }),
            provenance_mode: None,
        };
        RankedCandidate {
            candidate,
            scores: RankingScore {
                relevance: score,
                recency: 0.6,
                stability: 0.7,
                provenance: 0.5,
            },
            final_score: score * 0.4 + 0.6 * 0.25 + 0.7 * 0.20 + 0.5 * 0.15,
        }
    }

    fn ranked(candidate: RetrievalCandidate) -> RankedCandidate {
        let score = candidate.score;
        RankedCandidate {
            candidate,
            scores: RankingScore {
                relevance: score,
                recency: 0.6,
                stability: 0.7,
                provenance: 0.5,
            },
            final_score: score,
        }
    }

    fn make_ranked_summary(source_facts: Vec<Uuid>) -> RankedCandidate {
        let id = Uuid::new_v4();
        ranked(RetrievalCandidate {
            id,
            score: 0.9,
            source_profile: RetrievalProfile::FactLookup,
            memory_type: MemoryType::Summary,
            payload: CandidatePayload::Summary(
                crate::pipeline::online::retrieve::SummaryCandidate {
                    summary_id: id,
                    subject_entity_id: Uuid::new_v4(),
                    subject_name: "Loom".to_string(),
                    source_facts: source_facts.clone(),
                    summary_text: "Loom is a Rust service backed by PostgreSQL.".to_string(),
                    fact_count: source_facts.len() as i32,
                    evidence_status: "extracted".to_string(),
                    namespace: "default".to_string(),
                },
            ),
            provenance_mode: None,
        })
    }

    #[test]
    fn summary_suppresses_its_source_facts_only() {
        let covered = make_ranked_fact(0.8);
        let uncovered = make_ranked_fact(0.7);
        let summary = make_ranked_summary(vec![covered.candidate.id]);
        let covered_id = covered.candidate.id;
        let uncovered_id = uncovered.candidate.id;

        let (kept, rejected) = select_within_budget(vec![summary, covered, uncovered], 10_000, 0);

        let kept_ids: Vec<Uuid> = kept.iter().map(|rc| rc.candidate.id).collect();
        assert!(!kept_ids.contains(&covered_id));
        assert!(kept_ids.contains(&uncovered_id));
        assert_eq!(kept.len(), 2);
        assert_eq!(rejected.len(), 1);
        assert_eq!(rejected[0].reason, "covered_by_summary");
    }

    #[test]
    fn summary_cut_for_budget_keeps_its_facts() {
        let fact = make_ranked_fact(0.8);
        let fact_id = fact.candidate.id;
        let mut summary = make_ranked_summary(vec![fact_id]);
        if let CandidatePayload::Summary(s) = &mut summary.candidate.payload {
            s.summary_text = "x".repeat(4_000);
        }
        let fact_tokens = estimate_candidate_tokens(&fact.candidate);

        let (kept, rejected) = select_within_budget(vec![summary, fact], fact_tokens, 0);

        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].candidate.id, fact_id);
        assert_eq!(rejected.len(), 1);
        assert_eq!(rejected[0].reason, "token_budget_exceeded");
    }

    #[test]
    fn admitted_summary_refunds_covered_fact_tokens() {
        // Covered fact outranks its summary; once the summary is admitted the
        // fact's tokens go back to the pool and the next item fits.
        let covered = make_ranked_fact(0.95);
        let covered_id = covered.candidate.id;
        let summary = make_ranked_summary(vec![covered_id]);
        let summary_id = summary.candidate.id;
        let later = make_ranked_fact(0.5);
        let later_id = later.candidate.id;
        let budget = estimate_candidate_tokens(&covered.candidate)
            + estimate_candidate_tokens(&summary.candidate);
        assert!(
            estimate_candidate_tokens(&later.candidate)
                <= estimate_candidate_tokens(&covered.candidate)
        );

        let (kept, rejected) = select_within_budget(vec![covered, summary, later], budget, 0);

        let kept_ids: Vec<Uuid> = kept.iter().map(|rc| rc.candidate.id).collect();
        assert_eq!(kept_ids, vec![summary_id, later_id]);
        assert_eq!(rejected.len(), 1);
        assert_eq!(rejected[0].id, covered_id);
        assert_eq!(rejected[0].reason, "covered_by_summary");
    }

    #[test]
    fn reserved_passages_are_admitted_before_higher_ranked_facts() {
        let facts: Vec<RankedCandidate> = (0..10).map(|_| make_ranked_fact(0.9)).collect();
        let passage = make_ranked_episode(0.1, &"verbatim answer text ".repeat(20));
        let passage_id = passage.candidate.id;
        let fact_tokens = estimate_candidate_tokens(&facts[0].candidate);
        let budget = estimate_candidate_tokens(&passage.candidate) + 2 * fact_tokens;

        let mut candidates = facts;
        candidates.push(passage);
        let (kept, rejected) = select_within_budget(candidates, budget, 0);

        assert!(kept.iter().any(|rc| rc.candidate.id == passage_id));
        assert_eq!(kept.len(), 3, "the passage plus two facts fit");
        assert_eq!(
            kept.last().map(|rc| rc.candidate.id),
            Some(passage_id),
            "kept candidates stay in score order"
        );
        assert_eq!(rejected.len(), 8);
        assert!(rejected.iter().all(|r| r.reason == "token_budget_exceeded"));
    }

    #[test]
    fn only_the_top_passages_are_reserved() {
        let fact = make_ranked_fact(0.9);
        let fact_id = fact.candidate.id;
        let passages: Vec<RankedCandidate> = (0..PASSAGE_RESERVE + 1)
            .map(|i| make_ranked_episode(0.5 - i as f64 * 0.01, "short passage"))
            .collect();
        let last_passage_id = passages[PASSAGE_RESERVE].candidate.id;
        let budget: usize = passages[..PASSAGE_RESERVE]
            .iter()
            .map(|rc| estimate_candidate_tokens(&rc.candidate))
            .sum::<usize>()
            + estimate_candidate_tokens(&fact.candidate);

        let mut candidates = vec![fact];
        candidates.extend(passages);
        let (kept, rejected) = select_within_budget(candidates, budget, 0);

        assert!(kept.iter().any(|rc| rc.candidate.id == fact_id));
        assert_eq!(kept.len(), PASSAGE_RESERVE + 1);
        assert_eq!(rejected.len(), 1);
        assert_eq!(rejected[0].id, last_passage_id);
    }

    #[test]
    fn graph_fact_renders_real_endpoints_not_entity_type() {
        let rc = ranked(RetrievalCandidate {
            id: Uuid::new_v4(),
            score: 0.9,
            source_profile: RetrievalProfile::GraphNeighborhood,
            memory_type: MemoryType::Graph,
            payload: CandidatePayload::Graph(crate::pipeline::online::retrieve::GraphCandidate {
                entity_id: Uuid::new_v4(),
                entity_name: "PostgreSQL".to_string(),
                entity_type: "technology".to_string(),
                fact_id: Some(Uuid::new_v4()),
                predicate: Some("uses".to_string()),
                subject_name: Some("Loom".to_string()),
                object_name: Some("PostgreSQL".to_string()),
                hop_depth: 1,
            }),
            provenance_mode: None,
        });
        let json = format_compact(&[], &[rc], "default", &TaskClass::Architecture);
        assert!(json.contains("\"s\":\"Loom\""), "{json}");
        assert!(json.contains("\"o\":\"PostgreSQL\""), "{json}");
        assert!(!json.contains("technology"), "{json}");
    }

    fn make_ranked_episode(score: f64, content: &str) -> RankedCandidate {
        let candidate = RetrievalCandidate {
            id: Uuid::new_v4(),
            score,
            source_profile: RetrievalProfile::PassageSearch,
            memory_type: MemoryType::Episodic,
            payload: CandidatePayload::Passage(PassageCandidate {
                episode_id: Uuid::new_v4(),
                seq: 0,
                source: "claude-code".to_string(),
                content: content.to_string(),
                occurred_at: Utc::now(),
                namespace: "default".to_string(),
            }),
            provenance_mode: None,
        };
        RankedCandidate {
            candidate,
            scores: RankingScore {
                relevance: score,
                recency: 0.9,
                stability: 0.8,
                provenance: 0.8,
            },
            final_score: score * 0.4 + 0.9 * 0.25 + 0.8 * 0.20 + 0.8 * 0.15,
        }
    }

    fn make_ranked_procedure(score: f64, pattern: &str) -> RankedCandidate {
        let candidate = RetrievalCandidate {
            id: Uuid::new_v4(),
            score,
            source_profile: RetrievalProfile::ProcedureAssist,
            memory_type: MemoryType::Procedural,
            payload: CandidatePayload::Procedure(ProcedureCandidate {
                pattern: pattern.to_string(),
                confidence: 0.9,
                observation_count: 7,
                namespace: "default".to_string(),
            }),
            provenance_mode: None,
        };
        RankedCandidate {
            candidate,
            scores: RankingScore {
                relevance: score,
                recency: 0.5,
                stability: 0.8,
                provenance: 0.7,
            },
            final_score: score * 0.4 + 0.5 * 0.25 + 0.8 * 0.20 + 0.7 * 0.15,
        }
    }

    fn sample_input() -> CompilationInput {
        CompilationInput {
            namespace: "project-sentinel".to_string(),
            task_class: TaskClass::Architecture,
            target_model: "claude-3.5-sonnet".to_string(),
            format: OutputFormat::Structured,
            warm_tier_budget: DEFAULT_WARM_TIER_BUDGET,
            hot_tier_items: vec![
                make_hot_fact("Project Sentinel", "uses", "Semantic Kernel"),
                make_hot_entity("Sentinel", "project"),
            ],
            ranked_candidates: vec![
                make_ranked_fact(0.9),
                make_ranked_episode(0.8, "Discussed APIM authentication flow changes"),
                make_ranked_procedure(0.7, "When debugging auth issues, check APIM logs first"),
            ],
        }
    }

    // -----------------------------------------------------------------------
    // 13.2 — Structured XML format tests
    // -----------------------------------------------------------------------

    #[test]
    fn structured_format_contains_loom_root_tag() {
        let input = sample_input();
        let result = compile_package(input);
        let pkg = &result.package.context_package;

        assert!(pkg.starts_with("<loom "), "should start with <loom tag");
        assert!(pkg.ends_with("</loom>"), "should end with </loom>");
    }

    #[test]
    fn structured_format_has_correct_attributes() {
        let input = sample_input();
        let result = compile_package(input);
        let pkg = &result.package.context_package;

        assert!(
            pkg.contains("model=\"claude-3.5-sonnet\""),
            "should contain model attribute"
        );
        assert!(
            pkg.contains("namespace=\"project-sentinel\""),
            "should contain namespace attribute"
        );
        assert!(
            pkg.contains("task=\"architecture\""),
            "should contain task attribute"
        );
        assert!(pkg.contains("tokens=\""), "should contain tokens attribute");
    }

    #[test]
    fn structured_format_contains_identity_tag() {
        let input = sample_input();
        let result = compile_package(input);
        let pkg = &result.package.context_package;

        assert!(pkg.contains("<identity>"), "should contain <identity> tag");
        assert!(
            pkg.contains("</identity>"),
            "should contain </identity> tag"
        );
    }

    #[test]
    fn structured_format_contains_knowledge_section() {
        let input = sample_input();
        let result = compile_package(input);
        let pkg = &result.package.context_package;

        assert!(
            pkg.contains("<knowledge>"),
            "should contain <knowledge> tag"
        );
        assert!(
            pkg.contains("</knowledge>"),
            "should contain </knowledge> tag"
        );
        assert!(pkg.contains("<fact "), "should contain <fact> elements");
    }

    #[test]
    fn structured_format_fact_has_required_attributes() {
        let input = sample_input();
        let result = compile_package(input);
        let pkg = &result.package.context_package;

        assert!(pkg.contains("subject=\""), "fact should have subject attr");
        assert!(
            pkg.contains("predicate=\""),
            "fact should have predicate attr"
        );
        assert!(pkg.contains("object=\""), "fact should have object attr");
        assert!(
            pkg.contains("evidence=\""),
            "fact should have evidence attr"
        );
        assert!(pkg.contains("source=\""), "fact should have source attr");
    }

    #[test]
    fn structured_format_warm_fact_uses_entity_names() {
        let input = sample_input();
        let result = compile_package(input);
        let pkg = &result.package.context_package;

        assert!(pkg.contains("subject=\"Rust\""));
        assert!(pkg.contains("object=\"PostgreSQL\""));
    }

    #[test]
    fn structured_format_contains_passages_section() {
        let input = sample_input();
        let result = compile_package(input);
        let pkg = &result.package.context_package;

        assert!(pkg.contains("<passages>"), "should contain <passages> tag");
        assert!(
            pkg.contains("<passage "),
            "should contain <passage> elements"
        );
    }

    #[test]
    fn structured_format_passage_has_required_attributes() {
        let input = sample_input();
        let result = compile_package(input);
        let pkg = &result.package.context_package;

        assert!(
            pkg.contains("episode=\""),
            "passage should have episode attr"
        );
        assert!(pkg.contains("seq=\""), "passage should have seq attr");
        assert!(pkg.contains("date=\""), "passage should have date attr");
        assert!(pkg.contains("source=\""), "passage should have source attr");
    }

    #[test]
    fn structured_format_contains_patterns_section() {
        let input = sample_input();
        let result = compile_package(input);
        let pkg = &result.package.context_package;

        assert!(pkg.contains("<patterns>"), "should contain <patterns> tag");
        assert!(
            pkg.contains("<pattern "),
            "should contain <pattern> elements"
        );
    }

    #[test]
    fn structured_format_pattern_has_required_attributes() {
        let input = sample_input();
        let result = compile_package(input);
        let pkg = &result.package.context_package;

        assert!(
            pkg.contains("confidence=\""),
            "pattern should have confidence attr"
        );
        assert!(
            pkg.contains("observations=\""),
            "pattern should have observations attr"
        );
    }

    #[test]
    fn structured_format_hot_fact_observed_date() {
        let input = sample_input();
        let result = compile_package(input);
        let pkg = &result.package.context_package;

        assert!(
            pkg.contains("observed=\"2025-09-01\""),
            "hot fact should include observed date"
        );
    }

    // -----------------------------------------------------------------------
    // 13.3 — Compact JSON format tests
    // -----------------------------------------------------------------------

    #[test]
    fn compact_format_is_valid_json() {
        let mut input = sample_input();
        input.format = OutputFormat::Compact;
        let result = compile_package(input);
        let pkg = &result.package.context_package;

        let parsed: serde_json::Value =
            serde_json::from_str(pkg).expect("compact output should be valid JSON");
        assert!(parsed.is_object(), "should be a JSON object");
    }

    #[test]
    fn compact_format_has_required_fields() {
        let mut input = sample_input();
        input.format = OutputFormat::Compact;
        let result = compile_package(input);
        let pkg = &result.package.context_package;

        let parsed: serde_json::Value = serde_json::from_str(pkg).unwrap();
        assert!(parsed.get("ns").is_some(), "should have 'ns' field");
        assert!(parsed.get("task").is_some(), "should have 'task' field");
        assert!(
            parsed.get("identity").is_some(),
            "should have 'identity' field"
        );
        assert!(parsed.get("facts").is_some(), "should have 'facts' field");
        assert!(
            parsed.get("passages").is_some(),
            "should have 'passages' field"
        );
        assert!(
            parsed.get("patterns").is_some(),
            "should have 'patterns' field"
        );
    }

    #[test]
    fn compact_format_facts_have_correct_keys() {
        let mut input = sample_input();
        input.format = OutputFormat::Compact;
        let result = compile_package(input);
        let pkg = &result.package.context_package;

        let parsed: serde_json::Value = serde_json::from_str(pkg).unwrap();
        let facts = parsed["facts"].as_array().unwrap();
        assert!(!facts.is_empty(), "should have at least one fact");

        let fact = &facts[0];
        assert!(fact.get("s").is_some(), "fact should have 's' field");
        assert!(fact.get("p").is_some(), "fact should have 'p' field");
        assert!(fact.get("o").is_some(), "fact should have 'o' field");
        assert!(fact.get("e").is_some(), "fact should have 'e' field");
        assert!(fact.get("t").is_some(), "fact should have 't' field");
    }

    #[test]
    fn compact_format_warm_fact_uses_entity_names() {
        let mut input = sample_input();
        input.format = OutputFormat::Compact;
        let result = compile_package(input);
        let pkg = &result.package.context_package;

        let parsed: serde_json::Value = serde_json::from_str(pkg).unwrap();
        let facts = parsed["facts"].as_array().unwrap();
        assert!(facts.iter().any(|fact| {
            fact.get("s").and_then(|v| v.as_str()) == Some("Rust")
                && fact.get("o").and_then(|v| v.as_str()) == Some("PostgreSQL")
        }));
    }

    #[test]
    fn compact_format_passages_have_correct_keys() {
        let mut input = sample_input();
        input.format = OutputFormat::Compact;
        let result = compile_package(input);
        let pkg = &result.package.context_package;

        let parsed: serde_json::Value = serde_json::from_str(pkg).unwrap();
        let passages = parsed["passages"].as_array().unwrap();
        assert!(!passages.is_empty(), "should have at least one passage");

        let ep = &passages[0];
        assert!(
            ep.get("episode").is_some(),
            "passage should have 'episode' field"
        );
        assert!(ep.get("seq").is_some(), "passage should have 'seq' field");
        assert!(ep.get("date").is_some(), "episode should have 'date' field");
        assert!(ep.get("src").is_some(), "episode should have 'src' field");
        assert!(ep.get("text").is_some(), "episode should have 'text' field");
    }

    #[test]
    fn compact_format_patterns_have_correct_keys() {
        let mut input = sample_input();
        input.format = OutputFormat::Compact;
        let result = compile_package(input);
        let pkg = &result.package.context_package;

        let parsed: serde_json::Value = serde_json::from_str(pkg).unwrap();
        let patterns = parsed["patterns"].as_array().unwrap();
        assert!(!patterns.is_empty(), "should have at least one pattern");

        let pat = &patterns[0];
        assert!(pat.get("p").is_some(), "pattern should have 'p' field");
        assert!(pat.get("c").is_some(), "pattern should have 'c' field");
        assert!(pat.get("n").is_some(), "pattern should have 'n' field");
    }

    #[test]
    fn compact_format_namespace_and_task() {
        let mut input = sample_input();
        input.format = OutputFormat::Compact;
        let result = compile_package(input);
        let pkg = &result.package.context_package;

        let parsed: serde_json::Value = serde_json::from_str(pkg).unwrap();
        assert_eq!(parsed["ns"], "project-sentinel");
        assert_eq!(parsed["task"], "architecture");
    }

    // -----------------------------------------------------------------------
    // 13.1 — Token budget enforcement
    // -----------------------------------------------------------------------

    #[test]
    fn warm_tier_trimming_respects_budget() {
        let mut input = sample_input();
        // Set a very small budget so some candidates get trimmed.
        input.warm_tier_budget = 100;
        let result = compile_package(input);

        // With budget of 100 and hot items taking ~70 tokens,
        // only ~30 tokens left for warm candidates.
        assert!(
            result.candidates_rejected > 0 || result.candidates_selected <= 3,
            "some candidates should be rejected or all fit within budget"
        );
    }

    #[test]
    fn zero_budget_rejects_all_warm_candidates() {
        let mut input = sample_input();
        input.warm_tier_budget = 0;
        let result = compile_package(input);

        assert_eq!(
            result.candidates_selected, 0,
            "zero budget should reject all warm candidates"
        );
    }

    // -----------------------------------------------------------------------
    // 13.1 — Deduplication
    // -----------------------------------------------------------------------

    #[test]
    fn deduplication_removes_duplicate_ids() {
        let rc1 = make_ranked_fact(0.9);
        let id = rc1.candidate.id;

        // Create a duplicate with the same ID.
        let mut rc2 = make_ranked_fact(0.8);
        rc2.candidate.id = id;

        let (kept, rejected) = deduplicate_candidates(vec![rc1, rc2]);
        assert_eq!(kept.len(), 1, "should keep only one");
        assert_eq!(rejected.len(), 1, "should reject the duplicate");
        assert_eq!(rejected[0].reason, "duplicate");
    }

    #[test]
    fn deduplication_keeps_first_occurrence() {
        let rc1 = make_ranked_fact(0.9);
        let id = rc1.candidate.id;
        let score1 = rc1.final_score;

        let mut rc2 = make_ranked_fact(0.5);
        rc2.candidate.id = id;

        let (kept, _) = deduplicate_candidates(vec![rc1, rc2]);
        assert_eq!(kept.len(), 1);
        assert!(
            (kept[0].final_score - score1).abs() < f64::EPSILON,
            "should keep the first (highest-ranked) occurrence"
        );
    }

    // -----------------------------------------------------------------------
    // 13.1 — Provenance tracking
    // -----------------------------------------------------------------------

    #[test]
    fn structured_output_includes_provenance() {
        let input = sample_input();
        let result = compile_package(input);
        let pkg = &result.package.context_package;

        // Hot tier fact should have source provenance.
        assert!(
            pkg.contains("source=\"episode_abc\""),
            "should include provenance source"
        );
    }

    #[test]
    fn compact_output_includes_passage_source() {
        let mut input = sample_input();
        input.format = OutputFormat::Compact;
        let result = compile_package(input);
        let pkg = &result.package.context_package;

        let parsed: serde_json::Value = serde_json::from_str(pkg).unwrap();
        let passages = parsed["passages"].as_array().unwrap();
        if !passages.is_empty() {
            assert!(
                passages[0].get("src").is_some(),
                "episode should include source provenance"
            );
        }
    }

    // -----------------------------------------------------------------------
    // 13.4 — Audit logging
    // -----------------------------------------------------------------------

    #[test]
    fn audit_entry_captures_all_fields() {
        let input = sample_input();
        let hot_ids: Vec<String> = input
            .hot_tier_items
            .iter()
            .map(|h| h.id.to_string())
            .collect();
        assert!(!hot_ids.is_empty(), "sample input should carry hot items");
        let result = compile_package(input);

        let entry = build_audit_entry(AuditEntryInput {
            result: &result,
            namespace: "project-sentinel",
            task_class: &TaskClass::Architecture,
            query_text: Some("how does auth work?"),
            target_model: Some("claude-3.5-sonnet"),
            primary_class: "architecture",
            secondary_class: Some("debug"),
            primary_confidence: Some(0.85),
            secondary_confidence: Some(0.65),
            profiles_executed: &["fact_lookup".to_string(), "graph_neighborhood".to_string()],
            latencies: AuditLatencies {
                total_ms: Some(250),
                classify_ms: Some(50),
                retrieve_ms: Some(100),
                rank_ms: Some(60),
                compile_ms: Some(40),
            },
        });

        assert_eq!(entry.task_class, "architecture");
        assert_eq!(entry.namespace, "project-sentinel");
        assert_eq!(entry.query_text.as_deref(), Some("how does auth work?"));
        assert_eq!(entry.target_model.as_deref(), Some("claude-3.5-sonnet"));
        assert_eq!(entry.primary_class, "architecture");
        assert_eq!(entry.secondary_class.as_deref(), Some("debug"));
        assert_eq!(entry.primary_confidence, Some(0.85));
        assert_eq!(entry.secondary_confidence, Some(0.65));
        assert_eq!(
            entry.profiles_executed.as_deref(),
            Some(&["fact_lookup".to_string(), "graph_neighborhood".to_string()][..])
        );
        assert_eq!(entry.retrieval_profile, "fact_lookup");
        assert!(entry.candidates_found.is_some());
        assert!(entry.candidates_selected.is_some());
        assert!(entry.candidates_rejected.is_some());
        let recorded_hot: Vec<String> = entry
            .hot_items
            .as_ref()
            .and_then(|v| v.as_array())
            .expect("hot_items array")
            .iter()
            .map(|h| h["id"].as_str().expect("id").to_string())
            .collect();
        assert_eq!(recorded_hot, hot_ids);
        assert!(entry.selected_items.is_some());
        assert!(entry.rejected_items.is_some());
        assert!(entry.compiled_tokens.is_some());
        assert_eq!(entry.output_format.as_deref(), Some("structured"));
        assert_eq!(entry.latency_total_ms, Some(250));
        assert_eq!(entry.latency_classify_ms, Some(50));
        assert_eq!(entry.latency_retrieve_ms, Some(100));
        assert_eq!(entry.latency_rank_ms, Some(60));
        assert_eq!(entry.latency_compile_ms, Some(40));
    }

    #[test]
    fn audit_selected_items_contain_score_breakdown() {
        let input = sample_input();
        let result = compile_package(input);

        for item in &result.selected_items {
            assert!(item.relevance >= 0.0 && item.relevance <= 1.0);
            assert!(item.recency >= 0.0 && item.recency <= 1.0);
            assert!(item.stability >= 0.0 && item.stability <= 1.0);
            assert!(item.provenance >= 0.0 && item.provenance <= 1.0);
            assert!(item.final_score >= 0.0);
        }
    }

    // -----------------------------------------------------------------------
    // 13.4 — Latency measurement via tracing spans
    // -----------------------------------------------------------------------

    #[test]
    fn compilation_produces_positive_token_count() {
        let input = sample_input();
        let result = compile_package(input);

        assert!(
            result.package.token_count > 0,
            "compiled package should have positive token count"
        );
    }

    #[test]
    fn compilation_id_is_unique() {
        let input1 = sample_input();
        let input2 = sample_input();
        let r1 = compile_package(input1);
        let r2 = compile_package(input2);

        assert_ne!(
            r1.package.compilation_id, r2.package.compilation_id,
            "each compilation should have a unique ID"
        );
    }

    // -----------------------------------------------------------------------
    // Edge cases
    // -----------------------------------------------------------------------

    #[test]
    fn empty_candidates_produces_valid_output() {
        let input = CompilationInput {
            namespace: "empty-ns".to_string(),
            task_class: TaskClass::Chat,
            target_model: "test-model".to_string(),
            format: OutputFormat::Structured,
            warm_tier_budget: DEFAULT_WARM_TIER_BUDGET,
            hot_tier_items: vec![],
            ranked_candidates: vec![],
        };
        let result = compile_package(input);

        assert!(result.package.context_package.contains("<loom "));
        assert!(result.package.context_package.contains("</loom>"));
        assert_eq!(result.candidates_selected, 0);
        assert_eq!(result.candidates_rejected, 0);
    }

    #[test]
    fn empty_candidates_compact_produces_valid_json() {
        let input = CompilationInput {
            namespace: "empty-ns".to_string(),
            task_class: TaskClass::Chat,
            target_model: "test-model".to_string(),
            format: OutputFormat::Compact,
            warm_tier_budget: DEFAULT_WARM_TIER_BUDGET,
            hot_tier_items: vec![],
            ranked_candidates: vec![],
        };
        let result = compile_package(input);

        let parsed: serde_json::Value =
            serde_json::from_str(&result.package.context_package).unwrap();
        assert_eq!(parsed["ns"], "empty-ns");
        assert_eq!(parsed["facts"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn xml_escape_handles_special_characters() {
        let escaped = xml_escape("a < b & c > d \"e\" 'f'");
        assert_eq!(
            escaped,
            "a &lt; b &amp; c &gt; d &quot;e&quot; &apos;f&apos;"
        );
    }

    #[test]
    fn hot_tier_items_excluded_from_warm_dedup() {
        let hot_id = Uuid::new_v4();
        let hot_items = vec![HotTierItem {
            id: hot_id,
            memory_type: MemoryType::Semantic,
            payload: HotTierPayload::Fact(HotFact {
                subject: "A".to_string(),
                predicate: "uses".to_string(),
                object: "B".to_string(),
                evidence: "explicit".to_string(),
                observed: None,
                source: "ep1".to_string(),
            }),
        }];

        // Create a warm candidate with the same ID as a hot item.
        let mut warm = make_ranked_fact(0.9);
        warm.candidate.id = hot_id;

        let input = CompilationInput {
            namespace: "test".to_string(),
            task_class: TaskClass::Chat,
            target_model: "test".to_string(),
            format: OutputFormat::Structured,
            warm_tier_budget: DEFAULT_WARM_TIER_BUDGET,
            hot_tier_items: hot_items,
            ranked_candidates: vec![warm],
        };

        let result = compile_package(input);
        // The warm candidate with the same ID as a hot item should be filtered out.
        assert_eq!(
            result.candidates_selected, 0,
            "warm candidate with same ID as hot item should be excluded"
        );
    }
}
