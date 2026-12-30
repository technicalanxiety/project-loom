//! Checking extracted facts against their episode before storage (ADR-020).
//!
//! One schema-constrained LLM call per batch gives the model the episode text
//! and the facts just extracted from it, and asks which ones the text
//! supports. Unsupported facts are never stored, so they cannot reach recall,
//! summaries or the supersession judge, which assumes new facts are true.
//!
//! The check errs toward keeping: only an explicit `unsupported` verdict
//! drops a fact. A failed call is logged and its facts are kept.
//!
//! Approved definitions of the things the facts name go along with them. They
//! can make a fact unsupported, never supported (ADR-023).

use std::collections::HashSet;

use schemars::{schema_for, JsonSchema};
use serde::Deserialize;

use crate::config::LlmConfig;
use crate::db::definitions::Definition;
use crate::llm::client::{LlmClient, Thinking};
use crate::llm::extraction::sanitize_schema_for_ollama;
use crate::llm::owner::with_owner_note;
use crate::pipeline::offline::supersede::label_index;
use crate::types::fact::ExtractedFact;

const FACT_CHECK_PROMPT: &str = include_str!("../../../prompts/fact_check.txt");

const DEFINITIONS_NOTE: &str = include_str!("../../../prompts/definitions_note.txt");

/// Most facts checked in one call. Each answer quotes the text, about 40
/// tokens a fact and up to 75, so 50 stay under the 4,096-token output cap.
const FACTS_PER_CALL: usize = 50;

/// The checker's answer.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct FactCheckResponse {
    /// One entry per fact, in order.
    pub checks: Vec<FactCheck>,
}

// `quote` comes before `verdict` so the model finds the passage before it
// judges. It is not read here.
/// The check of one fact.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct FactCheck {
    /// Label of the fact being checked (F1, F2, ...).
    pub fact: String,
    /// The closest passage, copied word for word; empty if there is none.
    pub quote: String,
    /// Whether the text supports the fact.
    pub verdict: Verdict,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Supported,
    Unsupported,
}

/// The definitions whose name or alias is a subject or object of `facts`.
fn relevant_definitions<'a>(
    definitions: &'a [Definition],
    facts: &[&ExtractedFact],
) -> Vec<&'a Definition> {
    let named: HashSet<String> = facts
        .iter()
        .flat_map(|f| [f.subject.to_lowercase(), f.object.to_lowercase()])
        .collect();
    definitions
        .iter()
        .filter(|d| {
            std::iter::once(&d.name)
                .chain(&d.aliases)
                .any(|n| named.contains(&n.to_lowercase()))
        })
        .collect()
}

fn format_definition(d: &Definition) -> String {
    let aliases = match d.aliases.as_slice() {
        [] => String::new(),
        names => format!("; also called {}", names.join(", ")),
    };
    let origin = d
        .origin
        .as_ref()
        .map_or(String::new(), |o| format!(" Origin: {o}"));
    format!(
        "- {} ({}{aliases}): {}{origin}",
        d.name, d.entity_type, d.definition
    )
}

// The episode text comes first so that later batches of the same episode
// reuse the server's prompt cache.
fn format_check_prompt(
    episode_content: &str,
    facts: &[&ExtractedFact],
    definitions: &[&Definition],
) -> String {
    let definitions = if definitions.is_empty() {
        String::new()
    } else {
        let lines: Vec<String> = definitions.iter().map(|d| format_definition(d)).collect();
        format!("Definitions:\n{}\n\n", lines.join("\n"))
    };
    let lines = facts
        .iter()
        .enumerate()
        .map(|(i, f)| format!("F{}: {} | {} | {}", i + 1, f.subject, f.predicate, f.object))
        .collect::<Vec<_>>()
        .join("\n");
    format!("Source text:\n\n{episode_content}\n\n---\n\n{definitions}Facts to check:\n{lines}")
}

/// Indices of the facts the checker rejected, for a batch of `len` facts.
///
/// Unknown labels are dropped with a warning, and a fact given both verdicts
/// is kept.
fn rejected_from_response(response: &FactCheckResponse, len: usize) -> HashSet<usize> {
    let mut supported = HashSet::new();
    let mut unsupported = HashSet::new();
    for check in &response.checks {
        let Some(i) = label_index(&check.fact, 'F', len) else {
            tracing::warn!(label = %check.fact, "fact checker cited an unknown label");
            continue;
        };
        match check.verdict {
            Verdict::Supported => supported.insert(i),
            Verdict::Unsupported => unsupported.insert(i),
        };
    }
    let judged = supported.union(&unsupported).count();
    if judged < len {
        tracing::warn!(
            facts = len,
            judged,
            "fact checker skipped some facts; they are kept"
        );
    }
    unsupported.difference(&supported).copied().collect()
}

