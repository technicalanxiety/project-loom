//! Four-dimension ranking and trimming for the online pipeline.
//!
//! Scores each weighted candidate on four interpretable dimensions and
//! computes a composite score for final ordering:
//!
//! | Dimension     | Weight | Basis                                                |
//! |---------------|--------|------------------------------------------------------|
//! | **Relevance** | 0.40   | Weight-modified similarity score from retrieval       |
//! | **Recency**   | 0.25   | Time-based decay from `occurred_at`; for facts, the later of `valid_from` and `last_accessed` |
//! | **Stability** | 0.20   | Non-superseded status, evidence authority, salience   |
//! | **Provenance**| 0.15   | Source episode count, evidence status authority       |
//!
//! Each dimension is scored in `[0.0, 1.0]`. The final composite score is:
//!
//! ```text
//! final = relevance × 0.40 + recency × 0.25 + stability × 0.20 + provenance × 0.15
//! ```
//!
//! Candidates are sorted by final score descending.
//!
//! # Pipeline Position
//!
//! ```text
//! loom_think → classify → namespace → retrieve → weight → **rank** → compile
//! ```

use chrono::Utc;

use crate::pipeline::online::retrieve::{CandidatePayload, RetrievalCandidate};
use crate::pipeline::online::weight::WeightedCandidate;
use crate::types::compilation::RankingScore;

// ---------------------------------------------------------------------------
// Dimension weights (constants)
// ---------------------------------------------------------------------------

/// Weight for the relevance dimension.
pub const RELEVANCE_WEIGHT: f64 = 0.40;
/// Weight for the recency dimension.
pub const RECENCY_WEIGHT: f64 = 0.25;
/// Weight for the stability dimension.
pub const STABILITY_WEIGHT: f64 = 0.20;
/// Weight for the provenance dimension.
pub const PROVENANCE_WEIGHT: f64 = 0.15;

/// Recency half-life in days for ranking decay.
const RECENCY_HALF_LIFE_DAYS: f64 = 30.0;

// ---------------------------------------------------------------------------
// Ranked candidate
// ---------------------------------------------------------------------------

/// A candidate with its four-dimension score breakdown and composite score.
#[derive(Debug, Clone)]
pub struct RankedCandidate {
    /// The original retrieval candidate.
    pub candidate: RetrievalCandidate,
    /// Per-dimension score breakdown.
    pub scores: RankingScore,
    /// Composite final score.
    pub final_score: f64,
}

// ---------------------------------------------------------------------------
// Evidence status authority ordering
// ---------------------------------------------------------------------------

/// Return an authority score in `[0.0, 1.0]` for an evidence status string.
///
/// Higher values indicate more authoritative evidence:
/// - `user_asserted` → 1.0
/// - `observed` → 0.8
/// - `extracted` → 0.6
/// - `inferred` → 0.4
/// - `promoted` → 0.7
/// - `deprecated` → 0.2
/// - `superseded` → 0.1
///
/// Unknown statuses default to 0.5.
pub fn evidence_authority(status: &str) -> f64 {
    match status {
        "user_asserted" => 1.0,
        "observed" => 0.8,
        "promoted" => 0.7,
        "extracted" => 0.6,
        "inferred" => 0.4,
        "deprecated" => 0.2,
        "superseded" => 0.1,
        _ => 0.5,
    }
}

// ---------------------------------------------------------------------------
// Dimension scorers
// ---------------------------------------------------------------------------

/// Score the **relevance** dimension for a candidate.
///
/// Uses the weight-modified score from the weighting stage. The score is
/// already in `[0.0, 1.0]` after weight application.
///
/// For summaries, applies a compression bonus based on fact coverage:
/// summaries covering N facts get an additional `log2(N) * 0.1` to their
/// relevance score, reflecting their information density.
pub fn score_relevance(weighted: &WeightedCandidate) -> f64 {
    let base_score = weighted.weighted_score.clamp(0.0, 1.0);

    // Apply compression bonus for summaries
    if let CandidatePayload::Summary(summary) = &weighted.candidate.payload {
        use crate::pipeline::online::weight::apply_compression_bonus;
        apply_compression_bonus(base_score, summary.fact_count).clamp(0.0, 1.0)
    } else {
        base_score
    }
}

