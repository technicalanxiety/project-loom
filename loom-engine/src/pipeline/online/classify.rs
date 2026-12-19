//! Intent classification stage for the online pipeline.
//!
//! Classifies user queries into one of five [`TaskClass`] variants to
//! determine retrieval strategy. Delegates to the [`llm::classification`]
//! module (schema-constrained LLM call, keyword fallback when the LLM is
//! unavailable), then logs the classification result (primary class,
//! secondary class, confidence scores) via [`tracing`] for audit purposes.
//!
//! # Pipeline Position
//!
//! ```text
//! loom_think → **classify** → namespace → retrieve → weight → rank → compile
//! ```

use std::time::Instant;

use crate::config::LlmConfig;
use crate::llm::classification;
use crate::llm::client::LlmClient;
use crate::types::classification::{ClassificationResult, TaskClass};

// ---------------------------------------------------------------------------
// Stage output
// ---------------------------------------------------------------------------

/// Output of the classification pipeline stage.
///
/// Carries the classification result along with timing and model provenance
/// for downstream audit logging.
#[derive(Debug, Clone)]
pub struct ClassifyStageOutput {
    /// The classification result with primary/secondary classes and scores.
    pub result: ClassificationResult,
    /// The model identifier used for classification (e.g. "gemma4:e4b", or
    /// "keyword_fallback" when the LLM was unavailable).
    pub model: String,
    /// Wall-clock time spent in the classification stage (milliseconds).
    pub latency_ms: u64,
}

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Run the intent classification stage of the online pipeline.
///
/// Delegates to [`classification::classify_intent`], which never fails: if
/// the LLM is unavailable it falls back to keyword classification. Logs the
/// result (primary class, optional secondary class, confidence scores,
/// model, latency) via structured tracing.
#[tracing::instrument(skip(client, config), fields(stage = "classify"))]
pub async fn classify_query(
    client: &LlmClient,
    config: &LlmConfig,
    query: &str,
) -> ClassifyStageOutput {
    let start = Instant::now();

    let output = classification::classify_intent(client, config, query).await;

    let latency_ms = start.elapsed().as_millis() as u64;

    tracing::info!(
        primary_class = %output.result.primary_class,
        primary_confidence = output.result.primary_confidence,
        secondary_class = output
            .result
            .secondary_class
            .as_ref()
            .map(|c| c.to_string())
            .unwrap_or_default(),
        secondary_confidence = output.result.secondary_confidence.unwrap_or(0.0),
        model = %output.model,
        latency_ms,
        "classification stage complete"
    );

    ClassifyStageOutput {
        result: output.result,
        model: output.model,
        latency_ms,
    }
}

