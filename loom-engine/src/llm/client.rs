//! Ollama HTTP client with Azure OpenAI fallback.
//!
//! Provides a unified [`LlmClient`] that talks to Ollama's OpenAI-compatible
//! API (`/v1/chat/completions`, `/v1/embeddings`) and falls back to Azure
//! OpenAI when Ollama is unreachable (connection error or timeout).
//!
//! Calls retry transient failures (5xx, 429, connection errors) with
//! exponential backoff; a request that times out is not
//! retried. Structured logging via [`tracing`].

use std::time::Duration;

use reqwest::StatusCode;
use serde_json::json;
use thiserror::Error;

use crate::config::LlmConfig;

// ---------------------------------------------------------------------------
// Error type
// ---------------------------------------------------------------------------

/// Errors produced by the LLM client layer.
#[derive(Debug, Error)]
pub enum LlmError {
    /// An HTTP-level error from reqwest (connection refused, DNS, TLS,
    /// timeout). The message includes the source chain because reqwest's own
    /// Display stops at "error sending request" and hides the cause.
    #[error("HTTP request failed: {}", error_chain(.0))]
    Http(#[from] reqwest::Error),

    /// The upstream API returned a non-2xx status code.
    #[error("API returned status {status}: {body}")]
    ApiError {
        /// HTTP status code.
        status: u16,
        /// Response body (truncated to 512 chars).
        body: String,
    },

    /// Failed to parse the upstream JSON response.
    #[error("failed to parse response JSON: {0}")]
    Parse(String),

    /// Generation stopped at the output cap (`finish_reason: length`):
    /// [`MAX_OUTPUT_TOKENS`], or [`THINKING_MAX_OUTPUT_TOKENS`] with
    /// thinking on. The JSON is cut off. The counts tell a loop apart from
    /// reasoning that ran long: all reasoning and no content means the model
    /// never got to the answer.
    #[error(
        "output hit the token cap ({reasoning_chars} reasoning chars, \
         {content_chars} content chars)"
    )]
    OutputTruncated {
        /// Characters of reasoning returned before the cap.
        reasoning_chars: usize,
        /// Characters of answer content returned before the cap.
        content_chars: usize,
    },

    /// All retry attempts (including fallback) were exhausted.
    #[error("all retries exhausted: {0}")]
    RetriesExhausted(String),
}

// ---------------------------------------------------------------------------
// Client
// ---------------------------------------------------------------------------

/// Maximum number of retry attempts per provider (Ollama or Azure).
const MAX_RETRIES: u32 = 3;

/// Maximum number of retry attempts for Azure OpenAI rate limits.
/// Uses escalating backoff: 1s, 2s, 4s, 8s, 16s.
const AZURE_RATE_LIMIT_MAX_RETRIES: u32 = 5;

/// Timeout for every call except thinking (extraction) calls, which use
/// `EXTRACTION_TIMEOUT_SECS` instead. Classification and synthesis return
/// in seconds to a couple of minutes; embeddings in under a second.
///
/// A timeout is not retried in-client: the same prompt on the same model
/// will time out again, and retrying tripled the time each poison episode
/// held the worker (3 × 300s per attempt). The episode worker's backoff
/// (ADR-007) owns retrying it.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(300);

/// Upper bound on generated tokens per chat call with [`Thinking::Off`].
/// Ends a runaway generation with a named error rather than a timeout. Real output is a few hundred to ~2K
/// tokens.
const MAX_OUTPUT_TOKENS: u32 = 4096;

/// Output cap for calls with [`Thinking::On`], where the reasoning counts
/// toward it. Qwen3.8 typically uses 6–10K tokens, but on episodes with 50+
/// entities it drafts and re-checks the whole fact list in its reasoning,
/// and some samples need more than 12K before the JSON starts. Prompt plus
/// cap must fit the model's context: the 32K Qwen build leaves room for this
/// on top of a ~12K-token prompt. The cap still ends a runaway with a named
/// error whether or not a timeout is set.
const THINKING_MAX_OUTPUT_TOKENS: u32 = 20_480;

/// Whether a thinking model (gemma4, Qwen3.x) reasons before answering an
/// Ollama chat call. Models that don't think ignore it, and the Azure
/// fallback always gets a plain body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Thinking {
    /// Answer directly (`reasoning_effort: "none"`), temperature 0.1. For
    /// classification and synthesis, where speed matters more.
    Off,
    /// Reason first, at the sampling set in the model's Modelfile (each
    /// family publishes its own: gemma4 1.0/0.95, Qwen3.8 0.6/0.95). At
    /// temperature 0.1 gemma4's reasoning loops until the cap. Used for
    /// extraction: on hand-labelled episodes it cut wrong facts from 40%
    /// to 16%, at about eight times the latency.
    On,
}

/// Base delay for exponential backoff (doubles each retry).
const BACKOFF_BASE: Duration = Duration::from_millis(500);

/// Base delay for Azure rate limit backoff (1 second, doubles each retry).
const AZURE_RATE_LIMIT_BACKOFF_BASE: Duration = Duration::from_secs(1);

/// Unified LLM client wrapping reqwest with Ollama primary and Azure OpenAI
/// fallback.
#[derive(Debug, Clone)]
pub struct LlmClient {
    /// Underlying HTTP client. Timeouts are set per request.
    http: reqwest::Client,
    /// Timeout for all calls except thinking calls.
    request_timeout: Duration,
    /// Timeout for [`Thinking::On`] calls; `None` waits indefinitely, which
    /// the episode worker's claim deadline still bounds.
    thinking_timeout: Option<Duration>,
    /// Ollama base URL (e.g. `http://ollama:11434`).
    ollama_url: String,
    /// Azure OpenAI fallback; `None` disables fallback entirely.
    azure: Option<AzureFallback>,
}

