//! Intent classification for the online pipeline.
//!
//! Classifies user queries into one of five [`TaskClass`] variants to inform
//! retrieval strategy selection. See ADR-014.
//!
//! # Classification Algorithm
//!
//! 1. [`classify_intent`] calls the classification model (ADR-009: Gemma 4
//!    E4B) via [`LlmClient::call_llm_with_schema`]. The response is
//!    constrained to a JSON Schema whose `class` field is an enum of the
//!    five task classes (ADR-011), so the model returns a confidence for
//!    each class rather than free-form text.
//! 2. Entries are sorted by confidence descending. If the gap between the
//!    top two classes is < 0.3, both primary and secondary classes are
//!    recorded. A primary confidence below 0.1 defaults to
//!    [`TaskClass::Chat`].
//! 3. If the LLM is unavailable or its output cannot be parsed,
//!    [`keyword_classify`] produces the result instead: whole-word keyword
//!    matching with weighted signals, normalized into confidences.

use serde::Deserialize;
use serde_json::json;
use thiserror::Error;

use crate::config::LlmConfig;
use crate::llm::client::{LlmClient, LlmError, Thinking};
use crate::types::classification::{ClassificationResult, TaskClass};

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// System prompt for intent classification, loaded from `prompts/classification.txt`.
const CLASSIFICATION_PROMPT: &str = include_str!("../../prompts/classification.txt");

/// Minimum confidence gap between top two classes to suppress secondary class.
const CONFIDENCE_GAP_THRESHOLD: f64 = 0.3;

/// Below this primary confidence the LLM answer is treated as "no signal".
const MIN_PRIMARY_CONFIDENCE: f64 = 0.1;

/// Model label recorded in the audit log when the keyword fallback ran.
pub const KEYWORD_FALLBACK_MODEL: &str = "keyword_fallback";

/// Weight of a keyword that on its own names the task class.
const STRONG: f64 = 1.0;

/// Weight of a keyword that hints at the class but is common elsewhere
/// ("system", "fix", "policy").
const WEAK: f64 = 0.5;

/// Pseudo-score for chat in the keyword fallback. It keeps a single weak
/// hint from reporting near-certain confidence: one weak keyword yields
/// 0.5 / 0.75 ≈ 0.67, one strong keyword 1.0 / 1.25 = 0.8.
const CHAT_PRIOR: f64 = 0.25;

/// Keyword signals per class. Phrases are matched against whole words of
/// the lowercased query, so "fix" does not match "prefix". Inflections are
/// listed explicitly rather than stemmed: a prefix match would bring back
/// "fixture" and "systematic".
const DEBUG_SIGNALS: &[(&str, f64)] = &[
    ("error", STRONG),
    ("errors", STRONG),
    ("bug", STRONG),
    ("bugs", STRONG),
    ("buggy", STRONG),
    ("crash", STRONG),
    ("crashes", STRONG),
    ("crashed", STRONG),
    ("crashing", STRONG),
    ("exception", STRONG),
    ("exceptions", STRONG),
    ("stack trace", STRONG),
    ("stacktrace", STRONG),
    ("traceback", STRONG),
    ("debug", STRONG),
    ("debugging", STRONG),
    ("debugger", STRONG),
    ("troubleshoot", STRONG),
    ("troubleshooting", STRONG),
    ("panic", STRONG),
    ("panicked", STRONG),
    ("segfault", STRONG),
    ("regression", STRONG),
    ("fail", WEAK),
    ("fails", WEAK),
    ("failed", WEAK),
    ("failing", WEAK),
    ("failure", WEAK),
    ("broken", WEAK),
    ("fix", WEAK),
    ("fixing", WEAK),
    ("not working", WEAK),
];

const ARCHITECTURE_SIGNALS: &[(&str, f64)] = &[
    ("architecture", STRONG),
    ("architectural", STRONG),
    ("microservice", STRONG),
    ("microservices", STRONG),
    ("diagram", STRONG),
    ("topology", STRONG),
    ("design", WEAK),
    ("component", WEAK),
    ("components", WEAK),
    ("system", WEAK),
    ("systems", WEAK),
    ("module", WEAK),
    ("modules", WEAK),
    ("structure", WEAK),
    ("pattern", WEAK),
    ("patterns", WEAK),
    ("data flow", WEAK),
];

const COMPLIANCE_SIGNALS: &[(&str, f64)] = &[
    ("compliance", STRONG),
    ("compliant", STRONG),
    ("audit", STRONG),
    ("audits", STRONG),
    ("auditing", STRONG),
    ("regulation", STRONG),
    ("regulations", STRONG),
    ("regulatory", STRONG),
    ("governance", STRONG),
    ("gdpr", STRONG),
    ("hipaa", STRONG),
    ("soc 2", STRONG),
    ("soc2", STRONG),
    ("policy", WEAK),
    ("policies", WEAK),
    ("control", WEAK),
    ("controls", WEAK),
    ("evidence", WEAK),
    ("finding", WEAK),
    ("findings", WEAK),
    ("risk", WEAK),
    ("risks", WEAK),
];

