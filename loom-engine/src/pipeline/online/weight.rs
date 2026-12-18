//! Memory weight modifiers per task class.
//!
//! Applies task-specific weights to candidate relevance scores based on the
//! active [`TaskClass`]. Each (task class, memory type) pair has a weight
//! in `[0.0, 1.0]`. A weight of `0.0` means **hard exclusion** — the
//! candidate is removed from the list entirely.
//!
//! # Pipeline Position
//!
//! ```text
//! loom_think → classify → namespace → retrieve → **weight** → rank → compile
//! ```

use crate::pipeline::online::retrieve::{MemoryType, RetrievalCandidate};
use crate::types::classification::TaskClass;

// ---------------------------------------------------------------------------
// Weight matrix
// ---------------------------------------------------------------------------

/// Memory weights for a given task class.
///
/// Tuple order: `(episodic, semantic, procedural, summary)`.
/// Graph candidates are treated as semantic for weighting purposes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MemoryWeights {
    /// Weight for episodic memory (raw episodes).
    pub episodic: f64,
    /// Weight for semantic memory (facts and graph results).
    pub semantic: f64,
    /// Weight for procedural memory (behavioral patterns).
    pub procedural: f64,
    /// Weight for summaries (compressed fact clusters).
    pub summary: f64,
}

/// Return the memory weight modifiers for a given task class.
///
/// | Task Class     | Episodic | Semantic | Procedural | Summary |
/// |----------------|----------|----------|------------|---------|
/// | Debug          | 1.0      | 0.7      | 0.8        | 0.5     |
/// | Architecture   | 0.5      | 1.0      | 0.3        | 0.8     |
/// | Compliance     | 1.0      | 0.8      | 0.0        | 0.3     |
/// | Writing        | 0.3      | 1.0      | 0.6        | 0.9     |
/// | Chat           | 0.4      | 1.0      | 0.3        | 0.7     |
pub fn memory_weights(class: &TaskClass) -> MemoryWeights {
    match class {
        TaskClass::Debug => MemoryWeights {
            episodic: 1.0,
            semantic: 0.7,
            procedural: 0.8,
            summary: 0.5,
        },
        TaskClass::Architecture => MemoryWeights {
            episodic: 0.5,
            semantic: 1.0,
            procedural: 0.3,
            summary: 0.8,
        },
        TaskClass::Compliance => MemoryWeights {
            episodic: 1.0,
            semantic: 0.8,
            procedural: 0.0,
            summary: 0.3,
        },
        TaskClass::Writing => MemoryWeights {
            episodic: 0.3,
            semantic: 1.0,
            procedural: 0.6,
            summary: 0.9,
        },
        TaskClass::Chat => MemoryWeights {
            episodic: 0.4,
            semantic: 1.0,
            procedural: 0.3,
            summary: 0.7,
        },
    }
}

/// Look up the weight for a specific memory type under a task class.
///
/// [`MemoryType::Graph`] is treated as semantic for weighting purposes.
pub fn weight_for_memory_type(class: &TaskClass, memory_type: &MemoryType) -> f64 {
    let w = memory_weights(class);
    match memory_type {
        MemoryType::Episodic => w.episodic,
        MemoryType::Semantic | MemoryType::Graph => w.semantic,
        MemoryType::Procedural => w.procedural,
        MemoryType::Summary => w.summary,
    }
}

// ---------------------------------------------------------------------------
// Weight application
// ---------------------------------------------------------------------------

/// A retrieval candidate with its weight-modified relevance score.
#[derive(Debug, Clone)]
pub struct WeightedCandidate {
    /// The original retrieval candidate.
    pub candidate: RetrievalCandidate,
    /// The weight applied to this candidate's score.
    pub weight: f64,
    /// The weight-modified relevance score (`original_score * weight`).
    pub weighted_score: f64,
}

/// Apply memory weight modifiers to a list of retrieval candidates.
///
/// Candidates whose weight is `0.0` are **hard-excluded** (removed from the
/// list). All other candidates have their relevance score multiplied by the
/// weight for their memory type under the active task class.
///
/// Returns a new list of [`WeightedCandidate`] with hard-excluded items
/// removed.
pub fn apply_weights(
    candidates: Vec<RetrievalCandidate>,
    class: &TaskClass,
) -> Vec<WeightedCandidate> {
    let weights = memory_weights(class);

    let result: Vec<WeightedCandidate> = candidates
        .into_iter()
        .filter_map(|candidate| {
            let w = match candidate.memory_type {
                MemoryType::Episodic => weights.episodic,
                MemoryType::Semantic | MemoryType::Graph => weights.semantic,
                MemoryType::Procedural => weights.procedural,
                MemoryType::Summary => weights.summary,
            };

            // Hard-exclude candidates with weight 0.0.
            if w == 0.0 {
                tracing::debug!(
                    candidate_id = %candidate.id,
                    memory_type = %candidate.memory_type,
                    task_class = %class,
                    "hard-excluded candidate (weight 0.0)"
                );
                return None;
            }

            let weighted_score = candidate.score * w;

            Some(WeightedCandidate {
                candidate,
                weight: w,
                weighted_score,
            })
        })
        .collect();

    tracing::info!(
        task_class = %class,
        episodic_weight = weights.episodic,
        semantic_weight = weights.semantic,
        procedural_weight = weights.procedural,
        candidates_after_weighting = result.len(),
        "memory weight modifiers applied"
    );

    result
}

