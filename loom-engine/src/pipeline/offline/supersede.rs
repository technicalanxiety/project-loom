//! Fact supersession, judged by the extraction model (ADR-019).
//!
//! After an episode's facts are written, one schema-constrained LLM call
//! decides which existing current facts the new ones make no longer true.
//! A superseded fact keeps its row: `valid_until` becomes the new fact's
//! `valid_from`, `superseded_by` points at the new fact, `evidence_status`
//! becomes `'superseded'`, and summaries citing it are invalidated.
//!
//! The user has the final say (ADR-021): a pair they overruled is skipped.
//!
//! The judge errs toward leaving facts alone: a wrong supersession hides a
//! fact that is still true, a missed one costs little. A failed call is
//! logged and the episode carries on.

use std::collections::HashSet;

use chrono::{DateTime, Utc};
use schemars::{schema_for, JsonSchema};
use serde::Deserialize;
use sqlx::PgPool;
use uuid::Uuid;

use crate::config::LlmConfig;
use crate::db::entities;
use crate::db::facts::{self, FactError};
use crate::db::supersession_review;
use crate::llm::client::{LlmClient, Thinking};
use crate::llm::extraction::sanitize_schema_for_ollama;

const SUPERSESSION_PROMPT: &str = include_str!("../../../prompts/supersession.txt");

/// Most existing facts put in front of the judge for one episode.
pub const MAX_CANDIDATES: i64 = 80;

/// Errors that can occur during supersession resolution.
#[derive(Debug, thiserror::Error)]
pub enum SupersedeError {
    /// An underlying fact database error.
    #[error("fact database error: {0}")]
    Fact(#[from] FactError),
}

impl From<sqlx::Error> for SupersedeError {
    fn from(err: sqlx::Error) -> Self {
        Self::Fact(FactError::Sqlx(err))
    }
}

/// The judge's answer.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct SupersessionResponse {
    /// Existing facts that a new fact makes no longer true; usually empty.
    pub superseded: Vec<SupersessionPair>,
}

/// One existing fact retired by one new fact.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct SupersessionPair {
    /// Label of the existing fact that is no longer true (E1, E2, ...).
    pub old: String,
    /// Label of the new fact that replaces, changes or ends it (N1, N2, ...).
    pub new: String,
}

/// A fact as the judge sees it. `asserted_at` is when the interaction that
/// stated it happened: fact `valid_from` is insert time, so it cannot tell a
/// late-imported old conversation from a new one.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct JudgedFact {
    pub id: Uuid,
    pub subject: String,
    pub predicate: String,
    pub object: String,
    pub valid_from: DateTime<Utc>,
    pub asserted_at: DateTime<Utc>,
}

/// New facts and the existing facts they might supersede.
#[derive(Debug, Clone)]
pub struct JudgementInput {
    pub new_facts: Vec<JudgedFact>,
    pub candidates: Vec<JudgedFact>,
}