/// Azure OpenAI endpoint and key. Only constructed when both are set.
#[derive(Debug, Clone)]
struct AzureFallback {
    url: String,
    key: String,
}

impl LlmClient {
    /// Create a new [`LlmClient`] from the application's [`LlmConfig`].
    ///
    /// Calls use [`REQUEST_TIMEOUT`], thinking calls the configured
    /// extraction timeout.
    pub fn new(config: &LlmConfig) -> Result<Self, LlmError> {
        Self::with_timeout(config, REQUEST_TIMEOUT)
    }

    /// Construct with an explicit non-thinking request timeout. Private so
    /// it stays fixed in production; tests use it to exercise the timeout
    /// path without waiting 300s.
    fn with_timeout(config: &LlmConfig, timeout: Duration) -> Result<Self, LlmError> {
        // Ensure the rustls crypto provider is installed before reqwest
        // attempts any TLS handshake. reqwest is compiled with
        // `rustls-no-provider` so that aws-lc-sys is not pulled in; callers
        // must install a provider themselves. Idempotent — safe to call from
        // tests that construct multiple LlmClients and from main() which
        // also calls it. `crate::crypto` resolves both when compiled as
        // part of the library and as part of the binary (both crate roots
        // declare `mod crypto`).
        crate::crypto::ensure_crypto_provider();

        let http = reqwest::Client::builder().build()?;

        let azure = match (&config.azure_openai_url, &config.azure_openai_key) {
            (Some(url), Some(key)) => Some(AzureFallback {
                url: url.trim_end_matches('/').to_string(),
                key: key.clone(),
            }),
            (None, None) => None,
            _ => {
                tracing::warn!(
                    "only one of AZURE_OPENAI_URL / AZURE_OPENAI_KEY is set — Azure OpenAI fallback disabled"
                );
                None
            }
        };

        Ok(Self {
            http,
            request_timeout: timeout,
            thinking_timeout: config.extraction_timeout_secs.map(Duration::from_secs),
            ollama_url: config.ollama_url.trim_end_matches('/').to_string(),
            azure,
        })
    }

    // -- public API ---------------------------------------------------------

    /// Send a chat completion request and return the assistant's response as
    /// a [`serde_json::Value`].
    ///
    /// Tries Ollama first with retries. On connection error or timeout the
    /// client falls back to Azure OpenAI (if configured), using
    /// `gpt-4.1-mini` as the model.
    pub async fn call_llm(
        &self,
        model: &str,
        system_prompt: &str,
        user_prompt: &str,
    ) -> Result<serde_json::Value, LlmError> {
        self.call_llm_internal(model, system_prompt, user_prompt, None, Thinking::Off)
            .await
    }

    /// Send a chat completion request constrained to a JSON Schema.
    ///
    /// Identical to [`call_llm`] except the request body includes
    /// `response_format: {"type": "json_schema", "json_schema": {...}}`.
    /// On Ollama ≥ 0.5 and Azure OpenAI this forces the model to emit
    /// output conforming to `schema` via constrained generation
    /// (llama.cpp GBNF on the Ollama side). Eliminates the parse-failure
    /// mode that free-form prompting produces on smaller models. See
    /// ADR-011.
    ///
    /// Ollama reads only `json_schema.schema`; the `name` and `strict`
    /// fields are passed through for OpenAI/Azure compatibility but are
    /// no-ops on the Ollama path. Schema features that GBNF cannot
    /// enforce (regex `pattern`, `format` keywords, recursive `$ref`)
    /// are silently dropped — keep schemas to objects, arrays, enums,
    /// and primitive types.
    pub async fn call_llm_with_schema(
        &self,
        model: &str,
        system_prompt: &str,
        user_prompt: &str,
        schema_name: &str,
        schema: &serde_json::Value,
        thinking: Thinking,
    ) -> Result<serde_json::Value, LlmError> {
        self.call_llm_internal(
            model,
            system_prompt,
            user_prompt,
            Some((schema_name, schema)),
            thinking,
        )
        .await
    }

    /// Internal dispatch shared by [`call_llm`] and [`call_llm_with_schema`].
    async fn call_llm_internal(
        &self,
        model: &str,
        system_prompt: &str,
        user_prompt: &str,
        schema: Option<(&str, &serde_json::Value)>,
        thinking: Thinking,
    ) -> Result<serde_json::Value, LlmError> {
        let body = build_ollama_chat_body(model, system_prompt, user_prompt, schema, thinking);

        let timeout = match thinking {
            Thinking::On => self.thinking_timeout,
            Thinking::Off => Some(self.request_timeout),
        };
        let ollama_endpoint = format!("{}/v1/chat/completions", self.ollama_url);
        match self
            .post_with_retry(&ollama_endpoint, &body, None, timeout)
            .await
        {
            Ok(resp) => parse_chat_response(&resp),
            Err(e) => match &self.azure {
                Some(azure) if is_connection_error(&e) => {
                    tracing::warn!(
                        error = %e,
                        "Ollama unreachable, attempting Azure OpenAI fallback"
                    );
                    self.call_llm_azure_internal(azure, system_prompt, user_prompt, schema)
                        .await
                }
                _ => Err(e),
            },
        }
    }