/// Check facts against the episode they came from.
///
/// Returns the indices into `facts` that the text does not support. A batch
/// whose call fails or cannot be parsed contributes none. Without `owner_note`
/// a correct fact about the owner looks unsupported in a chat that says only
/// "Human" (ADR-022). `definitions` are the namespace's approved ones; only
/// those of things the facts name are sent, and with none the prompts are the
/// same as without the feature (ADR-023).
#[tracing::instrument(skip_all, fields(facts = facts.len()))]
pub async fn find_unsupported_facts(
    client: &LlmClient,
    config: &LlmConfig,
    episode_content: &str,
    facts: &[&ExtractedFact],
    owner_note: Option<&str>,
    definitions: &[Definition],
) -> HashSet<usize> {
    let mut schema =
        serde_json::to_value(schema_for!(FactCheckResponse)).expect("schema serializes to JSON");
    sanitize_schema_for_ollama(&mut schema);

    let mut system_prompt = with_owner_note(FACT_CHECK_PROMPT, owner_note);
    // Decided once per episode: a system prompt that changed between batches
    // would lose the prompt cache for the episode text after it.
    if !relevant_definitions(definitions, facts).is_empty() {
        system_prompt = format!("{system_prompt}\n\n{DEFINITIONS_NOTE}");
    }

    let mut rejected = HashSet::new();
    for (batch_no, batch) in facts.chunks(FACTS_PER_CALL).enumerate() {
        let response = client
            .call_llm_with_schema(
                &config.extraction_model,
                &system_prompt,
                &format_check_prompt(
                    episode_content,
                    batch,
                    &relevant_definitions(definitions, batch),
                ),
                "fact_check",
                &schema,
                Thinking::Off,
            )
            .await
            .map_err(|e| e.to_string())
            .and_then(|v| {
                serde_json::from_value::<FactCheckResponse>(v).map_err(|e| e.to_string())
            });
        match response {
            Ok(r) => rejected.extend(
                rejected_from_response(&r, batch.len())
                    .into_iter()
                    .map(|i| batch_no * FACTS_PER_CALL + i),
            ),
            Err(e) => tracing::warn!(
                facts = batch.len(),
                error = %e,
                "fact check failed; these facts are stored unchecked"
            ),
        }
    }
    rejected
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use wiremock::matchers::{body_string_contains, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn fact(n: usize) -> ExtractedFact {
        ExtractedFact {
            subject: "Loom".to_string(),
            predicate: "uses".to_string(),
            object: format!("thing-{n}"),
            evidence_strength: None,
            temporal_markers: None,
        }
    }

    fn response(checks: &[(&str, Verdict)]) -> FactCheckResponse {
        FactCheckResponse {
            checks: checks
                .iter()
                .map(|(fact, verdict)| FactCheck {
                    fact: fact.to_string(),
                    quote: String::new(),
                    verdict: *verdict,
                })
                .collect(),
        }
    }

    fn client_for(server: &MockServer) -> (LlmClient, LlmConfig) {
        let config = LlmConfig {
            ollama_url: server.uri(),
            extraction_model: "test".to_string(),
            classification_model: "test".to_string(),
            embedding_model: "test".to_string(),
            azure_openai_url: None,
            azure_openai_key: None,
            extraction_timeout_secs: None,
        };
        (LlmClient::new(&config).expect("client"), config)
    }

    fn chat(content: serde_json::Value) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{ "message": { "content": content.to_string() } }]
        }))
    }

    #[test]
    fn prompt_has_the_text_then_labelled_facts() {
        let (a, b) = (fact(1), fact(2));
        let prompt = format_check_prompt("the episode", &[&a, &b], &[]);
        assert!(prompt.starts_with("Source text:\n\nthe episode"));
        assert!(prompt.ends_with("F1: Loom | uses | thing-1\nF2: Loom | uses | thing-2"));
    }

    fn definition(name: &str, aliases: &[&str], origin: Option<&str>) -> Definition {
        Definition {
            name: name.to_string(),
            entity_type: "project".to_string(),
            definition: "A memory compiler.".to_string(),
            origin: origin.map(str::to_string),
            aliases: aliases.iter().map(|a| a.to_string()).collect(),
        }
    }

    #[test]
    fn definitions_match_whole_names_and_aliases_ignoring_case() {
        let defs = [
            definition("LOOM", &[], None),
            definition("Widget", &["Thing-1"], None),
            definition("thing", &["Loo"], None),
        ];
        let f = fact(1);
        let names: Vec<&str> = relevant_definitions(&defs, &[&f])
            .iter()
            .map(|d| d.name.as_str())
            .collect();
        assert_eq!(names, ["LOOM", "Widget"]);
    }

    #[test]
    fn definitions_go_between_the_text_and_the_facts() {
        let f = fact(1);
        let (full, bare) = (
            definition("Project Loom", &["Loom", "project-loom"], Some("Ada")),
            definition("Borg", &[], None),
        );
        assert_eq!(
            format_check_prompt("the episode", &[&f], &[&full, &bare]),
            "Source text:\n\nthe episode\n\n---\n\nDefinitions:\n\
             - Project Loom (project; also called Loom, project-loom): A memory compiler. Origin: Ada\n\
             - Borg (project): A memory compiler.\n\n\
             Facts to check:\nF1: Loom | uses | thing-1"
        );
    }

    #[test]
    fn only_an_explicit_unsupported_verdict_rejects() {
        use Verdict::{Supported, Unsupported};
        let r = response(&[
            ("F1", Supported),
            (" f2 ", Unsupported),
            // F3 has no verdict, F4 has both, F9 does not exist.
            ("F4", Unsupported),
            ("F4", Supported),
            ("F9", Unsupported),
        ]);
        assert_eq!(rejected_from_response(&r, 4), HashSet::from([1]));
    }

    #[tokio::test]
    async fn later_batches_map_back_to_the_full_list() {
        let server = MockServer::start().await;
        // The second batch restarts at F1, so its F2 is fact 52 overall.
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(body_string_contains("| thing-51"))
            .respond_with(chat(json!({"checks": [
                {"fact": "F1", "quote": "", "verdict": "supported"},
                {"fact": "F2", "quote": "", "verdict": "unsupported"},
            ]})))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(body_string_contains("| thing-50"))
            .respond_with(chat(json!({"checks": [
                {"fact": "F50", "quote": "", "verdict": "unsupported"},
            ]})))
            .expect(1)
            .mount(&server)
            .await;

        let facts: Vec<ExtractedFact> = (1..=52).map(fact).collect();
        let refs: Vec<&ExtractedFact> = facts.iter().collect();
        let (client, config) = client_for(&server);
        let rejected = find_unsupported_facts(&client, &config, "text", &refs, None, &[]).await;
        assert_eq!(rejected, HashSet::from([49, 51]));
    }

    #[tokio::test]
    async fn failed_or_unparseable_calls_keep_every_fact() {
        for reply in [
            ResponseTemplate::new(400).set_body_string("bad request"),
            chat(json!({"facts": []})),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(reply)
                .expect(1)
                .mount(&server)
                .await;
            let f = fact(1);
            let (client, config) = client_for(&server);
            assert!(
                find_unsupported_facts(&client, &config, "text", &[&f], None, &[])
                    .await
                    .is_empty()
            );
        }
    }

    // The grammar forbids omitted keys, so the schema must list every key the
    // prompt example shows, in the same order (ADR-011).
    #[test]
    fn schema_keys_match_the_prompt_example_in_order() {
        let mut schema = serde_json::to_value(schema_for!(FactCheckResponse)).unwrap();
        sanitize_schema_for_ollama(&mut schema);
        let keys: Vec<&String> = schema["definitions"]["FactCheck"]["properties"]
            .as_object()
            .unwrap()
            .keys()
            .collect();
        assert_eq!(keys, ["fact", "quote", "verdict"]);

        let example = &FACT_CHECK_PROMPT[FACT_CHECK_PROMPT.find("{\"checks\"").unwrap()..];
        let positions: Vec<usize> = ["checks", "fact", "quote", "verdict"]
            .iter()
            .map(|k| example.find(&format!("\"{k}\"")).unwrap())
            .collect();
        assert!(positions.windows(2).all(|w| w[0] < w[1]), "{positions:?}");
    }
}