/// Load what the judge needs for one episode's batch of facts.
///
/// New facts that are no longer current (a retry returning facts an earlier
/// attempt saw superseded) are left out. Candidates are current facts in the
/// namespace that share an entity with a new fact, minus the batch itself and
/// any whose latest source episode happened after the newest new fact's;
/// shared-subject facts first, then the most recent, at most
/// [`MAX_CANDIDATES`]. Returns `None` when either side is empty.
pub async fn load_judgement_input(
    pool: &PgPool,
    namespace: &str,
    new_fact_ids: &[Uuid],
) -> Result<Option<JudgementInput>, SupersedeError> {
    if new_fact_ids.is_empty() {
        return Ok(None);
    }

    let new_facts = sqlx::query_as::<_, JudgedFact>(
        r#"
        SELECT f.id, s.name AS subject, f.predicate, o.name AS object, f.valid_from,
               COALESCE((SELECT MAX(e.occurred_at) FROM loom_episodes e
                         WHERE e.id = ANY(f.source_episodes)), f.valid_from) AS asserted_at
        FROM loom_facts f
        JOIN loom_entities s ON s.id = f.subject_id
        JOIN loom_entities o ON o.id = f.object_id
        WHERE f.id = ANY($1)
          AND f.namespace = $2
          AND f.deleted_at IS NULL
          AND f.valid_until IS NULL
        ORDER BY f.created_at, f.id
        "#,
    )
    .bind(new_fact_ids)
    .bind(namespace)
    .fetch_all(pool)
    .await?;

    let Some(latest) = new_facts.iter().map(|f| f.asserted_at).max() else {
        return Ok(None);
    };

    let candidates = sqlx::query_as::<_, JudgedFact>(
        r#"
        WITH batch AS (
            SELECT subject_id, object_id FROM loom_facts WHERE id = ANY($1)
        ),
        candidate AS (
            SELECT f.id, s.name AS subject, f.predicate, o.name AS object, f.valid_from,
                   COALESCE((SELECT MAX(e.occurred_at) FROM loom_episodes e
                             WHERE e.id = ANY(f.source_episodes)), f.valid_from) AS asserted_at,
                   f.subject_id IN (SELECT subject_id FROM batch) AS shares_subject
            FROM loom_facts f
            JOIN loom_entities s ON s.id = f.subject_id
            JOIN loom_entities o ON o.id = f.object_id
            WHERE f.namespace = $2
              AND f.deleted_at IS NULL
              AND f.valid_until IS NULL
              AND f.id <> ALL($1)
              AND (f.subject_id IN (SELECT subject_id FROM batch UNION SELECT object_id FROM batch)
                   OR f.object_id IN (SELECT subject_id FROM batch UNION SELECT object_id FROM batch))
        )
        SELECT id, subject, predicate, object, valid_from, asserted_at
        FROM candidate
        WHERE asserted_at <= $3
        ORDER BY shares_subject DESC, asserted_at DESC, id
        LIMIT $4
        "#,
    )
    .bind(new_fact_ids)
    .bind(namespace)
    .bind(latest)
    .bind(MAX_CANDIDATES)
    .fetch_all(pool)
    .await?;

    if candidates.is_empty() {
        return Ok(None);
    }
    Ok(Some(JudgementInput {
        new_facts,
        candidates,
    }))
}