    /// Generate an embedding vector for the given `input` text.
    ///
    /// Tries Ollama first with retries. Falls back to Azure OpenAI on
    /// connection errors.
    ///
    /// If Ollama returns HTTP 400 "the input length exceeds the context
    /// length" (which happens when `truncate: true` is silently ignored by
    /// the running Ollama version), this method retries once with the input
    /// halved by character count. Callers are expected to pre-truncate to
    /// [`crate::llm::embeddings::EMBED_CHAR_LIMIT`]; the halved-retry is a
    /// last-resort defence for content whose token density exceeds the
    /// 1 char/token worst-case estimate (e.g. 4-byte Unicode that the
    /// tokenizer decomposes into individual bytes). See ADR-011.
    pub async fn call_embeddings(&self, model: &str, input: &str) -> Result<Vec<f32>, LlmError> {
        match self.call_embeddings_inner(model, input).await {
            Err(ref e) if is_context_length_error(e) => {
                let half_chars = input.chars().count() / 2;
                let truncated = match input.char_indices().nth(half_chars) {
                    Some((byte_idx, _)) => &input[..byte_idx],
                    None => input,
                };
                tracing::warn!(
                    original_chars = input.chars().count(),
                    retry_chars = truncated.chars().count(),
                    "embedding input exceeded model context window — retrying with halved input"
                );
                self.call_embeddings_inner(model, truncated).await
            }
            other => other,
        }
    }

    /// Inner implementation for [`call_embeddings`] — a single attempt
    /// without the context-length retry wrapper.
    async fn call_embeddings_inner(&self, model: &str, input: &str) -> Result<Vec<f32>, LlmError> {
        let body = json!({
            "model": model,
            "input": input,
            "truncate": true,
        });

        let ollama_endpoint = format!("{}/v1/embeddings", self.ollama_url);
        match self
            .post_with_retry(&ollama_endpoint, &body, None, Some(self.request_timeout))
            .await
        {
            Ok(resp) => parse_embedding_response(&resp),
            Err(e) => match &self.azure {
                Some(azure) if is_connection_error(&e) => {
                    tracing::warn!(
                        error = %e,
                        "Ollama unreachable for embeddings, attempting Azure OpenAI fallback"
                    );
                    self.call_embeddings_azure(azure, input).await
                }
                _ => Err(e),
            },
        }
    }

    // -- Azure fallback -----------------------------------------------------

    /// Chat completion via Azure OpenAI (fallback path).
    ///
    /// Uses extended retry logic for rate limits (429): up to 5 retries
    /// with exponential backoff (1s, 2s, 4s, 8s, 16s). When `schema` is
    /// `Some`, the request includes `response_format: json_schema` and
    /// Azure constrains output via the OpenAI structured-outputs path.
    async fn call_llm_azure_internal(
        &self,
        azure: &AzureFallback,
        system_prompt: &str,
        user_prompt: &str,
        schema: Option<(&str, &serde_json::Value)>,
    ) -> Result<serde_json::Value, LlmError> {
        let body = build_chat_body("gpt-4.1-mini", system_prompt, user_prompt, schema);

        let endpoint = format!("{}/v1/chat/completions", azure.url);
        let resp = self
            .post_with_retry_azure(&endpoint, &body, &azure.key)
            .await?;
        parse_chat_response(&resp)
    }

    /// Embedding generation via Azure OpenAI (fallback path).
    ///
    /// Uses extended retry logic for rate limits (429).
    async fn call_embeddings_azure(
        &self,
        azure: &AzureFallback,
        input: &str,
    ) -> Result<Vec<f32>, LlmError> {
        let body = json!({
            "model": "text-embedding-3-small",
            "input": input,
        });

        let endpoint = format!("{}/v1/embeddings", azure.url);
        let resp = self
            .post_with_retry_azure(&endpoint, &body, &azure.key)
            .await?;
        parse_embedding_response(&resp)
    }

    // -- helpers ------------------------------------------------------------

    /// POST `body` to `url` with exponential-backoff retry.
    ///
    /// If `api_key` is `Some`, it is sent as the `api-key` header (Azure
    /// convention).
    async fn post_with_retry(
        &self,
        url: &str,
        body: &serde_json::Value,
        api_key: Option<&str>,
        timeout: Option<Duration>,
    ) -> Result<serde_json::Value, LlmError> {
        let mut last_err: Option<LlmError> = None;

        for attempt in 0..MAX_RETRIES {
            if attempt > 0 {
                let delay = BACKOFF_BASE * 2u32.pow(attempt - 1);
                tracing::info!(
                    attempt,
                    delay_ms = delay.as_millis() as u64,
                    url,
                    "retrying LLM request"
                );
                tokio::time::sleep(delay).await;
            }

            let mut req = self
                .http
                .post(url)
                .header("Content-Type", "application/json");

            if let Some(key) = api_key {
                req = req.header("api-key", key);
            }
            if let Some(timeout) = timeout {
                req = req.timeout(timeout);
            }

            match req.json(body).send().await {
                Ok(resp) => {
                    let status = resp.status();
                    if status.is_success() {
                        let json: serde_json::Value = resp
                            .json()
                            .await
                            .map_err(|e| LlmError::Parse(e.to_string()))?;
                        tracing::info!(url, status = %status, "LLM request succeeded");
                        return Ok(json);
                    }

                    // Retry on server errors (5xx) and rate limits (429).
                    let body_text = resp.text().await.unwrap_or_default();
                    let body_preview = truncate(&body_text, 512);

                    if status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS {
                        tracing::warn!(
                            url,
                            status = status.as_u16(),
                            attempt,
                            body = %body_preview,
                            "retryable API error"
                        );
                        last_err = Some(LlmError::ApiError {
                            status: status.as_u16(),
                            body: body_preview,
                        });
                        continue;
                    }

                    // Non-retryable client error — bail immediately.
                    return Err(LlmError::ApiError {
                        status: status.as_u16(),
                        body: body_preview,
                    });
                }
                Err(e) => {
                    let err = LlmError::Http(e);
                    if is_timeout(&err) {
                        tracing::warn!(url, attempt, error = %err, "LLM request timed out — not retrying");
                        return Err(err);
                    }
                    tracing::warn!(url, attempt, error = %err, "HTTP request error");
                    last_err = Some(err);
                }
            }
        }

        Err(LlmError::RetriesExhausted(
            last_err
                .map(|e| e.to_string())
                .unwrap_or_else(|| "unknown".to_string()),
        ))
    }