/// Score the **recency** dimension for a candidate.
///
/// Uses exponential decay based on the candidate's timestamp:
/// - Episodes: `occurred_at`
/// - Facts: the later of `valid_from` and `last_accessed` (last selection or
///   restatement), so a fact in use stays fresh (ADR-013)
/// - Graph: hop-based (closer hops are more "recent" in traversal terms)
/// - Procedures: `last_observed` (approximated)
///
/// Recent items score close to 1.0; items older than the half-life score
/// below 0.5.
pub fn score_recency(candidate: &RetrievalCandidate) -> f64 {
    let now = Utc::now();

    match &candidate.payload {
        CandidatePayload::Passage(ep) => {
            let age_days = (now - ep.occurred_at).num_hours().max(0) as f64 / 24.0;
            compute_recency_decay(age_days)
        }
        CandidatePayload::Fact(f) => {
            let touched = f
                .last_accessed
                .map_or(f.valid_from, |a| a.max(f.valid_from));
            let age_days = (now - touched).num_hours().max(0) as f64 / 24.0;
            compute_recency_decay(age_days)
        }
        CandidatePayload::Graph(g) => {
            // Graph candidates: closer hops are more relevant.
            match g.hop_depth {
                0 | 1 => 0.8,
                2 => 0.6,
                _ => 0.4,
            }
        }
        CandidatePayload::Procedure(_) => {
            // Procedures are long-lived patterns; moderate recency.
            0.5
        }
        CandidatePayload::Summary(_) => {
            // Summaries are derived artifacts; give them moderate recency
            // (they're refreshed when their source facts change).
            0.6
        }
    }
}

/// Compute exponential recency decay.
///
/// Returns a value in `[0.0, 1.0]` where recent items (age ≈ 0) score
/// close to 1.0 and items older than the half-life score below 0.5.
fn compute_recency_decay(age_days: f64) -> f64 {
    let decay = (-age_days * (2.0_f64.ln()) / RECENCY_HALF_LIFE_DAYS).exp();
    decay.clamp(0.0, 1.0)
}

/// Score the **stability** dimension for a candidate.
///
/// Considers:
/// - Whether the item is current (non-superseded): base 0.5 if current
/// - Evidence status authority: contributes up to 0.3
/// - Salience score: contributes up to 0.2 (default 0.5 if unknown)
pub fn score_stability(candidate: &RetrievalCandidate) -> f64 {
    match &candidate.payload {
        CandidatePayload::Fact(f) => {
            // Non-superseded facts get a base stability.
            let is_current = f.evidence_status != "superseded" && f.evidence_status != "deprecated";
            let base = if is_current { 0.5 } else { 0.1 };
            let authority = evidence_authority(&f.evidence_status) * 0.3;
            let salience = f.salience.clamp(0.0, 1.0) * 0.2;
            (base + authority + salience).clamp(0.0, 1.0)
        }
        CandidatePayload::Passage(_) => {
            // Episodes are immutable evidence — high stability.
            0.8
        }
        CandidatePayload::Graph(g) => {
            // Graph results: stability based on hop depth (closer = more stable).
            match g.hop_depth {
                0 | 1 => 0.7,
                2 => 0.5,
                _ => 0.3,
            }
        }
        CandidatePayload::Procedure(p) => {
            // Procedures: stability based on confidence and observation count.
            let confidence_component = p.confidence * 0.5;
            let observation_component = (p.observation_count as f64 / 10.0).min(1.0) * 0.5;
            (confidence_component + observation_component).clamp(0.0, 1.0)
        }
        CandidatePayload::Summary(s) => {
            // Summaries: stability based on evidence status and fact coverage.
            let authority = evidence_authority(&s.evidence_status) * 0.6;
            // More facts = more stable (higher coverage)
            let coverage = (s.fact_count as f64 / 10.0).min(1.0) * 0.4;
            (authority + coverage).clamp(0.0, 1.0)
        }
    }
}