/// The user message for the judge: both fact lists under their labels.
pub fn format_judgement_prompt(input: &JudgementInput) -> String {
    let lines = |prefix: char, facts: &[JudgedFact]| {
        facts
            .iter()
            .enumerate()
            .map(|(i, f)| {
                format!(
                    "{prefix}{}: {} {} {} (valid from {})",
                    i + 1,
                    f.subject,
                    f.predicate,
                    f.object,
                    f.asserted_at.format("%Y-%m-%d")
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    format!(
        "New facts:\n{}\n\nExisting facts:\n{}",
        lines('N', &input.new_facts),
        lines('E', &input.candidates)
    )
}

/// Index for a label like `E3` with the given prefix, if it is in range.
/// Tolerates surrounding whitespace and a lowercase prefix.
pub(crate) fn label_index(label: &str, prefix: char, len: usize) -> Option<usize> {
    let rest = label
        .trim()
        .strip_prefix([prefix, prefix.to_ascii_lowercase()])?;
    let n: usize = rest.parse().ok()?;
    (1..=len).contains(&n).then(|| n - 1)
}

/// A supersession the judge decided and the checks allowed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Supersession {
    pub old_fact_id: Uuid,
    pub new_fact_id: Uuid,
    pub valid_until: DateTime<Utc>,
}

/// Turn the judge's labels into supersessions.
///
/// Drops, with a warning, labels outside the lists and pairs whose old fact
/// was asserted after the new one. An old fact paired more than once is
/// retired by its first pair.
pub fn supersessions_from_response(
    response: &SupersessionResponse,
    input: &JudgementInput,
) -> Vec<Supersession> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for pair in &response.superseded {
        let old = label_index(&pair.old, 'E', input.candidates.len());
        let new = label_index(&pair.new, 'N', input.new_facts.len());
        let (Some(old), Some(new)) = (old, new) else {
            tracing::warn!(old = %pair.old, new = %pair.new, "supersession judge cited an unknown label");
            continue;
        };
        let (old, new) = (&input.candidates[old], &input.new_facts[new]);
        if old.asserted_at > new.asserted_at {
            tracing::warn!(
                old_fact_id = %old.id,
                new_fact_id = %new.id,
                "supersession judge paired a newer fact as superseded; skipped"
            );
            continue;
        }
        if seen.insert(old.id) {
            out.push(Supersession {
                old_fact_id: old.id,
                new_fact_id: new.id,
                valid_until: new.valid_from,
            });
        }
    }
    out
}

/// Retire each superseded fact and invalidate the summaries that cite it,
/// skipping pairs the user has overruled. Returns the number retired.
pub async fn apply_supersessions(
    pool: &PgPool,
    supersessions: &[Supersession],
) -> Result<usize, SupersedeError> {
    let mut applied = 0;
    for s in supersessions {
        if supersession_review::is_overruled(pool, s.old_fact_id, s.new_fact_id).await? {
            tracing::info!(
                old_fact_id = %s.old_fact_id,
                new_fact_id = %s.new_fact_id,
                "supersession skipped: the user restored this fact before"
            );
            continue;
        }
        facts::supersede_fact_at(pool, s.old_fact_id, s.new_fact_id, s.valid_until).await?;
        if let Err(e) = entities::invalidate_summaries_by_fact(pool, s.old_fact_id).await {
            tracing::warn!(
                old_fact_id = %s.old_fact_id,
                error = %e,
                "failed to invalidate summaries for superseded fact"
            );
        }
        tracing::info!(
            old_fact_id = %s.old_fact_id,
            new_fact_id = %s.new_fact_id,
            "fact superseded"
        );
        applied += 1;
    }
    Ok(applied)
}

/// Judge and apply supersessions for one episode's facts.
///
/// Returns the number of facts superseded. A failed or unparseable judge
/// call is logged and counts as none; database errors are returned.
#[tracing::instrument(skip(pool, client, config, new_fact_ids), fields(batch = new_fact_ids.len()))]
pub async fn resolve_supersessions(
    pool: &PgPool,
    client: &LlmClient,
    config: &LlmConfig,
    namespace: &str,
    new_fact_ids: &[Uuid],
) -> Result<usize, SupersedeError> {
    let Some(input) = load_judgement_input(pool, namespace, new_fact_ids).await? else {
        return Ok(0);
    };

    let mut schema =
        serde_json::to_value(schema_for!(SupersessionResponse)).expect("schema serializes to JSON");
    sanitize_schema_for_ollama(&mut schema);

    let response = match client
        .call_llm_with_schema(
            &config.extraction_model,
            SUPERSESSION_PROMPT,
            &format_judgement_prompt(&input),
            "supersession",
            &schema,
            Thinking::Off,
        )
        .await
        .map_err(|e| e.to_string())
        .and_then(|v| serde_json::from_value::<SupersessionResponse>(v).map_err(|e| e.to_string()))
    {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(
                namespace,
                new_facts = input.new_facts.len(),
                candidates = input.candidates.len(),
                error = %e,
                "supersession judge failed; no facts superseded for this episode"
            );
            return Ok(0);
        }
    };

    let supersessions = supersessions_from_response(&response, &input);
    let count = apply_supersessions(pool, &supersessions).await?;
    tracing::info!(
        namespace,
        new_facts = input.new_facts.len(),
        candidates = input.candidates.len(),
        superseded = count,
        "supersession judged"
    );
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn judged(day: u32) -> JudgedFact {
        let at = Utc.with_ymd_and_hms(2026, 12, day, 0, 0, 0).unwrap();
        JudgedFact {
            id: Uuid::new_v4(),
            subject: "Loom".to_string(),
            predicate: "extracts_facts_with".to_string(),
            object: format!("model-{day}"),
            valid_from: at,
            asserted_at: at,
        }
    }

    fn input(new_days: &[u32], old_days: &[u32]) -> JudgementInput {
        JudgementInput {
            new_facts: new_days.iter().map(|&d| judged(d)).collect(),
            candidates: old_days.iter().map(|&d| judged(d)).collect(),
        }
    }

    fn response(pairs: &[(&str, &str)]) -> SupersessionResponse {
        SupersessionResponse {
            superseded: pairs
                .iter()
                .map(|(old, new)| SupersessionPair {
                    old: old.to_string(),
                    new: new.to_string(),
                })
                .collect(),
        }
    }

    #[test]
    fn prompt_labels_both_lists() {
        let input = input(&[19], &[10, 5]);
        let prompt = format_judgement_prompt(&input);
        assert!(prompt.contains("N1: Loom extracts_facts_with model-19 (valid from 2026-12-19)"));
        assert!(prompt.contains("E2: Loom extracts_facts_with model-5 (valid from 2026-12-05)"));
        assert!(!prompt.contains(&input.new_facts[0].id.to_string()));
    }

    #[test]
    fn valid_pair_supersedes_at_the_new_facts_valid_from() {
        let input = input(&[19], &[10]);
        let out = supersessions_from_response(&response(&[(" e1", "N1 ")]), &input);
        assert_eq!(
            out,
            [Supersession {
                old_fact_id: input.candidates[0].id,
                new_fact_id: input.new_facts[0].id,
                valid_until: input.new_facts[0].valid_from,
            }]
        );
    }

    #[test]
    fn unknown_labels_are_dropped() {
        let input = input(&[19], &[10]);
        for (old, new) in [
            ("E2", "N1"),
            ("E1", "N2"),
            ("N1", "E1"),
            ("E0", "N1"),
            ("x", "N1"),
        ] {
            assert!(
                supersessions_from_response(&response(&[(old, new)]), &input).is_empty(),
                "{old}/{new}"
            );
        }
    }

    #[test]
    fn newer_fact_is_never_superseded_by_an_older_one() {
        let input = input(&[5], &[10]);
        assert!(supersessions_from_response(&response(&[("E1", "N1")]), &input).is_empty());
    }

    #[test]
    fn old_fact_paired_twice_is_retired_once() {
        let input = input(&[18, 19], &[10]);
        let out = supersessions_from_response(&response(&[("E1", "N1"), ("E1", "N2")]), &input);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].new_fact_id, input.new_facts[0].id);
    }

    // The grammar forbids omitted keys, so the schema must list every key the
    // prompt example shows, in the same order (ADR-011).
    #[test]
    fn schema_keys_match_the_prompt_example_in_order() {
        let mut schema = serde_json::to_value(schema_for!(SupersessionResponse)).unwrap();
        sanitize_schema_for_ollama(&mut schema);
        let keys = |v: &serde_json::Value| -> Vec<String> {
            v["properties"]
                .as_object()
                .unwrap()
                .keys()
                .cloned()
                .collect()
        };
        assert_eq!(keys(&schema), ["superseded"]);
        assert_eq!(
            keys(&schema["definitions"]["SupersessionPair"]),
            ["old", "new"]
        );

        let example = &SUPERSESSION_PROMPT[SUPERSESSION_PROMPT.find("{\"superseded\"").unwrap()..];
        let positions: Vec<usize> = ["superseded", "old", "new"]
            .iter()
            .map(|k| example.find(&format!("\"{k}\"")).unwrap())
            .collect();
        assert!(positions.windows(2).all(|w| w[0] < w[1]), "{positions:?}");
    }
}