const WRITING_SIGNALS: &[(&str, f64)] = &[
    ("write", STRONG),
    ("writing", STRONG),
    ("rewrite", STRONG),
    ("draft", STRONG),
    ("drafting", STRONG),
    ("readme", STRONG),
    ("specification", STRONG),
    ("documentation", STRONG),
    ("create doc", STRONG),
    ("proofread", STRONG),
    ("document", WEAK),
    ("generate", WEAK),
    ("summarize", WEAK),
    ("summary", WEAK),
];

/// Classes in tie-break order for the keyword fallback: on equal scores
/// the earlier class wins, and chat is last so any keyword beats it.
const CLASS_ORDER: [TaskClass; 5] = [
    TaskClass::Debug,
    TaskClass::Architecture,
    TaskClass::Compliance,
    TaskClass::Writing,
    TaskClass::Chat,
];

// ---------------------------------------------------------------------------
// Error type
// ---------------------------------------------------------------------------

/// Errors from the LLM classification attempt. Never escapes
/// [`classify_intent`]: any of these triggers the keyword fallback.
#[derive(Debug, Error)]
pub enum ClassificationError {
    /// An error from the underlying LLM client (HTTP, retry, parse).
    #[error("LLM call failed: {0}")]
    Llm(#[from] LlmError),

    /// The LLM response could not be deserialized into the expected format.
    #[error("failed to deserialize classification response: {0}")]
    Deserialization(String),
}

// ---------------------------------------------------------------------------
// LLM response types (internal deserialization)
// ---------------------------------------------------------------------------

/// A single class entry in the LLM classification response.
#[derive(Debug, Clone, Deserialize)]
struct ClassEntry {
    /// The task class name (e.g. "debug", "architecture").
    class: String,
    /// Confidence score for this class (0.0–1.0).
    confidence: f64,
}

/// Top-level LLM classification response.
#[derive(Debug, Clone, Deserialize)]
struct ClassificationResponse {
    /// Confidence scores for all five task classes.
    classes: Vec<ClassEntry>,
}

/// JSON Schema for [`ClassificationResponse`], passed as
/// `response_format: json_schema`. Hand-written rather than derived so the
/// `class` enum is explicit and the schema stays inside what Ollama's GBNF
/// conversion enforces (objects, arrays, enums, primitives — ADR-011).
fn classification_schema() -> serde_json::Value {
    json!({
        "type": "object",
        "properties": {
            "classes": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "class": {
                            "type": "string",
                            "enum": ["debug", "architecture", "compliance", "writing", "chat"]
                        },
                        "confidence": { "type": "number" }
                    },
                    "required": ["class", "confidence"]
                }
            }
        },
        "required": ["classes"]
    })
}

// ---------------------------------------------------------------------------
// Public result type
// ---------------------------------------------------------------------------

/// Successful classification output with model provenance.
#[derive(Debug, Clone)]
pub struct ClassificationOutput {
    /// The classification result with primary/secondary classes and scores.
    pub result: ClassificationResult,
    /// The model identifier used for classification, or
    /// [`KEYWORD_FALLBACK_MODEL`] when the LLM was unavailable.
    pub model: String,
}

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Classify a user query into a [`TaskClass`] with confidence scores.
///
/// Asks the classification model first. If the call fails or its output
/// cannot be parsed, logs a warning and falls back to [`keyword_classify`].
/// Always returns a result.
pub async fn classify_intent(
    client: &LlmClient,
    config: &LlmConfig,
    query: &str,
) -> ClassificationOutput {
    let model = &config.classification_model;

    match classify_with_llm(client, model, query).await {
        Ok(output) => {
            tracing::info!(
                model,
                primary_class = %output.result.primary_class,
                primary_confidence = output.result.primary_confidence,
                secondary_class = output.result.secondary_class.as_ref().map(|c| c.to_string()).unwrap_or_default(),
                "LLM classification complete"
            );
            output
        }
        Err(e) => {
            let result = keyword_classify(query);
            tracing::warn!(
                model,
                error = %e,
                primary_class = %result.primary_class,
                primary_confidence = result.primary_confidence,
                "LLM classification unavailable, using keyword fallback"
            );
            ClassificationOutput {
                result,
                model: KEYWORD_FALLBACK_MODEL.to_string(),
            }
        }
    }
}

async fn classify_with_llm(
    client: &LlmClient,
    model: &str,
    query: &str,
) -> Result<ClassificationOutput, ClassificationError> {
    tracing::info!(
        model,
        query_len = query.len(),
        "starting LLM classification"
    );

    let response = client
        .call_llm_with_schema(
            model,
            CLASSIFICATION_PROMPT,
            query,
            "intent_classification",
            &classification_schema(),
            Thinking::Off,
        )
        .await?;

    parse_classification_response(&response, model)
}