/// Score the **provenance** dimension for a candidate.
///
/// Combines two inputs:
///
/// 1. A base score from the candidate's intrinsic evidence (source episode
///    count for facts, confidence/observation count for procedures, etc.).
/// 2. An ingestion-mode coefficient per ADR 004:
///    - `live_mcp_capture`: 1.0 (ground truth)
///    - `user_authored_seed`: 0.8
///    - `vendor_import`: 0.6 (acknowledged as potentially incomplete)
///
/// When the candidate has no `provenance_mode` (test fixtures, synthetic
/// candidates), the coefficient defaults to 1.0 so the intrinsic score is
/// returned unchanged. Real-data candidates populated by the retrieval
/// stage always carry a mode.
///
/// The coefficient multiplies the base score so an otherwise-equal fact
/// supported only by seed content ranks below one supported by live capture.
pub fn score_provenance(candidate: &RetrievalCandidate) -> f64 {
    let base = score_provenance_base(candidate);
    let coefficient = candidate
        .provenance_mode
        .map(|m| m.provenance_coefficient())
        .unwrap_or(1.0);
    (base * coefficient).clamp(0.0, 1.0)
}

/// Intrinsic provenance score before the ingestion-mode coefficient.
///
/// Kept separate so tests and audit tooling can inspect the base score in
/// isolation from the mode multiplier.
fn score_provenance_base(candidate: &RetrievalCandidate) -> f64 {
    match &candidate.payload {
        CandidatePayload::Fact(f) => {
            // Source episode count: normalize to [0, 1] (cap at 5 episodes).
            let episode_score = (f.source_episodes.len() as f64 / 5.0).min(1.0) * 0.5;
            let authority = evidence_authority(&f.evidence_status) * 0.5;
            (episode_score + authority).clamp(0.0, 1.0)
        }
        CandidatePayload::Passage(_) => {
            // Episodes are primary evidence — high provenance.
            0.8
        }
        CandidatePayload::Graph(_) => {
            // Graph results: moderate provenance (derived from facts).
            0.5
        }
        CandidatePayload::Procedure(p) => {
            // Procedures: provenance based on observation count.
            let obs_score = (p.observation_count as f64 / 10.0).min(1.0) * 0.6;
            let confidence_score = p.confidence * 0.4;
            (obs_score + confidence_score).clamp(0.0, 1.0)
        }
        CandidatePayload::Summary(s) => {
            // Summaries: provenance based on fact coverage and evidence status.
            // Higher fact count = more robust generalization
            let coverage_score = (s.fact_count as f64 / 10.0).min(1.0) * 0.6;
            let authority = evidence_authority(&s.evidence_status) * 0.4;
            (coverage_score + authority).clamp(0.0, 1.0)
        }
    }
}

// ---------------------------------------------------------------------------
// Composite ranking
// ---------------------------------------------------------------------------

/// Compute the composite final score from four dimension scores.
///
/// ```text
/// final = relevance × 0.40 + recency × 0.25 + stability × 0.20 + provenance × 0.15
/// ```
pub fn compute_final_score(scores: &RankingScore) -> f64 {
    scores.relevance * RELEVANCE_WEIGHT
        + scores.recency * RECENCY_WEIGHT
        + scores.stability * STABILITY_WEIGHT
        + scores.provenance * PROVENANCE_WEIGHT
}