    /// POST with Azure-specific retry logic for rate limits.
    ///
    /// Uses extended backoff for 429 responses: 1s, 2s, 4s, 8s, 16s
    /// (up to [`AZURE_RATE_LIMIT_MAX_RETRIES`] attempts).
    async fn post_with_retry_azure(
        &self,
        url: &str,
        body: &serde_json::Value,
        api_key: &str,
    ) -> Result<serde_json::Value, LlmError> {
        let mut last_err: Option<LlmError> = None;

        for attempt in 0..AZURE_RATE_LIMIT_MAX_RETRIES {
            if attempt > 0 {
                // Use escalating backoff: 1s, 2s, 4s, 8s, 16s.
                let delay = AZURE_RATE_LIMIT_BACKOFF_BASE * 2u32.pow(attempt - 1);
                tracing::info!(
                    attempt,
                    delay_ms = delay.as_millis() as u64,
                    url,
                    "retrying Azure OpenAI request (rate limit backoff)"
                );
                tokio::time::sleep(delay).await;
            }

            let req = self
                .http
                .post(url)
                .timeout(self.request_timeout)
                .header("Content-Type", "application/json")
                .header("api-key", api_key);

            match req.json(body).send().await {
                Ok(resp) => {
                    let status = resp.status();
                    if status.is_success() {
                        let json: serde_json::Value = resp
                            .json()
                            .await
                            .map_err(|e| LlmError::Parse(e.to_string()))?;
                        tracing::info!(url, status = %status, "Azure OpenAI request succeeded");
                        return Ok(json);
                    }

                    let body_text = resp.text().await.unwrap_or_default();
                    let body_preview = truncate(&body_text, 512);

                    // Retry on 429 (rate limit) and 5xx (server errors).
                    if status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
                        tracing::warn!(
                            url,
                            status = status.as_u16(),
                            attempt,
                            body = %body_preview,
                            "Azure OpenAI retryable error"
                        );
                        last_err = Some(LlmError::ApiError {
                            status: status.as_u16(),
                            body: body_preview,
                        });
                        continue;
                    }

                    return Err(LlmError::ApiError {
                        status: status.as_u16(),
                        body: body_preview,
                    });
                }
                Err(e) => {
                    let err = LlmError::Http(e);
                    if is_timeout(&err) {
                        tracing::warn!(url, attempt, error = %err, "Azure OpenAI request timed out — not retrying");
                        return Err(err);
                    }
                    tracing::warn!(url, attempt, error = %err, "Azure OpenAI HTTP request error");
                    last_err = Some(err);
                }
            }
        }

        Err(LlmError::RetriesExhausted(
            last_err
                .map(|e| e.to_string())
                .unwrap_or_else(|| "unknown".to_string()),
        ))
    }
}

// ---------------------------------------------------------------------------
// Request builders
// ---------------------------------------------------------------------------

/// Build the chat completions request body for either Ollama's OpenAI-compatible
/// endpoint or Azure OpenAI. When `schema` is `Some`, attaches a
/// `response_format: json_schema` block so the provider constrains generation
/// to the supplied JSON Schema. See ADR-011.
fn build_chat_body(
    model: &str,
    system_prompt: &str,
    user_prompt: &str,
    schema: Option<(&str, &serde_json::Value)>,
) -> serde_json::Value {
    let mut body = json!({
        "model": model,
        "messages": [
            { "role": "system", "content": system_prompt },
            { "role": "user",   "content": user_prompt },
        ],
        "temperature": 0.1,
        "max_tokens": MAX_OUTPUT_TOKENS,
    });

    if let Some((name, schema)) = schema {
        body["response_format"] = json!({
            "type": "json_schema",
            "json_schema": {
                "name": name,
                "schema": schema,
                "strict": true,
            },
        });
    }

    body
}

/// Ollama chat body: [`build_chat_body`] adjusted for [`Thinking`].
///
/// With thinking off, `reasoning_effort: "none"`: thinking models would
/// otherwise spend the whole [`MAX_OUTPUT_TOKENS`] budget on reasoning and
/// emit no JSON. Azure gets the plain body because gpt-4.1-mini rejects
/// `reasoning_effort`.
fn build_ollama_chat_body(
    model: &str,
    system_prompt: &str,
    user_prompt: &str,
    schema: Option<(&str, &serde_json::Value)>,
    thinking: Thinking,
) -> serde_json::Value {
    let mut body = build_chat_body(model, system_prompt, user_prompt, schema);
    match thinking {
        Thinking::Off => body["reasoning_effort"] = json!("none"),
        Thinking::On => {
            // Sampling comes from the Modelfile, so each model family runs
            // at its publisher's recommended settings.
            if let Some(map) = body.as_object_mut() {
                map.remove("temperature");
            }
            body["max_tokens"] = json!(THINKING_MAX_OUTPUT_TOKENS);
        }
    }
    body
}

// ---------------------------------------------------------------------------
// Response parsers
// ---------------------------------------------------------------------------