/// Keyword classification used when the LLM is unavailable.
///
/// Splits the lowercased query into alphanumeric words and matches each
/// signal phrase against whole-word sequences. Matched weights are summed
/// per class, [`CHAT_PRIOR`] is added for chat, and the scores are
/// normalized into confidences. Primary/secondary selection then follows
/// the same 0.3 gap rule as the LLM path.
///
/// A query with no keyword hits returns [`TaskClass::Chat`] with confidence
/// 0.0, matching the LLM path's "no clear signal" default.
pub fn keyword_classify(query: &str) -> ClassificationResult {
    let lower = query.to_lowercase();
    let words: Vec<&str> = lower
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();

    let mut scored: Vec<(TaskClass, f64)> = CLASS_ORDER
        .iter()
        .map(|class| {
            let score = match class {
                TaskClass::Debug => signal_score(&words, DEBUG_SIGNALS),
                TaskClass::Architecture => signal_score(&words, ARCHITECTURE_SIGNALS),
                TaskClass::Compliance => signal_score(&words, COMPLIANCE_SIGNALS),
                TaskClass::Writing => signal_score(&words, WRITING_SIGNALS),
                TaskClass::Chat => 0.0,
            };
            (class.clone(), score)
        })
        .collect();

    let signal_total: f64 = scored.iter().map(|(_, s)| s).sum();
    if signal_total == 0.0 {
        return default_chat_result();
    }

    if let Some(chat) = scored.iter_mut().find(|(c, _)| *c == TaskClass::Chat) {
        chat.1 = CHAT_PRIOR;
    }
    let total = signal_total + CHAT_PRIOR;

    // Stable sort keeps CLASS_ORDER as the tie-break.
    scored.sort_by(|a, b| b.1.total_cmp(&a.1));

    let primary_confidence = scored[0].1 / total;
    let runner_up = scored[1].1 / total;
    let (secondary_class, secondary_confidence) =
        if primary_confidence - runner_up < CONFIDENCE_GAP_THRESHOLD {
            (Some(scored[1].0.clone()), Some(runner_up))
        } else {
            (None, None)
        };

    ClassificationResult {
        primary_class: scored[0].0.clone(),
        secondary_class,
        primary_confidence,
        secondary_confidence,
    }
}

/// Sum the weights of every signal phrase that occurs as a whole-word
/// sequence in `words`. Each phrase counts once however often it repeats,
/// so a query that says "error" five times is not five times as "debug".
fn signal_score(words: &[&str], signals: &[(&str, f64)]) -> f64 {
    signals
        .iter()
        .filter(|(phrase, _)| {
            let phrase_words: Vec<&str> = phrase.split(' ').collect();
            words
                .windows(phrase_words.len())
                .any(|w| w == phrase_words.as_slice())
        })
        .map(|(_, weight)| weight)
        .sum()
}

// ---------------------------------------------------------------------------
// Response parsing
// ---------------------------------------------------------------------------