/// Rank a list of weighted candidates using the four-dimension scoring model.
///
/// Computes relevance, recency, stability, and provenance scores for each
/// candidate, combines them into a composite score, and sorts descending.
///
/// Returns a list of [`RankedCandidate`] sorted by `final_score` descending.
#[tracing::instrument(skip(weighted), fields(stage = "rank", candidate_count = weighted.len()))]
pub fn rank_candidates(weighted: Vec<WeightedCandidate>) -> Vec<RankedCandidate> {
    let mut ranked: Vec<RankedCandidate> = weighted
        .into_iter()
        .map(|wc| {
            let relevance = score_relevance(&wc);
            let recency = score_recency(&wc.candidate);
            let stability = score_stability(&wc.candidate);
            let provenance = score_provenance(&wc.candidate);

            let scores = RankingScore {
                relevance,
                recency,
                stability,
                provenance,
            };

            let final_score = compute_final_score(&scores);

            RankedCandidate {
                candidate: wc.candidate,
                scores,
                final_score,
            }
        })
        .collect();

    // Sort by final score descending.
    ranked.sort_by(|a, b| {
        b.final_score
            .partial_cmp(&a.final_score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    tracing::info!(
        ranked_count = ranked.len(),
        top_score = ranked.first().map(|r| r.final_score).unwrap_or(0.0),
        "candidates ranked by four-dimension scoring"
    );

    ranked
}

/// Trim ranked candidates to fit within a token budget.
///
/// Estimates token count per candidate and removes lowest-ranked candidates
/// until the total fits within the budget. Returns the trimmed list.
pub fn trim_to_budget(ranked: Vec<RankedCandidate>, token_budget: usize) -> Vec<RankedCandidate> {
    // Simple token estimation: ~50 tokens per fact, ~100 per episode,
    // ~30 per graph result, ~40 per procedure.
    let mut total_tokens = 0usize;
    let mut trimmed = Vec::new();

    for candidate in ranked {
        let estimated_tokens = estimate_tokens(&candidate.candidate);
        if total_tokens + estimated_tokens <= token_budget {
            total_tokens += estimated_tokens;
            trimmed.push(candidate);
        } else {
            tracing::debug!(
                candidate_id = %candidate.candidate.id,
                final_score = candidate.final_score,
                estimated_tokens,
                total_tokens,
                token_budget,
                "candidate trimmed to fit token budget"
            );
        }
    }

    tracing::info!(
        total_tokens,
        token_budget,
        candidates_kept = trimmed.len(),
        "ranked candidates trimmed to token budget"
    );

    trimmed
}

/// Estimate the token count for a candidate based on its memory type.
fn estimate_tokens(candidate: &RetrievalCandidate) -> usize {
    match &candidate.payload {
        CandidatePayload::Fact(_) => 50,
        CandidatePayload::Passage(ep) => {
            // Rough estimate: 1 token per 4 characters.
            (ep.content.len() / 4).clamp(20, 200)
        }
        CandidatePayload::Graph(_) => 30,
        CandidatePayload::Procedure(_) => 40,
        CandidatePayload::Summary(s) => {
            // Rough estimate: 1 token per 4 characters, clamped to [50, 300].
            (s.summary_text.len() / 4).clamp(50, 300)
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::online::retrieve::{
        CandidatePayload, FactCandidate, MemoryType, PassageCandidate, ProcedureCandidate,
        RetrievalCandidate, RetrievalProfile,
    };
    use crate::pipeline::online::weight::WeightedCandidate;
    use crate::types::compilation::RankingScore;
    use chrono::Utc;
    use uuid::Uuid;

    /// Helper to create a weighted candidate with given parameters.
    fn make_weighted_fact(
        score: f64,
        weight: f64,
        evidence_status: &str,
        source_episode_count: usize,
    ) -> WeightedCandidate {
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
                evidence_status: evidence_status.to_string(),
                source_episodes: (0..source_episode_count).map(|_| Uuid::new_v4()).collect(),
                namespace: "default".to_string(),
                valid_from: chrono::Utc::now(),
                last_accessed: None,
                salience: 0.5,
            }),
            provenance_mode: None,
        };
        WeightedCandidate {
            candidate,
            weight,
            weighted_score: score * weight,
        }
    }

    fn make_weighted_episode(
        score: f64,
        weight: f64,
        occurred_at: chrono::DateTime<Utc>,
    ) -> WeightedCandidate {
        let candidate = RetrievalCandidate {
            id: Uuid::new_v4(),
            score,
            source_profile: RetrievalProfile::PassageSearch,
            memory_type: MemoryType::Episodic,
            payload: CandidatePayload::Passage(PassageCandidate {
                episode_id: Uuid::new_v4(),
                seq: 0,
                source: "test".to_string(),
                content: "test content for episode".to_string(),
                occurred_at,
                namespace: "default".to_string(),
            }),
            provenance_mode: None,
        };
        WeightedCandidate {
            candidate,
            weight,
            weighted_score: score * weight,
        }
    }

    fn make_weighted_procedure(
        score: f64,
        weight: f64,
        confidence: f64,
        observation_count: i32,
    ) -> WeightedCandidate {
        let candidate = RetrievalCandidate {
            id: Uuid::new_v4(),
            score,
            source_profile: RetrievalProfile::ProcedureAssist,
            memory_type: MemoryType::Procedural,
            payload: CandidatePayload::Procedure(ProcedureCandidate {
                pattern: "test pattern".to_string(),
                confidence,
                observation_count,
                namespace: "default".to_string(),
            }),
            provenance_mode: None,
        };
        WeightedCandidate {
            candidate,
            weight,
            weighted_score: score * weight,
        }
    }

    #[test]
    fn composite_score_formula_is_correct() {
        let scores = RankingScore {
            relevance: 0.8,
            recency: 0.6,
            stability: 0.7,
            provenance: 0.5,
        };
        let expected = 0.8 * 0.40 + 0.6 * 0.25 + 0.7 * 0.20 + 0.5 * 0.15;
        let actual = compute_final_score(&scores);
        assert!(
            (actual - expected).abs() < 1e-10,
            "expected {expected}, got {actual}"
        );
    }

    #[test]
    fn composite_score_matches_ranking_score_composite() {
        let scores = RankingScore {
            relevance: 0.9,
            recency: 0.4,
            stability: 0.6,
            provenance: 0.8,
        };
        let from_fn = compute_final_score(&scores);
        let from_method = scores.composite();
        assert!(
            (from_fn - from_method).abs() < 1e-10,
            "compute_final_score and RankingScore::composite should agree"
        );
    }

    #[test]
    fn rank_candidates_sorts_descending() {
        let candidates = vec![
            make_weighted_fact(0.3, 1.0, "extracted", 1),
            make_weighted_fact(0.9, 1.0, "user_asserted", 3),
            make_weighted_fact(0.6, 1.0, "observed", 2),
        ];

        let ranked = rank_candidates(candidates);

        for i in 1..ranked.len() {
            assert!(
                ranked[i - 1].final_score >= ranked[i].final_score,
                "candidates should be sorted descending: {} >= {}",
                ranked[i - 1].final_score,
                ranked[i].final_score
            );
        }
    }

    #[test]
    fn evidence_authority_ordering() {
        assert!(evidence_authority("user_asserted") > evidence_authority("observed"));
        assert!(evidence_authority("observed") > evidence_authority("extracted"));
        assert!(evidence_authority("extracted") > evidence_authority("inferred"));
        assert!(evidence_authority("inferred") > evidence_authority("deprecated"));
        assert!(evidence_authority("deprecated") > evidence_authority("superseded"));
    }

    #[test]
    fn recency_decay_recent_is_high() {
        let decay = compute_recency_decay(0.0);
        assert!(
            (decay - 1.0).abs() < 1e-10,
            "zero-age should have decay 1.0"
        );
    }

    #[test]
    fn recency_decay_old_is_low() {
        let decay = compute_recency_decay(90.0);
        assert!(
            decay < 0.2,
            "90-day-old item should have low recency: {decay}"
        );
    }

    #[test]
    fn recency_decay_at_half_life() {
        let decay = compute_recency_decay(RECENCY_HALF_LIFE_DAYS);
        assert!(
            (decay - 0.5).abs() < 0.01,
            "at half-life, decay should be ~0.5: {decay}"
        );
    }

    fn fact_with(
        valid_from_days_ago: i64,
        accessed_days_ago: Option<i64>,
        salience: f64,
    ) -> RetrievalCandidate {
        let mut wc = make_weighted_fact(0.8, 1.0, "extracted", 1);
        if let CandidatePayload::Fact(f) = &mut wc.candidate.payload {
            f.valid_from = Utc::now() - chrono::Duration::days(valid_from_days_ago);
            f.last_accessed = accessed_days_ago.map(|d| Utc::now() - chrono::Duration::days(d));
            f.salience = salience;
        }
        wc.candidate
    }

    #[test]
    fn fact_recency_decays_from_valid_from() {
        let fresh = score_recency(&fact_with(0, None, 0.5));
        let at_half_life = score_recency(&fact_with(30, None, 0.5));
        let old = score_recency(&fact_with(120, None, 0.5));
        assert!(fresh > 0.99, "{fresh}");
        assert!((at_half_life - 0.5).abs() < 0.01, "{at_half_life}");
        assert!(old < 0.1, "{old}");
    }

    #[test]
    fn fact_recency_uses_later_of_valid_from_and_last_access() {
        let old_but_used = score_recency(&fact_with(120, Some(1), 0.5));
        assert!(old_but_used > 0.95, "{old_but_used}");
        // An access recorded before valid_from cannot age the fact.
        let stale_access = score_recency(&fact_with(0, Some(60), 0.5));
        assert!(stale_access > 0.99, "{stale_access}");
    }

    #[test]
    fn fact_stability_follows_salience() {
        let low = score_stability(&fact_with(0, None, 0.0));
        let high = score_stability(&fact_with(0, None, 1.0));
        assert!((high - low - 0.2).abs() < 1e-9, "low={low} high={high}");
    }

    #[test]
    fn score_relevance_clamps_to_unit() {
        let wc = make_weighted_fact(1.5, 1.0, "extracted", 1);
        let rel = score_relevance(&wc);
        assert!(rel <= 1.0, "relevance should be clamped to 1.0");
    }

    #[test]
    fn score_stability_superseded_is_low() {
        let wc = make_weighted_fact(0.8, 1.0, "superseded", 1);
        let stab = score_stability(&wc.candidate);
        assert!(
            stab < 0.5,
            "superseded facts should have low stability: {stab}"
        );
    }

    #[test]
    fn score_provenance_more_episodes_is_higher() {
        let wc1 = make_weighted_fact(0.8, 1.0, "extracted", 1);
        let wc5 = make_weighted_fact(0.8, 1.0, "extracted", 5);
        let p1 = score_provenance(&wc1.candidate);
        let p5 = score_provenance(&wc5.candidate);
        assert!(
            p5 > p1,
            "more source episodes should increase provenance: {p5} > {p1}"
        );
    }

    #[test]
    fn trim_to_budget_respects_limit() {
        let candidates = vec![
            make_weighted_fact(0.9, 1.0, "extracted", 1),
            make_weighted_fact(0.8, 1.0, "extracted", 1),
            make_weighted_fact(0.7, 1.0, "extracted", 1),
            make_weighted_fact(0.6, 1.0, "extracted", 1),
        ];

        let ranked = rank_candidates(candidates);
        // Each fact is ~50 tokens, so budget of 120 should keep ~2.
        let trimmed = trim_to_budget(ranked, 120);
        assert!(
            trimmed.len() <= 3,
            "should trim to fit budget: got {} candidates",
            trimmed.len()
        );
    }

    #[test]
    fn empty_candidates_ranks_to_empty() {
        let ranked = rank_candidates(vec![]);
        assert!(ranked.is_empty());
    }

    #[test]
    fn four_dimension_score_with_known_inputs() {
        let scores = RankingScore {
            relevance: 1.0,
            recency: 1.0,
            stability: 1.0,
            provenance: 1.0,
        };
        let final_score = compute_final_score(&scores);
        let expected = 0.40 + 0.25 + 0.20 + 0.15;
        assert!(
            (final_score - expected).abs() < 1e-10,
            "all-1.0 scores should sum to {expected}, got {final_score}"
        );
    }

    #[test]
    fn four_dimension_score_all_zero() {
        let scores = RankingScore {
            relevance: 0.0,
            recency: 0.0,
            stability: 0.0,
            provenance: 0.0,
        };
        let final_score = compute_final_score(&scores);
        assert!(
            final_score.abs() < 1e-10,
            "all-0.0 scores should sum to 0.0, got {final_score}"
        );
    }

    #[test]
    fn episode_recency_recent_scores_high() {
        let now = Utc::now();
        let wc = make_weighted_episode(0.8, 1.0, now);
        let recency = score_recency(&wc.candidate);
        assert!(
            recency > 0.9,
            "just-now episode should have high recency: {recency}"
        );
    }

    #[test]
    fn procedure_stability_high_confidence() {
        let wc = make_weighted_procedure(0.8, 1.0, 0.95, 10);
        let stab = score_stability(&wc.candidate);
        assert!(
            stab > 0.7,
            "high-confidence, high-observation procedure should have high stability: {stab}"
        );
    }
}