/// Extract the assistant message content from an OpenAI-compatible chat
/// completion response.
///
/// Expected shape: `{"choices": [{"message": {"content": "..."}}]}`
///
/// The content string is parsed as JSON so callers receive structured data.
/// If the content is not valid JSON it is returned as a
/// [`serde_json::Value::String`].
fn parse_chat_response(resp: &serde_json::Value) -> Result<serde_json::Value, LlmError> {
    if resp
        .pointer("/choices/0/finish_reason")
        .and_then(|r| r.as_str())
        == Some("length")
    {
        let chars = |field: &str| {
            resp.pointer(&format!("/choices/0/message/{field}"))
                .and_then(|v| v.as_str())
                .map_or(0, |s| s.chars().count())
        };
        return Err(LlmError::OutputTruncated {
            reasoning_chars: chars("reasoning").max(chars("reasoning_content")),
            content_chars: chars("content"),
        });
    }

    let content = resp
        .get("choices")
        .and_then(|c| c.get(0))
        .and_then(|c| c.get("message"))
        .and_then(|m| m.get("content"))
        .and_then(|c| c.as_str())
        .ok_or_else(|| {
            LlmError::Parse(format!(
                "unexpected chat response structure: {}",
                truncate(&resp.to_string(), 256)
            ))
        })?;

    // Try to parse the content as JSON; fall back to a plain string value.
    let value = serde_json::from_str(content)
        .unwrap_or_else(|_| serde_json::Value::String(content.to_string()));
    Ok(value)
}