/// Parse the LLM classification response into a [`ClassificationOutput`].
///
/// Sorts class entries by confidence descending, selects primary and
/// optional secondary class based on the confidence gap threshold, and
/// defaults to [`TaskClass::Chat`] if parsing fails or all confidences
/// are very low.
fn parse_classification_response(
    value: &serde_json::Value,
    model: &str,
) -> Result<ClassificationOutput, ClassificationError> {
    let response = deserialize_response(value)?;

    let mut entries = response.classes;

    // If we got no entries, default to Chat.
    if entries.is_empty() {
        tracing::warn!("classification response has no class entries, defaulting to Chat");
        return Ok(default_chat_output(model));
    }

    // Sort by confidence descending.
    entries.sort_by(|a, b| {
        b.confidence
            .partial_cmp(&a.confidence)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    // Parse the top class.
    let primary = parse_task_class(&entries[0].class).unwrap_or_else(|| {
        tracing::warn!(class = %entries[0].class, "unknown primary class, defaulting to Chat");
        TaskClass::Chat
    });
    let primary_confidence = entries[0].confidence;

    if primary_confidence < MIN_PRIMARY_CONFIDENCE {
        tracing::warn!(
            primary_confidence,
            "primary confidence too low, defaulting to Chat"
        );
        return Ok(default_chat_output(model));
    }

    // Check confidence gap for secondary class.
    let (secondary_class, secondary_confidence) = if entries.len() >= 2 {
        let gap = primary_confidence - entries[1].confidence;
        if gap < CONFIDENCE_GAP_THRESHOLD {
            let secondary = parse_task_class(&entries[1].class);
            (secondary, Some(entries[1].confidence))
        } else {
            (None, None)
        }
    } else {
        (None, None)
    };

    Ok(ClassificationOutput {
        result: ClassificationResult {
            primary_class: primary,
            secondary_class,
            primary_confidence,
            secondary_confidence,
        },
        model: model.to_string(),
    })
}

/// Deserialize a [`serde_json::Value`] LLM response into a
/// [`ClassificationResponse`].
///
/// Handles two cases:
/// - The response is already a JSON object (parsed by the client).
/// - The response is a `Value::String` containing JSON text.
fn deserialize_response(
    value: &serde_json::Value,
) -> Result<ClassificationResponse, ClassificationError> {
    // First try: direct deserialization from the Value.
    if let Ok(result) = serde_json::from_value::<ClassificationResponse>(value.clone()) {
        return Ok(result);
    }

    // Second try: the Value might be a String wrapping JSON text.
    if let Some(text) = value.as_str() {
        let trimmed = text.trim();
        let json_text = strip_code_fences(trimmed);
        return serde_json::from_str::<ClassificationResponse>(json_text)
            .map_err(|e| ClassificationError::Deserialization(format!("classification: {e}")));
    }

    Err(ClassificationError::Deserialization(
        "response is neither a valid JSON object nor a JSON string".to_string(),
    ))
}

/// Parse a task class string into a [`TaskClass`] enum variant.
///
/// Returns `None` for unrecognized class names.
fn parse_task_class(s: &str) -> Option<TaskClass> {
    s.parse::<TaskClass>().ok()
}

/// The "no clear signal" result: [`TaskClass::Chat`] with confidence 0.0.
fn default_chat_result() -> ClassificationResult {
    ClassificationResult {
        primary_class: TaskClass::Chat,
        secondary_class: None,
        primary_confidence: 0.0,
        secondary_confidence: None,
    }
}

fn default_chat_output(model: &str) -> ClassificationOutput {
    ClassificationOutput {
        result: default_chat_result(),
        model: model.to_string(),
    }
}

/// Strip optional markdown code fences (```json ... ```) from LLM output.
fn strip_code_fences(s: &str) -> &str {
    let s = s.trim();
    if let Some(rest) = s.strip_prefix("```json") {
        rest.strip_suffix("```").unwrap_or(rest).trim()
    } else if let Some(rest) = s.strip_prefix("```") {
        rest.strip_suffix("```").unwrap_or(rest).trim()
    } else {
        s
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use wiremock::matchers::{body_partial_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn assert_close(actual: f64, expected: f64) {
        assert!(
            (actual - expected).abs() < 1e-9,
            "expected {expected}, got {actual}"
        );
    }

    // -- keyword_classify: detection ----------------------------------------

    #[test]
    fn keyword_classify_detects_each_class() {
        let cases = [
            ("Why is this error happening?", TaskClass::Debug),
            ("The app keeps crashing", TaskClass::Debug),
            ("I see a stack trace in the logs", TaskClass::Debug),
            ("There's a BUG in the parser", TaskClass::Debug),
            ("Explain the architecture", TaskClass::Architecture),
            ("Show me the system diagram", TaskClass::Architecture),
            ("What is the microservice layout?", TaskClass::Architecture),
            ("Describe the module structure", TaskClass::Architecture),
            ("Run a compliance check", TaskClass::Compliance),
            ("Show the audit trail", TaskClass::Compliance),
            ("What is the governance policy?", TaskClass::Compliance),
            ("Assess the risk level", TaskClass::Compliance),
            ("Write a summary", TaskClass::Writing),
            ("Draft a proposal", TaskClass::Writing),
            ("Generate a readme", TaskClass::Writing),
            ("Please create doc for the API", TaskClass::Writing),
        ];
        for (query, expected) in cases {
            assert_eq!(
                keyword_classify(query).primary_class,
                expected,
                "query: {query}"
            );
        }
    }

    #[test]
    fn keyword_classify_is_case_insensitive() {
        assert_eq!(
            keyword_classify("ARCHITECTURE overview").primary_class,
            TaskClass::Architecture
        );
        assert_eq!(
            keyword_classify("How do I FIX this?").primary_class,
            TaskClass::Debug
        );
        assert_eq!(
            keyword_classify("COMPLIANCE report").primary_class,
            TaskClass::Compliance
        );
    }

    // -- keyword_classify: substring false positives ------------------------

    /// Every one of these contains a keyword as a substring of a longer
    /// word. The old `contains` matcher classified them all as a task
    /// class; whole-word matching must leave them as no-signal chat.
    #[test]
    fn keyword_classify_ignores_keywords_inside_other_words() {
        let queries = [
            "Add a prefix to the route",                  // fix
            "Remember the ladybug photos from the trip",  // bug
            "What did the auditorium booking cost?",      // audit
            "The designer prefers blue",                  // design
            "Is the ecosystem healthy this quarter?",     // system
            "Who has the remote controller?",             // control
            "What was the terrorism documentary called?", // error, document
        ];
        for query in queries {
            let result = keyword_classify(query);
            assert_eq!(result.primary_class, TaskClass::Chat, "query: {query}");
            assert_close(result.primary_confidence, 0.0);
            assert!(result.secondary_class.is_none(), "query: {query}");
        }
    }

    #[test]
    fn keyword_classify_matches_punctuated_and_possessive_words() {
        assert_eq!(keyword_classify("bug?").primary_class, TaskClass::Debug);
        assert_eq!(
            keyword_classify("(architecture)").primary_class,
            TaskClass::Architecture
        );
        assert_eq!(
            keyword_classify("the audit's scope").primary_class,
            TaskClass::Compliance
        );
    }

    #[test]
    fn keyword_classify_multi_word_phrase_needs_adjacent_words() {
        assert_eq!(
            keyword_classify("I see a stack trace here").primary_class,
            TaskClass::Debug
        );
        // "stack" and "trace" apart is not the phrase.
        let result = keyword_classify("trace the call stack");
        assert_eq!(result.primary_class, TaskClass::Chat);
    }

    // -- keyword_classify: queries with no keywords -------------------------

    #[test]
    fn keyword_classify_without_keywords_defaults_to_chat_with_zero_confidence() {
        for query in [
            "",
            "Hello, how are you?",
            "Tell me about the project",
            // Clearly a debugging question, but phrased without any
            // keyword: only the LLM path can get this one right.
            "Why does the login page spin forever after I submit?",
        ] {
            let result = keyword_classify(query);
            assert_eq!(result.primary_class, TaskClass::Chat, "query: {query}");
            assert_close(result.primary_confidence, 0.0);
            assert!(result.secondary_class.is_none());
            assert!(result.secondary_confidence.is_none());
        }
    }

    // -- keyword_classify: weighting and confidence -------------------------

    #[test]
    fn keyword_classify_single_strong_signal_confidence() {
        let result = keyword_classify("There is a bug");
        assert_eq!(result.primary_class, TaskClass::Debug);
        // 1.0 / (1.0 + CHAT_PRIOR)
        assert_close(result.primary_confidence, 0.8);
        assert!(result.secondary_class.is_none());
    }

    #[test]
    fn keyword_classify_single_weak_signal_is_less_confident() {
        let weak = keyword_classify("How do I fix this?");
        let strong = keyword_classify("How do I debug this?");
        assert_eq!(weak.primary_class, TaskClass::Debug);
        assert!(weak.primary_confidence < strong.primary_confidence);
        // 0.5 / 0.75
        assert_close(weak.primary_confidence, 2.0 / 3.0);
    }

    #[test]
    fn keyword_classify_strong_signal_outweighs_weak_one() {
        // "fix" (weak debug) vs "readme" (strong writing).
        let result = keyword_classify("Fix the typo in the README");
        assert_eq!(result.primary_class, TaskClass::Writing);
        // 1.0/1.75 - 0.5/1.75 ≈ 0.286 < 0.3 → debug recorded as secondary.
        assert_eq!(result.secondary_class, Some(TaskClass::Debug));
        assert_close(result.primary_confidence, 1.0 / 1.75);
        assert_close(result.secondary_confidence.unwrap(), 0.5 / 1.75);
    }

    #[test]
    fn keyword_classify_accumulates_signals_within_a_class() {
        // "system" and "diagram" both point at architecture; "risk" is a
        // single weak compliance hint.
        let result = keyword_classify("Draw a system diagram and note any risk");
        assert_eq!(result.primary_class, TaskClass::Architecture);
        assert!(result.secondary_class.is_none());
    }

    #[test]
    fn keyword_classify_repeated_keyword_counts_once() {
        let once = keyword_classify("error");
        let many = keyword_classify("error error error error");
        assert_close(once.primary_confidence, many.primary_confidence);
    }

    #[test]
    fn keyword_classify_tie_records_both_classes() {
        // Equal strong signals: debug wins the tie-break, architecture is
        // kept as secondary so both retrieval profiles run.
        let result = keyword_classify("debug the architecture");
        assert_eq!(result.primary_class, TaskClass::Debug);
        assert_eq!(result.secondary_class, Some(TaskClass::Architecture));
        assert_close(
            result.primary_confidence,
            result.secondary_confidence.unwrap(),
        );
    }

    #[test]
    fn keyword_classify_confidences_are_bounded() {
        for query in [
            "error bug crash exception debug architecture audit write",
            "system",
            "nothing relevant",
        ] {
            let r = keyword_classify(query);
            assert!((0.0..=1.0).contains(&r.primary_confidence));
            if let Some(s) = r.secondary_confidence {
                assert!(s <= r.primary_confidence);
            }
        }
    }

    // -- classify_intent: LLM path (wiremock) -------------------------------

    fn test_config(server_uri: &str) -> (LlmClient, LlmConfig) {
        let config = LlmConfig {
            ollama_url: server_uri.to_string(),
            extraction_model: "test-model".to_string(),
            classification_model: "test-model".to_string(),
            embedding_model: "nomic-embed-text".to_string(),
            azure_openai_url: None,
            azure_openai_key: None,
            extraction_timeout_secs: None,
        };
        let client = LlmClient::new(&config).expect("should build client");
        (client, config)
    }

    fn chat_completion(content: serde_json::Value) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{ "message": { "content": content.to_string() } }]
        }))
    }

    #[tokio::test]
    async fn classify_intent_sends_schema_constrained_request() {
        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(body_partial_json(json!({
                "model": "test-model",
                "response_format": {
                    "type": "json_schema",
                    "json_schema": {
                        "name": "intent_classification",
                        "schema": classification_schema()
                    }
                }
            })))
            .respond_with(chat_completion(json!({
                "classes": [
                    {"class": "chat", "confidence": 0.9},
                    {"class": "debug", "confidence": 0.1}
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let (client, config) = test_config(&server.uri());
        let output = classify_intent(&client, &config, "hi").await;
        assert_eq!(output.result.primary_class, TaskClass::Chat);
        assert_eq!(output.model, "test-model");
    }

    #[test]
    fn classification_schema_enumerates_every_task_class() {
        let schema = classification_schema();
        let enum_values = schema["properties"]["classes"]["items"]["properties"]["class"]["enum"]
            .as_array()
            .expect("class enum")
            .iter()
            .map(|v| {
                v.as_str()
                    .unwrap()
                    .parse::<TaskClass>()
                    .expect("valid class")
            })
            .collect::<Vec<_>>();
        assert_eq!(enum_values, CLASS_ORDER.to_vec());
    }

    /// The LLM is asked even when the query contains keywords; keywords no
    /// longer short-circuit with confidence 1.0.
    #[tokio::test]
    async fn classify_intent_llm_overrides_keyword_signal() {
        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(chat_completion(json!({
                "classes": [
                    {"class": "architecture", "confidence": 0.80},
                    {"class": "debug", "confidence": 0.10},
                    {"class": "compliance", "confidence": 0.04},
                    {"class": "writing", "confidence": 0.03},
                    {"class": "chat", "confidence": 0.03}
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let (client, config) = test_config(&server.uri());
        // "error" is a strong debug keyword, but the question is about
        // how the error-handling layer is designed.
        let output = classify_intent(
            &client,
            &config,
            "How is error handling layered across the services?",
        )
        .await;

        assert_eq!(output.result.primary_class, TaskClass::Architecture);
        assert_close(output.result.primary_confidence, 0.80);
        assert!(output.result.secondary_class.is_none());
        assert_eq!(output.model, "test-model");
    }

    #[tokio::test]
    async fn classify_intent_llm_handles_query_without_keywords() {
        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(chat_completion(json!({
                "classes": [
                    {"class": "debug", "confidence": 0.55},
                    {"class": "architecture", "confidence": 0.30},
                    {"class": "compliance", "confidence": 0.05},
                    {"class": "writing", "confidence": 0.05},
                    {"class": "chat", "confidence": 0.05}
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let (client, config) = test_config(&server.uri());
        let output = classify_intent(
            &client,
            &config,
            "Why does the login page spin forever after I submit?",
        )
        .await;

        assert_eq!(output.result.primary_class, TaskClass::Debug);
        assert_close(output.result.primary_confidence, 0.55);
        // Gap 0.25 < 0.3 → secondary recorded.
        assert_eq!(output.result.secondary_class, Some(TaskClass::Architecture));
        assert_close(output.result.secondary_confidence.unwrap(), 0.30);
    }

    #[tokio::test]
    async fn classify_intent_llm_low_confidence_defaults_to_chat() {
        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(chat_completion(json!({
                "classes": [
                    {"class": "debug", "confidence": 0.05},
                    {"class": "architecture", "confidence": 0.04},
                    {"class": "compliance", "confidence": 0.03},
                    {"class": "writing", "confidence": 0.02},
                    {"class": "chat", "confidence": 0.01}
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let (client, config) = test_config(&server.uri());
        let output = classify_intent(&client, &config, "hmm").await;
        assert_eq!(output.result.primary_class, TaskClass::Chat);
        assert_close(output.result.primary_confidence, 0.0);
        assert_eq!(output.model, "test-model");
    }

    // -- classify_intent: keyword fallback ----------------------------------

    #[tokio::test]
    async fn classify_intent_falls_back_to_keywords_on_unparseable_output() {
        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{ "message": { "content": "I don't know how to classify this" } }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let (client, config) = test_config(&server.uri());
        let output = classify_intent(&client, &config, "There is a bug in the parser").await;

        assert_eq!(output.result.primary_class, TaskClass::Debug);
        assert_close(output.result.primary_confidence, 0.8);
        assert_eq!(output.model, KEYWORD_FALLBACK_MODEL);
    }

    #[tokio::test]
    async fn classify_intent_falls_back_to_keywords_on_client_error() {
        let server = MockServer::start().await;

        // 4xx is not retried, so this fails fast.
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(404).set_body_string("model not found"))
            .expect(1)
            .mount(&server)
            .await;

        let (client, config) = test_config(&server.uri());
        let output = classify_intent(&client, &config, "Draft the release notes").await;

        assert_eq!(output.result.primary_class, TaskClass::Writing);
        assert_eq!(output.model, KEYWORD_FALLBACK_MODEL);
    }

    #[tokio::test]
    async fn classify_intent_falls_back_when_ollama_unreachable() {
        // Nothing listens on port 1; with no Azure fallback configured the
        // LLM call fails with a connection error after its retries.
        let (client, config) = test_config("http://127.0.0.1:1");
        let output = classify_intent(&client, &config, "Show the audit trail").await;

        assert_eq!(output.result.primary_class, TaskClass::Compliance);
        assert_eq!(output.model, KEYWORD_FALLBACK_MODEL);

        let output = classify_intent(&client, &config, "Hello there").await;
        assert_eq!(output.result.primary_class, TaskClass::Chat);
        assert_close(output.result.primary_confidence, 0.0);
        assert_eq!(output.model, KEYWORD_FALLBACK_MODEL);
    }

    // -- parse_classification_response --------------------------------------

    #[test]
    fn parse_response_with_clear_primary() {
        let value = json!({
            "classes": [
                {"class": "debug", "confidence": 0.85},
                {"class": "architecture", "confidence": 0.05},
                {"class": "compliance", "confidence": 0.03},
                {"class": "writing", "confidence": 0.02},
                {"class": "chat", "confidence": 0.05}
            ]
        });

        let output = parse_classification_response(&value, "gemma4:e4b").expect("should parse");
        assert_eq!(output.result.primary_class, TaskClass::Debug);
        assert!((output.result.primary_confidence - 0.85).abs() < f64::EPSILON);
        // Gap is 0.85 - 0.05 = 0.80 >= 0.3, so no secondary.
        assert!(output.result.secondary_class.is_none());
        assert!(output.result.secondary_confidence.is_none());
        assert_eq!(output.model, "gemma4:e4b");
    }

    #[test]
    fn parse_response_with_close_secondary() {
        let value = json!({
            "classes": [
                {"class": "debug", "confidence": 0.45},
                {"class": "architecture", "confidence": 0.35},
                {"class": "compliance", "confidence": 0.10},
                {"class": "writing", "confidence": 0.05},
                {"class": "chat", "confidence": 0.05}
            ]
        });

        let output = parse_classification_response(&value, "gemma4:e4b").expect("should parse");
        assert_eq!(output.result.primary_class, TaskClass::Debug);
        assert!((output.result.primary_confidence - 0.45).abs() < f64::EPSILON);
        // Gap is 0.45 - 0.35 = 0.10 < 0.3, so secondary is present.
        assert_eq!(output.result.secondary_class, Some(TaskClass::Architecture));
        assert!((output.result.secondary_confidence.unwrap() - 0.35).abs() < f64::EPSILON);
    }

    #[test]
    fn parse_response_with_exact_threshold_gap() {
        // Gap of exactly 0.3 should suppress secondary (>= 0.3 means no secondary).
        let value = json!({
            "classes": [
                {"class": "writing", "confidence": 0.60},
                {"class": "chat", "confidence": 0.30},
                {"class": "debug", "confidence": 0.05},
                {"class": "architecture", "confidence": 0.03},
                {"class": "compliance", "confidence": 0.02}
            ]
        });

        let output = parse_classification_response(&value, "gemma4:e4b").expect("should parse");
        assert_eq!(output.result.primary_class, TaskClass::Writing);
        // Gap is 0.60 - 0.30 = 0.30 >= 0.3, so no secondary.
        assert!(output.result.secondary_class.is_none());
    }

    #[test]
    fn parse_response_defaults_to_chat_on_empty_classes() {
        let value = json!({"classes": []});

        let output = parse_classification_response(&value, "gemma4:e4b").expect("should parse");
        assert_eq!(output.result.primary_class, TaskClass::Chat);
        assert!((output.result.primary_confidence - 0.0).abs() < f64::EPSILON);
    }

    #[test]
    fn parse_response_defaults_to_chat_on_very_low_confidence() {
        let value = json!({
            "classes": [
                {"class": "debug", "confidence": 0.05},
                {"class": "architecture", "confidence": 0.03},
                {"class": "compliance", "confidence": 0.01},
                {"class": "writing", "confidence": 0.005},
                {"class": "chat", "confidence": 0.005}
            ]
        });

        let output = parse_classification_response(&value, "gemma4:e4b").expect("should parse");
        assert_eq!(output.result.primary_class, TaskClass::Chat);
        assert!((output.result.primary_confidence - 0.0).abs() < f64::EPSILON);
    }

    #[test]
    fn parse_response_handles_unknown_class_name() {
        let value = json!({
            "classes": [
                {"class": "unknown_class", "confidence": 0.90},
                {"class": "debug", "confidence": 0.10}
            ]
        });

        let output = parse_classification_response(&value, "gemma4:e4b").expect("should parse");
        // Unknown class defaults to Chat.
        assert_eq!(output.result.primary_class, TaskClass::Chat);
    }

    #[test]
    fn parse_response_from_string_value() {
        let json_text = r#"{"classes": [{"class": "compliance", "confidence": 0.90}, {"class": "debug", "confidence": 0.05}, {"class": "architecture", "confidence": 0.02}, {"class": "writing", "confidence": 0.02}, {"class": "chat", "confidence": 0.01}]}"#;
        let value = serde_json::Value::String(json_text.to_string());

        let output =
            parse_classification_response(&value, "gemma4:e4b").expect("should parse from string");
        assert_eq!(output.result.primary_class, TaskClass::Compliance);
    }

    #[test]
    fn parse_response_from_fenced_string() {
        let json_text = "```json\n{\"classes\": [{\"class\": \"writing\", \"confidence\": 0.80}, {\"class\": \"chat\", \"confidence\": 0.20}]}\n```";
        let value = serde_json::Value::String(json_text.to_string());

        let output = parse_classification_response(&value, "gemma4:e4b")
            .expect("should parse from fenced string");
        assert_eq!(output.result.primary_class, TaskClass::Writing);
    }

    #[test]
    fn parse_response_errors_on_invalid_json() {
        let value = json!({"error": "bad request"});

        let err = parse_classification_response(&value, "gemma4:e4b").unwrap_err();
        assert!(matches!(err, ClassificationError::Deserialization(_)));
    }

    // -- deserialize_response -----------------------------------------------

    #[test]
    fn deserialize_response_from_object() {
        let value = json!({
            "classes": [
                {"class": "chat", "confidence": 1.0}
            ]
        });

        let resp = deserialize_response(&value).expect("should deserialize");
        assert_eq!(resp.classes.len(), 1);
        assert_eq!(resp.classes[0].class, "chat");
    }

    #[test]
    fn deserialize_response_from_string() {
        let json_text = r#"{"classes": [{"class": "debug", "confidence": 0.9}]}"#;
        let value = serde_json::Value::String(json_text.to_string());

        let resp = deserialize_response(&value).expect("should deserialize from string");
        assert_eq!(resp.classes.len(), 1);
    }

    #[test]
    fn deserialize_response_errors_on_non_json() {
        let value = serde_json::Value::Number(42.into());
        let err = deserialize_response(&value).unwrap_err();
        assert!(matches!(err, ClassificationError::Deserialization(_)));
    }

    // -- ClassificationError display ----------------------------------------

    #[test]
    fn classification_error_display_messages() {
        let err = ClassificationError::Deserialization("bad json".into());
        assert!(err.to_string().contains("bad json"));
    }

    // -- confidence gap edge cases ------------------------------------------

    #[test]
    fn confidence_gap_just_below_threshold() {
        // Gap of 0.29 < 0.3, so secondary should be present.
        let value = json!({
            "classes": [
                {"class": "architecture", "confidence": 0.50},
                {"class": "debug", "confidence": 0.21},
                {"class": "compliance", "confidence": 0.15},
                {"class": "writing", "confidence": 0.10},
                {"class": "chat", "confidence": 0.04}
            ]
        });

        let output = parse_classification_response(&value, "test").expect("should parse");
        assert_eq!(output.result.primary_class, TaskClass::Architecture);
        assert_eq!(output.result.secondary_class, Some(TaskClass::Debug));
    }

    #[test]
    fn confidence_gap_just_above_threshold() {
        // Gap of 0.31 >= 0.3, so no secondary.
        let value = json!({
            "classes": [
                {"class": "architecture", "confidence": 0.51},
                {"class": "debug", "confidence": 0.20},
                {"class": "compliance", "confidence": 0.15},
                {"class": "writing", "confidence": 0.10},
                {"class": "chat", "confidence": 0.04}
            ]
        });

        let output = parse_classification_response(&value, "test").expect("should parse");
        assert_eq!(output.result.primary_class, TaskClass::Architecture);
        assert!(output.result.secondary_class.is_none());
    }
}