// ---------------------------------------------------------------------------
// Compression Bonus for Summaries
// ---------------------------------------------------------------------------

/// Apply a compression bonus to summary candidates based on fact coverage.
///
/// Summaries that cover N facts in T tokens get a bonus of `log2(N) * 0.1`
/// to their relevance score, reflecting information density. This nudges
/// summaries above their constituent facts when relevance is otherwise similar.
///
/// # Example
///
/// - 5-fact summary: +0.23 bonus
/// - 8-fact summary: +0.30 bonus
/// - 16-fact summary: +0.40 bonus
pub fn apply_compression_bonus(relevance_score: f64, fact_count: i32) -> f64 {
    if fact_count <= 1 {
        return relevance_score;
    }

    let n = fact_count as f64;
    let bonus = n.max(1.0).log2() * 0.1;

    relevance_score + bonus
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::online::retrieve::{
        CandidatePayload, FactCandidate, PassageCandidate, ProcedureCandidate,
    };
    use chrono::Utc;
    use uuid::Uuid;

    /// Helper to create a candidate with a given memory type and score.
    fn make_candidate(memory_type: MemoryType, score: f64) -> RetrievalCandidate {
        let profile = match &memory_type {
            MemoryType::Episodic => {
                crate::pipeline::online::retrieve::RetrievalProfile::PassageSearch
            }
            MemoryType::Semantic | MemoryType::Summary => {
                crate::pipeline::online::retrieve::RetrievalProfile::FactLookup
            }
            MemoryType::Graph => {
                crate::pipeline::online::retrieve::RetrievalProfile::GraphNeighborhood
            }
            MemoryType::Procedural => {
                crate::pipeline::online::retrieve::RetrievalProfile::ProcedureAssist
            }
        };

        let payload = match &memory_type {
            MemoryType::Episodic => CandidatePayload::Passage(PassageCandidate {
                episode_id: Uuid::new_v4(),
                seq: 0,
                source: "test".to_string(),
                content: "test content".to_string(),
                occurred_at: Utc::now(),
                namespace: "default".to_string(),
            }),
            MemoryType::Semantic => CandidatePayload::Fact(FactCandidate {
                subject_id: Uuid::new_v4(),
                subject_name: "subject".to_string(),
                predicate: "uses".to_string(),
                object_id: Uuid::new_v4(),
                object_name: "object".to_string(),
                evidence_status: "extracted".to_string(),
                source_episodes: vec![Uuid::new_v4()],
                namespace: "default".to_string(),
                valid_from: chrono::Utc::now(),
                last_accessed: None,
                salience: 0.5,
            }),
            MemoryType::Graph => {
                CandidatePayload::Graph(crate::pipeline::online::retrieve::GraphCandidate {
                    entity_id: Uuid::new_v4(),
                    entity_name: "test".to_string(),
                    entity_type: "service".to_string(),
                    fact_id: None,
                    predicate: None,
                    subject_name: None,
                    object_name: None,
                    hop_depth: 1,
                })
            }
            MemoryType::Procedural => CandidatePayload::Procedure(ProcedureCandidate {
                pattern: "test pattern".to_string(),
                confidence: 0.9,
                observation_count: 5,
                namespace: "default".to_string(),
            }),
            MemoryType::Summary => {
                CandidatePayload::Summary(crate::pipeline::online::retrieve::SummaryCandidate {
                    summary_id: Uuid::new_v4(),
                    subject_entity_id: Uuid::new_v4(),
                    subject_name: "subject".to_string(),
                    source_facts: vec![Uuid::new_v4()],
                    summary_text: "summary".to_string(),
                    fact_count: 1,
                    evidence_status: "extracted".to_string(),
                    namespace: "default".to_string(),
                })
            }
        };

        RetrievalCandidate {
            id: Uuid::new_v4(),
            score,
            source_profile: profile,
            memory_type,
            payload,
            provenance_mode: None,
        }
    }

    #[test]
    fn debug_weights_are_correct() {
        let w = memory_weights(&TaskClass::Debug);
        assert!((w.episodic - 1.0).abs() < f64::EPSILON);
        assert!((w.semantic - 0.7).abs() < f64::EPSILON);
        assert!((w.procedural - 0.8).abs() < f64::EPSILON);
    }

    #[test]
    fn architecture_weights_are_correct() {
        let w = memory_weights(&TaskClass::Architecture);
        assert!((w.episodic - 0.5).abs() < f64::EPSILON);
        assert!((w.semantic - 1.0).abs() < f64::EPSILON);
        assert!((w.procedural - 0.3).abs() < f64::EPSILON);
    }

    #[test]
    fn compliance_weights_are_correct() {
        let w = memory_weights(&TaskClass::Compliance);
        assert!((w.episodic - 1.0).abs() < f64::EPSILON);
        assert!((w.semantic - 0.8).abs() < f64::EPSILON);
        assert!((w.procedural - 0.0).abs() < f64::EPSILON);
    }

    #[test]
    fn writing_weights_are_correct() {
        let w = memory_weights(&TaskClass::Writing);
        assert!((w.episodic - 0.3).abs() < f64::EPSILON);
        assert!((w.semantic - 1.0).abs() < f64::EPSILON);
        assert!((w.procedural - 0.6).abs() < f64::EPSILON);
    }

    #[test]
    fn chat_weights_are_correct() {
        let w = memory_weights(&TaskClass::Chat);
        assert!((w.episodic - 0.4).abs() < f64::EPSILON);
        assert!((w.semantic - 1.0).abs() < f64::EPSILON);
        assert!((w.procedural - 0.3).abs() < f64::EPSILON);
    }

    #[test]
    fn hard_exclusion_removes_procedural_for_compliance() {
        let candidates = vec![
            make_candidate(MemoryType::Episodic, 0.9),
            make_candidate(MemoryType::Procedural, 0.95),
            make_candidate(MemoryType::Semantic, 0.8),
        ];

        let weighted = apply_weights(candidates, &TaskClass::Compliance);

        // Procedural should be excluded.
        assert_eq!(weighted.len(), 2);
        for wc in &weighted {
            assert_ne!(
                wc.candidate.memory_type,
                MemoryType::Procedural,
                "procedural candidates should be hard-excluded for compliance"
            );
        }
    }

    #[test]
    fn weight_multiplies_score() {
        let candidates = vec![make_candidate(MemoryType::Episodic, 0.8)];

        let weighted = apply_weights(candidates, &TaskClass::Architecture);

        assert_eq!(weighted.len(), 1);
        // Architecture episodic weight = 0.5, so 0.8 * 0.5 = 0.4
        let expected = 0.8 * 0.5;
        assert!(
            (weighted[0].weighted_score - expected).abs() < f64::EPSILON,
            "expected {expected}, got {}",
            weighted[0].weighted_score
        );
    }

    #[test]
    fn graph_uses_semantic_weight() {
        let candidates = vec![make_candidate(MemoryType::Graph, 0.9)];

        let weighted = apply_weights(candidates, &TaskClass::Debug);

        assert_eq!(weighted.len(), 1);
        // Debug semantic weight = 0.7, graph uses semantic weight
        let expected = 0.9 * 0.7;
        assert!(
            (weighted[0].weighted_score - expected).abs() < f64::EPSILON,
            "expected {expected}, got {}",
            weighted[0].weighted_score
        );
    }

    #[test]
    fn weight_1_0_preserves_score() {
        let candidates = vec![make_candidate(MemoryType::Episodic, 0.75)];

        let weighted = apply_weights(candidates, &TaskClass::Debug);

        assert_eq!(weighted.len(), 1);
        // Debug episodic weight = 1.0
        assert!(
            (weighted[0].weighted_score - 0.75).abs() < f64::EPSILON,
            "weight 1.0 should preserve original score"
        );
    }

    #[test]
    fn empty_candidates_returns_empty() {
        let weighted = apply_weights(vec![], &TaskClass::Chat);
        assert!(weighted.is_empty());
    }

    #[test]
    fn weight_for_memory_type_returns_correct_values() {
        assert!(
            (weight_for_memory_type(&TaskClass::Debug, &MemoryType::Episodic) - 1.0).abs()
                < f64::EPSILON
        );
        assert!(
            (weight_for_memory_type(&TaskClass::Compliance, &MemoryType::Procedural) - 0.0).abs()
                < f64::EPSILON
        );
        assert!(
            (weight_for_memory_type(&TaskClass::Architecture, &MemoryType::Graph) - 1.0).abs()
                < f64::EPSILON
        );
    }

    #[test]
    fn compression_bonus_for_single_fact_is_zero() {
        let score = 0.8;
        let bonused = apply_compression_bonus(score, 1);
        assert!((bonused - score).abs() < f64::EPSILON);
    }

    #[test]
    fn compression_bonus_for_five_facts() {
        let score = 0.8;
        let bonused = apply_compression_bonus(score, 5);
        // log2(5) ≈ 2.32, * 0.1 = 0.232
        let expected = score + (5.0_f64.log2() * 0.1);
        assert!(
            (bonused - expected).abs() < 0.001,
            "expected {expected}, got {bonused}"
        );
    }

    #[test]
    fn compression_bonus_for_eight_facts() {
        let score = 0.8;
        let bonused = apply_compression_bonus(score, 8);
        // log2(8) = 3.0, * 0.1 = 0.3
        let expected = score + 0.3;
        assert!(
            (bonused - expected).abs() < f64::EPSILON,
            "expected {expected}, got {bonused}"
        );
    }

    #[test]
    fn compression_bonus_for_sixteen_facts() {
        let score = 0.9;
        let bonused = apply_compression_bonus(score, 16);
        // log2(16) = 4.0, * 0.1 = 0.4
        let expected = score + 0.4;
        assert!(
            (bonused - expected).abs() < f64::EPSILON,
            "expected {expected}, got {bonused}"
        );
    }
}