/// Apply a task class override, bypassing classification entirely.
///
/// Used when the caller provides an explicit `task_class_override` in the
/// `loom_think` request. Returns a [`ClassifyStageOutput`] with confidence
/// 1.0 and no secondary class.
pub fn apply_override(task_class: TaskClass) -> ClassifyStageOutput {
    tracing::info!(
        primary_class = %task_class,
        model = "override",
        "classification overridden by caller"
    );

    ClassifyStageOutput {
        result: ClassificationResult {
            primary_class: task_class,
            secondary_class: None,
            primary_confidence: 1.0,
            secondary_confidence: None,
        },
        model: "override".to_string(),
        latency_ms: 0,
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::classification::KEYWORD_FALLBACK_MODEL;
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// Build a test `LlmClient` + `LlmConfig` pointing at the given mock
    /// server URI.
    fn test_fixtures(server_uri: &str) -> (LlmClient, LlmConfig) {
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

    async fn mount_llm_classes(server: &MockServer, classes: serde_json::Value) {
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{
                    "message": { "content": json!({ "classes": classes }).to_string() }
                }]
            })))
            .expect(1)
            .mount(server)
            .await;
    }

    // -- classify_query via the LLM -----------------------------------------

    #[tokio::test]
    async fn classify_query_uses_llm_with_secondary() {
        let server = MockServer::start().await;
        mount_llm_classes(
            &server,
            json!([
                {"class": "architecture", "confidence": 0.50},
                {"class": "debug", "confidence": 0.30},
                {"class": "compliance", "confidence": 0.10},
                {"class": "writing", "confidence": 0.05},
                {"class": "chat", "confidence": 0.05}
            ]),
        )
        .await;

        let (client, config) = test_fixtures(&server.uri());
        let output = classify_query(&client, &config, "How does the project work?").await;

        assert_eq!(output.result.primary_class, TaskClass::Architecture);
        // Gap is 0.50 - 0.30 = 0.20 < 0.3, so secondary should be present.
        assert_eq!(output.result.secondary_class, Some(TaskClass::Debug));
        assert!((output.result.secondary_confidence.unwrap() - 0.30).abs() < f64::EPSILON);
        assert_eq!(output.model, "test-model");
    }

    #[tokio::test]
    async fn classify_query_uses_llm_without_secondary() {
        let server = MockServer::start().await;
        mount_llm_classes(
            &server,
            json!([
                {"class": "debug", "confidence": 0.85},
                {"class": "architecture", "confidence": 0.05},
                {"class": "compliance", "confidence": 0.04},
                {"class": "writing", "confidence": 0.03},
                {"class": "chat", "confidence": 0.03}
            ]),
        )
        .await;

        let (client, config) = test_fixtures(&server.uri());
        let output = classify_query(&client, &config, "Tell me about the project").await;

        assert_eq!(output.result.primary_class, TaskClass::Debug);
        // Gap is 0.85 - 0.05 = 0.80 >= 0.3, so no secondary.
        assert!(output.result.secondary_class.is_none());
    }

    /// Keywords in the query no longer bypass the LLM.
    #[tokio::test]
    async fn classify_query_keyword_query_still_calls_llm() {
        let server = MockServer::start().await;
        mount_llm_classes(
            &server,
            json!([
                {"class": "writing", "confidence": 0.70},
                {"class": "debug", "confidence": 0.20},
                {"class": "architecture", "confidence": 0.04},
                {"class": "compliance", "confidence": 0.03},
                {"class": "chat", "confidence": 0.03}
            ]),
        )
        .await;

        let (client, config) = test_fixtures(&server.uri());
        let output = classify_query(
            &client,
            &config,
            "Write up the postmortem for last night's crash",
        )
        .await;

        assert_eq!(output.result.primary_class, TaskClass::Writing);
        assert_eq!(output.model, "test-model");
    }

    #[tokio::test]
    async fn classify_query_defaults_to_chat_for_ambiguous_input() {
        let server = MockServer::start().await;
        mount_llm_classes(
            &server,
            json!([
                {"class": "debug", "confidence": 0.05},
                {"class": "architecture", "confidence": 0.04},
                {"class": "compliance", "confidence": 0.03},
                {"class": "writing", "confidence": 0.02},
                {"class": "chat", "confidence": 0.01}
            ]),
        )
        .await;

        let (client, config) = test_fixtures(&server.uri());
        let output = classify_query(&client, &config, "hello there").await;

        assert_eq!(output.result.primary_class, TaskClass::Chat);
        assert!(output.result.secondary_class.is_none());
    }

    // -- classify_query keyword fallback ------------------------------------

    #[tokio::test]
    async fn classify_query_falls_back_to_keywords_when_llm_fails() {
        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(400).set_body_string("bad request"))
            .mount(&server)
            .await;

        let (client, config) = test_fixtures(&server.uri());

        let cases = [
            ("There is an error in the code", TaskClass::Debug),
            ("Explain the system architecture", TaskClass::Architecture),
            ("Run the compliance audit", TaskClass::Compliance),
            ("Write a summary of the project", TaskClass::Writing),
            ("Add a prefix to the route", TaskClass::Chat),
        ];
        for (query, expected) in cases {
            let output = classify_query(&client, &config, query).await;
            assert_eq!(output.result.primary_class, expected, "query: {query}");
            assert_eq!(output.model, KEYWORD_FALLBACK_MODEL);
        }
    }

    // -- apply_override -----------------------------------------------------

    #[test]
    fn apply_override_produces_consistent_output_for_all_classes() {
        for class in [
            TaskClass::Debug,
            TaskClass::Architecture,
            TaskClass::Compliance,
            TaskClass::Writing,
            TaskClass::Chat,
        ] {
            let output = apply_override(class.clone());
            assert_eq!(output.result.primary_class, class);
            assert!((output.result.primary_confidence - 1.0).abs() < f64::EPSILON);
            assert!(output.result.secondary_class.is_none());
            assert!(output.result.secondary_confidence.is_none());
            assert_eq!(output.model, "override");
            assert_eq!(output.latency_ms, 0);
        }
    }
}