/// Extract the embedding vector from an OpenAI-compatible embeddings
/// response.
///
/// Expected shape: `{"data": [{"embedding": [f32, ...]}]}`
fn parse_embedding_response(resp: &serde_json::Value) -> Result<Vec<f32>, LlmError> {
    let arr = resp
        .get("data")
        .and_then(|d| d.get(0))
        .and_then(|d| d.get("embedding"))
        .and_then(|e| e.as_array())
        .ok_or_else(|| {
            LlmError::Parse(format!(
                "unexpected embedding response structure: {}",
                truncate(&resp.to_string(), 256)
            ))
        })?;

    arr.iter()
        .map(|v| {
            v.as_f64()
                .map(|f| f as f32)
                .ok_or_else(|| LlmError::Parse("embedding element is not a number".to_string()))
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Utilities
// ---------------------------------------------------------------------------

/// Check whether an [`LlmError`] represents a connection-level failure that
/// warrants falling back to Azure OpenAI.
///
/// This covers connection refused, DNS failures, timeouts, and the
/// `RetriesExhausted` wrapper that captures these after multiple attempts.
fn is_connection_error(err: &LlmError) -> bool {
    match err {
        LlmError::Http(e) => is_reqwest_connection_error(e),
        LlmError::RetriesExhausted(msg) => {
            // The message is the Display of the last inner error.
            let lower = msg.to_lowercase();
            lower.contains("connect")
                || lower.contains("timeout")
                || lower.contains("timed out")
                || lower.contains("error sending request")
                || lower.contains("dns")
                || lower.contains("connection refused")
        }
        _ => false,
    }
}

/// Inspect a [`reqwest::Error`] (including its source chain) for
/// connection-level failures.
fn is_reqwest_connection_error(e: &reqwest::Error) -> bool {
    if e.is_connect() || e.is_timeout() {
        return true;
    }
    // reqwest wraps hyper errors; walk the source chain.
    let msg = e.to_string().to_lowercase();
    msg.contains("connect")
        || msg.contains("connection refused")
        || msg.contains("dns")
        || msg.contains("error sending request")
}

/// Return `true` if `err` is a request that hit its timeout.
fn is_timeout(err: &LlmError) -> bool {
    matches!(err, LlmError::Http(e) if e.is_timeout())
}

/// Render an error and every `source()` beneath it, joined with ": ".
fn error_chain(err: &dyn std::error::Error) -> String {
    let mut msg = err.to_string();
    let mut source = err.source();
    while let Some(cause) = source {
        let text = cause.to_string();
        // hyper and reqwest sometimes repeat the inner message in the outer one.
        if !msg.contains(&text) {
            msg.push_str(": ");
            msg.push_str(&text);
        }
        source = cause.source();
    }
    msg
}

/// Return `true` if `err` is a 400 indicating the input exceeded the model's
/// context window. Used by [`LlmClient::call_embeddings`] to decide whether
/// to retry with a shorter input.
fn is_context_length_error(err: &LlmError) -> bool {
    matches!(err, LlmError::ApiError { status: 400, body } if body.contains("context length"))
}

/// Truncate a string to at most `max` characters.
fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let end = s.char_indices().nth(max).map_or(s.len(), |(idx, _)| idx);
        format!("{}…", &s[..end])
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // -- parse_chat_response ------------------------------------------------

    #[test]
    fn parse_chat_response_extracts_json_content() {
        let resp = json!({
            "choices": [{
                "message": {
                    "content": "{\"entities\": [{\"name\": \"Rust\"}]}"
                }
            }]
        });

        let result = parse_chat_response(&resp).expect("should parse");
        assert!(result.get("entities").is_some());
    }

    #[test]
    fn parse_chat_response_returns_string_for_non_json_content() {
        let resp = json!({
            "choices": [{
                "message": {
                    "content": "Hello, world!"
                }
            }]
        });

        let result = parse_chat_response(&resp).expect("should parse");
        assert_eq!(result, serde_json::Value::String("Hello, world!".into()));
    }

    #[test]
    fn parse_chat_response_rejects_length_cutoff() {
        let resp = json!({
            "choices": [{
                "finish_reason": "length",
                "message": {
                    "reasoning": "Let me list the entities.",
                    "content": "{\"entities\": [{\"name\": \"Jarvis\","
                }
            }]
        });
        let err = parse_chat_response(&resp).unwrap_err();
        assert!(matches!(
            err,
            LlmError::OutputTruncated {
                reasoning_chars: 25,
                content_chars: 32
            }
        ));
    }

    #[test]
    fn chat_body_caps_output_tokens() {
        let body = build_chat_body("m", "s", "u", None);
        assert_eq!(body["max_tokens"], MAX_OUTPUT_TOKENS);
    }

    #[test]
    fn only_ollama_body_disables_thinking() {
        let ollama = build_ollama_chat_body("m", "s", "u", None, Thinking::Off);
        assert_eq!(ollama["reasoning_effort"], "none");
        assert_eq!(ollama["max_tokens"], MAX_OUTPUT_TOKENS);
        assert_eq!(ollama["temperature"], 0.1);

        let azure = build_chat_body("gpt-4.1-mini", "s", "u", None);
        assert!(azure.get("reasoning_effort").is_none());
    }

    #[test]
    fn thinking_body_reasons_at_gemma_sampling_with_a_larger_cap() {
        let body = build_ollama_chat_body("m", "s", "u", None, Thinking::On);
        assert!(body.get("reasoning_effort").is_none());
        assert!(body.get("temperature").is_none());
        assert!(body.get("top_p").is_none());
        assert_eq!(body["max_tokens"], THINKING_MAX_OUTPUT_TOKENS);
    }

    #[test]
    fn parse_chat_response_errors_on_missing_choices() {
        let resp = json!({ "error": "bad request" });
        let err = parse_chat_response(&resp).unwrap_err();
        assert!(matches!(err, LlmError::Parse(_)));
    }

    #[test]
    fn parse_chat_response_errors_on_empty_choices() {
        let resp = json!({ "choices": [] });
        let err = parse_chat_response(&resp).unwrap_err();
        assert!(matches!(err, LlmError::Parse(_)));
    }

    // -- parse_embedding_response -------------------------------------------

    #[test]
    fn parse_embedding_response_extracts_vector() {
        let resp = json!({
            "data": [{
                "embedding": [0.1, 0.2, 0.3, 0.4]
            }]
        });

        let vec = parse_embedding_response(&resp).expect("should parse");
        assert_eq!(vec.len(), 4);
        assert!((vec[0] - 0.1).abs() < f32::EPSILON);
        assert!((vec[3] - 0.4).abs() < f32::EPSILON);
    }

    #[test]
    fn parse_embedding_response_errors_on_missing_data() {
        let resp = json!({ "error": "bad" });
        let err = parse_embedding_response(&resp).unwrap_err();
        assert!(matches!(err, LlmError::Parse(_)));
    }

    #[test]
    fn parse_embedding_response_errors_on_non_numeric_element() {
        let resp = json!({
            "data": [{
                "embedding": [0.1, "not_a_number", 0.3]
            }]
        });

        let err = parse_embedding_response(&resp).unwrap_err();
        assert!(matches!(err, LlmError::Parse(_)));
    }

    // -- is_connection_error ------------------------------------------------

    #[test]
    fn is_connection_error_detects_retries_exhausted_with_connect() {
        let err = LlmError::RetriesExhausted("connect error: refused".into());
        assert!(is_connection_error(&err));
    }

    #[test]
    fn is_connection_error_detects_retries_exhausted_with_timeout() {
        let err = LlmError::RetriesExhausted("request timed out".into());
        assert!(is_connection_error(&err));
    }

    #[test]
    fn is_connection_error_false_for_api_error() {
        let err = LlmError::ApiError {
            status: 400,
            body: "bad request".into(),
        };
        assert!(!is_connection_error(&err));
    }

    #[test]
    fn is_connection_error_false_for_parse_error() {
        let err = LlmError::Parse("bad json".into());
        assert!(!is_connection_error(&err));
    }

    // -- truncate -----------------------------------------------------------

    #[test]
    fn truncate_short_string_unchanged() {
        assert_eq!(truncate("hello", 10), "hello");
    }

    #[test]
    fn truncate_long_string_trimmed() {
        let result = truncate("hello world", 5);
        assert!(result.starts_with("hello"));
        assert!(result.ends_with('…'));
    }

    #[test]
    fn truncate_multibyte_string_stays_on_char_boundary() {
        let result = truncate("ééééé", 3);
        assert_eq!(result, "ééé…");
    }

    // -- LlmError Display ---------------------------------------------------

    #[test]
    fn llm_error_display_messages() {
        let err = LlmError::ApiError {
            status: 500,
            body: "internal".into(),
        };
        assert!(err.to_string().contains("500"));

        let err = LlmError::Parse("bad".into());
        assert!(err.to_string().contains("bad"));

        let err = LlmError::RetriesExhausted("timeout".into());
        assert!(err.to_string().contains("timeout"));
    }

    // -- LlmClient construction ---------------------------------------------

    #[test]
    fn llm_client_trims_trailing_slash() {
        let config = LlmConfig {
            ollama_url: "http://localhost:11434/".to_string(),
            extraction_model: "gemma4:26b".to_string(),
            classification_model: "gemma4:e4b".to_string(),
            embedding_model: "nomic-embed-text".to_string(),
            azure_openai_url: Some("https://my-azure.openai.azure.com/".to_string()),
            azure_openai_key: Some("test-key".to_string()),
            extraction_timeout_secs: None,
        };

        let client = LlmClient::new(&config).expect("should build");
        assert_eq!(client.ollama_url, "http://localhost:11434");
        assert_eq!(
            client.azure.as_ref().map(|a| a.url.as_str()),
            Some("https://my-azure.openai.azure.com")
        );
    }

    #[test]
    fn azure_fallback_disabled_when_missing_or_partial() {
        let config = LlmConfig {
            ollama_url: "http://localhost:11434".to_string(),
            extraction_model: "gemma4:26b".to_string(),
            classification_model: "gemma4:e4b".to_string(),
            embedding_model: "nomic-embed-text".to_string(),
            azure_openai_url: None,
            azure_openai_key: None,
            extraction_timeout_secs: None,
        };

        let client = LlmClient::new(&config).expect("should build");
        assert!(client.azure.is_none());

        let partial = LlmConfig {
            azure_openai_url: Some("https://my-azure.openai.azure.com".to_string()),
            ..config
        };
        let client = LlmClient::new(&partial).expect("should build");
        assert!(client.azure.is_none());
    }

    // -- Retry logic (integration-style with wiremock) ----------------------

    #[tokio::test]
    async fn retry_succeeds_after_transient_failure() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;

        // First two calls return 500, third succeeds.
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(500).set_body_string("server error"))
            .up_to_n_times(2)
            .expect(2)
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{
                    "message": { "content": "{\"ok\": true}" }
                }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let config = LlmConfig {
            ollama_url: server.uri(),
            extraction_model: "test".to_string(),
            classification_model: "test".to_string(),
            embedding_model: "test".to_string(),
            azure_openai_url: None,
            azure_openai_key: None,
            extraction_timeout_secs: None,
        };

        let client = LlmClient::new(&config).expect("should build");
        let result = client
            .call_llm("test-model", "system", "user")
            .await
            .expect("should succeed after retries");

        assert_eq!(result.get("ok").and_then(|v| v.as_bool()), Some(true));
    }

    #[tokio::test]
    async fn retries_exhausted_returns_error() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;

        // All calls return 500.
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(500).set_body_string("always failing"))
            .expect(3)
            .mount(&server)
            .await;

        let config = LlmConfig {
            ollama_url: server.uri(),
            extraction_model: "test".to_string(),
            classification_model: "test".to_string(),
            embedding_model: "test".to_string(),
            azure_openai_url: None,
            azure_openai_key: None,
            extraction_timeout_secs: None,
        };

        let client = LlmClient::new(&config).expect("should build");
        let err = client
            .call_llm("test-model", "system", "user")
            .await
            .unwrap_err();

        assert!(matches!(err, LlmError::RetriesExhausted(_)));
    }

    #[tokio::test]
    async fn non_retryable_error_fails_immediately() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;

        // 400 is not retryable — should fail on first attempt.
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(400).set_body_string("bad request"))
            .expect(1)
            .mount(&server)
            .await;

        let config = LlmConfig {
            ollama_url: server.uri(),
            extraction_model: "test".to_string(),
            classification_model: "test".to_string(),
            embedding_model: "test".to_string(),
            azure_openai_url: None,
            azure_openai_key: None,
            extraction_timeout_secs: None,
        };

        let client = LlmClient::new(&config).expect("should build");
        let err = client
            .call_llm("test-model", "system", "user")
            .await
            .unwrap_err();

        assert!(matches!(err, LlmError::ApiError { status: 400, .. }));
    }

    #[tokio::test]
    async fn embedding_call_parses_response() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/v1/embeddings"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{
                    "embedding": [0.1, 0.2, 0.3]
                }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let config = LlmConfig {
            ollama_url: server.uri(),
            extraction_model: "test".to_string(),
            classification_model: "test".to_string(),
            embedding_model: "test".to_string(),
            azure_openai_url: None,
            azure_openai_key: None,
            extraction_timeout_secs: None,
        };

        let client = LlmClient::new(&config).expect("should build");
        let vec = client
            .call_embeddings("nomic-embed-text", "hello world")
            .await
            .expect("should parse");

        assert_eq!(vec.len(), 3);
        assert!((vec[0] - 0.1).abs() < f32::EPSILON);
    }

    #[tokio::test]
    async fn azure_fallback_on_ollama_connection_error() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        // Azure mock server
        let azure_server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{
                    "message": { "content": "{\"fallback\": true}" }
                }]
            })))
            .expect(1)
            .mount(&azure_server)
            .await;

        let config = LlmConfig {
            // Point Ollama to a port that is not listening.
            ollama_url: "http://127.0.0.1:1".to_string(),
            extraction_model: "test".to_string(),
            classification_model: "test".to_string(),
            embedding_model: "test".to_string(),
            azure_openai_url: Some(azure_server.uri()),
            azure_openai_key: Some("test-key".to_string()),
            extraction_timeout_secs: None,
        };

        let client = LlmClient::new(&config).expect("should build");
        let result = client
            .call_llm("test-model", "system", "user")
            .await
            .expect("should fall back to Azure");

        assert_eq!(result.get("fallback").and_then(|v| v.as_bool()), Some(true));
    }

    #[tokio::test]
    async fn unconfigured_azure_surfaces_ollama_error() {
        let config = LlmConfig {
            ollama_url: "http://127.0.0.1:1".to_string(),
            extraction_model: "test".to_string(),
            classification_model: "test".to_string(),
            embedding_model: "test".to_string(),
            azure_openai_url: None,
            azure_openai_key: None,
            extraction_timeout_secs: None,
        };

        let client = LlmClient::new(&config).expect("should build");
        let err = client
            .call_llm("test-model", "system", "user")
            .await
            .unwrap_err();

        // With no Azure configured the caller sees the Ollama failure itself,
        // not a fallback error that hides it.
        match err {
            LlmError::RetriesExhausted(msg) => assert!(msg.contains("error sending request")),
            other => panic!("expected RetriesExhausted, got {other:?}"),
        }
    }

    // -- 429 rate limit retry behavior --------------------------------------

    #[tokio::test]
    async fn retry_on_429_rate_limit_then_success() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;

        // First two calls return 429 (rate limit), third succeeds.
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(429).set_body_string("rate limited"))
            .up_to_n_times(2)
            .expect(2)
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{
                    "message": { "content": "{\"ok\": true}" }
                }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let config = LlmConfig {
            ollama_url: server.uri(),
            extraction_model: "test".to_string(),
            classification_model: "test".to_string(),
            embedding_model: "test".to_string(),
            azure_openai_url: None,
            azure_openai_key: None,
            extraction_timeout_secs: None,
        };

        let client = LlmClient::new(&config).expect("should build");
        let result = client
            .call_llm("test-model", "system", "user")
            .await
            .expect("should succeed after 429 retries");

        assert_eq!(result.get("ok").and_then(|v| v.as_bool()), Some(true));
    }

    #[tokio::test]
    async fn retry_exhausted_on_persistent_429() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;

        // All calls return 429 — retries should be exhausted.
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(429).set_body_string("rate limited"))
            .expect(3)
            .mount(&server)
            .await;

        let config = LlmConfig {
            ollama_url: server.uri(),
            extraction_model: "test".to_string(),
            classification_model: "test".to_string(),
            embedding_model: "test".to_string(),
            azure_openai_url: None,
            azure_openai_key: None,
            extraction_timeout_secs: None,
        };

        let client = LlmClient::new(&config).expect("should build");
        let err = client
            .call_llm("test-model", "system", "user")
            .await
            .unwrap_err();

        assert!(matches!(err, LlmError::RetriesExhausted(_)));
    }

    // -- timeout handling ---------------------------------------------------

    #[tokio::test]
    async fn thinking_call_uses_extraction_timeout_not_request_timeout() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_millis(500))
                    .set_body_json(json!({ "choices": [{ "message": { "content": "{}" } }] })),
            )
            .mount(&server)
            .await;

        let config = LlmConfig {
            ollama_url: server.uri(),
            extraction_model: "test".to_string(),
            classification_model: "test".to_string(),
            embedding_model: "test".to_string(),
            azure_openai_url: None,
            azure_openai_key: None,
            extraction_timeout_secs: None,
        };
        let client =
            LlmClient::with_timeout(&config, Duration::from_millis(200)).expect("should build");
        let schema = json!({ "type": "object" });

        client
            .call_llm_with_schema("m", "s", "u", "x", &schema, Thinking::On)
            .await
            .expect("no extraction timeout: the thinking call should wait");
        let err = client
            .call_llm_with_schema("m", "s", "u", "x", &schema, Thinking::Off)
            .await
            .unwrap_err();
        assert!(is_timeout(&err), "expected a timeout, got {err:?}");
    }

    #[tokio::test]
    async fn timeout_is_not_retried_and_names_cause() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_secs(2))
                    .set_body_json(json!({ "choices": [{ "message": { "content": "{}" } }] })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let config = LlmConfig {
            ollama_url: server.uri(),
            extraction_model: "test".to_string(),
            classification_model: "test".to_string(),
            embedding_model: "test".to_string(),
            azure_openai_url: None,
            azure_openai_key: None,
            extraction_timeout_secs: None,
        };

        let client =
            LlmClient::with_timeout(&config, Duration::from_millis(200)).expect("should build");
        let err = client
            .call_llm("test-model", "system", "user")
            .await
            .unwrap_err();

        assert!(is_timeout(&err), "expected a timeout, got {err:?}");
        assert!(
            err.to_string().contains("timed out"),
            "cause missing from message: {err}"
        );
    }

    // -- context-length retry for embeddings --------------------------------

    #[tokio::test]
    async fn embedding_retries_with_halved_input_on_context_length_400() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;

        // First call returns 400 "context length exceeded".
        Mock::given(method("POST"))
            .and(path("/v1/embeddings"))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                "error": {
                    "message": "the input length exceeds the context length",
                    "type": "invalid_request_error"
                }
            })))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;

        // Second call (with halved input) succeeds.
        Mock::given(method("POST"))
            .and(path("/v1/embeddings"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{ "embedding": [0.1_f32, 0.2, 0.3] }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let config = LlmConfig {
            ollama_url: server.uri(),
            extraction_model: "test".to_string(),
            classification_model: "test".to_string(),
            embedding_model: "nomic-embed-text".to_string(),
            azure_openai_url: None,
            azure_openai_key: None,
            extraction_timeout_secs: None,
        };

        let client = LlmClient::new(&config).expect("should build");
        let long_input = "a".repeat(10_000);
        let result = client
            .call_embeddings("nomic-embed-text", &long_input)
            .await
            .expect("should succeed after halved retry");

        assert_eq!(result.len(), 3);
    }

    #[tokio::test]
    async fn embedding_does_not_retry_on_other_400() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;

        // 400 with a different error body — should NOT retry.
        Mock::given(method("POST"))
            .and(path("/v1/embeddings"))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                "error": { "message": "model not found", "type": "invalid_request_error" }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let config = LlmConfig {
            ollama_url: server.uri(),
            extraction_model: "test".to_string(),
            classification_model: "test".to_string(),
            embedding_model: "nomic-embed-text".to_string(),
            azure_openai_url: None,
            azure_openai_key: None,
            extraction_timeout_secs: None,
        };

        let client = LlmClient::new(&config).expect("should build");
        let err = client
            .call_embeddings("nomic-embed-text", "hello")
            .await
            .unwrap_err();

        assert!(matches!(err, LlmError::ApiError { status: 400, .. }));
    }

    #[test]
    fn is_context_length_error_matches_ollama_message() {
        let err = LlmError::ApiError {
            status: 400,
            body: r#"{"error":{"message":"the input length exceeds the context length","type":"invalid_request_error"}}"#.into(),
        };
        assert!(is_context_length_error(&err));
    }

    #[test]
    fn is_context_length_error_does_not_match_other_400() {
        let err = LlmError::ApiError {
            status: 400,
            body: r#"{"error":{"message":"model not found"}}"#.into(),
        };
        assert!(!is_context_length_error(&err));
    }

    #[test]
    fn is_context_length_error_does_not_match_non_400() {
        let err = LlmError::ApiError {
            status: 500,
            body: "context length exceeded".into(),
        };
        assert!(!is_context_length_error(&err));
    }
}
