//! The fact check (ADR-020) runs between extraction and storage: unsupported
//! facts are recorded on the episode but never reach `loom_facts`.

use chrono::Utc;
use loom_engine::config::LlmConfig;
use loom_engine::db::episodes::{insert_episode, NewEpisode};
use loom_engine::db::forget::forget_episode;
use loom_engine::llm::client::LlmClient;
use loom_engine::pipeline::offline::extract::run_full_extraction_pipeline;
use loom_engine::telemetry::active::ActiveEpisodes;
use loom_engine::types::episode::Episode;
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;
use wiremock::matchers::{body_partial_json, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const DEFAULT_TEST_DB_URL: &str = "postgres://loom_test:loom_test@localhost:5433/loom_test";

async fn setup_test_pool() -> PgPool {
    let db_url =
        std::env::var("DATABASE_URL_TEST").unwrap_or_else(|_| DEFAULT_TEST_DB_URL.to_string());
    let pool = PgPool::connect(&db_url)
        .await
        .expect("connect to test database");
    sqlx::migrate!("./migrations")
        .run(&pool)
        .await
        .expect("run migrations");
    pool
}

async fn episode(pool: &PgPool, ns: &str, content: &str) -> Episode {
    insert_episode(
        pool,
        &NewEpisode {
            source: "test".to_string(),
            source_id: None,
            source_event_id: Some(Uuid::new_v4().to_string()),
            content: content.to_string(),
            content_hash: Uuid::new_v4().to_string(),
            occurred_at: Utc::now(),
            namespace: ns.to_string(),
            metadata: None,
            participants: None,
            ingestion_mode: "live_mcp_capture".to_string(),
            parser_version: None,
            parser_source_schema: None,
        },
    )
    .await
    .expect("insert episode")
}

/// Answer the chat call that carries the named schema.
async fn mount_chat(server: &MockServer, schema_name: &str, reply: ResponseTemplate) {
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_partial_json(json!({
            "response_format": { "json_schema": { "name": schema_name } }
        })))
        .respond_with(reply)
        .expect(1..)
        .mount(server)
        .await;
}

fn chat(content: Value) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "choices": [{ "message": { "content": content.to_string() } }]
    }))
}

/// An extractor that finds `Loom uses Rust`, `Loom uses Bundler` and a fact
/// about an entity it never extracted, with the given fact-check reply.
async fn mock_llm(fact_check: ResponseTemplate) -> (MockServer, LlmClient, LlmConfig) {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/embeddings"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [{ "embedding": vec![0.01f32; 768] }]
        })))
        .mount(&server)
        .await;
    // Every embedding is the same vector, so the entities get different types
    // to keep the semantic pass from merging them.
    let entity = |name: &str, kind: &str| json!({"name": name, "entity_type": kind, "aliases": [], "properties": {}});
    mount_chat(
        &server,
        "entity_extraction",
        chat(json!({"entities": [
            entity("Loom", "project"), entity("Rust", "technology"), entity("Bundler", "service"),
        ]})),
    )
    .await;
    let fact = |object: &str| json!({"subject": "Loom", "predicate": "uses", "object": object, "evidence_strength": "explicit"});
    mount_chat(
        &server,
        "fact_extraction",
        chat(json!({"facts": [fact("Nowhere"), fact("Rust"), fact("Bundler")]})),
    )
    .await;
    mount_chat(&server, "fact_check", fact_check).await;

    let config = LlmConfig {
        ollama_url: server.uri(),
        extraction_model: "test".to_string(),
        classification_model: "test".to_string(),
        embedding_model: "nomic-embed-text".to_string(),
        azure_openai_url: None,
        azure_openai_key: None,
        extraction_timeout_secs: None,
    };
    let client = LlmClient::new(&config).expect("build client");
    (server, client, config)
}

async fn run(pool: &PgPool, client: &LlmClient, config: &LlmConfig, ep: &Episode) {
    let active = ActiveEpisodes::new();
    let progress = active.begin(ep.id, &ep.namespace, &ep.source, 1);
    run_full_extraction_pipeline(pool, client, config, ep, &progress)
        .await
        .expect("pipeline");
}

async fn stored_objects(pool: &PgPool, ns: &str) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT o.name FROM loom_facts f JOIN loom_entities o ON o.id = f.object_id
         WHERE f.namespace = $1 AND f.deleted_at IS NULL ORDER BY o.name",
    )
    .bind(ns)
    .fetch_all(pool)
    .await
    .expect("read facts")
}

async fn metrics(pool: &PgPool, id: Uuid) -> Value {
    sqlx::query_scalar("SELECT extraction_metrics FROM loom_episodes WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("read metrics")
}

fn rejects_bundler() -> ResponseTemplate {
    // The fact about the unknown entity is never sent, so F1 is Rust.
    chat(json!({"checks": [
        {"fact": "F1", "quote": "Loom is written in Rust", "verdict": "supported"},
        {"fact": "F2", "quote": "", "verdict": "unsupported"},
    ]}))
}

#[tokio::test]
async fn unsupported_facts_are_recorded_but_not_stored() {
    let pool = setup_test_pool().await;
    let ns = format!("test-ns-{}", Uuid::new_v4());
    let ep = episode(&pool, &ns, "Loom is written in Rust. I installed Bundler.").await;
    let (_server, client, config) = mock_llm(rejects_bundler()).await;

    run(&pool, &client, &config, &ep).await;

    assert_eq!(stored_objects(&pool, &ns).await, ["Rust"]);
    let m = metrics(&pool, ep.id).await;
    assert_eq!(m["facts_extracted"], 1);
    assert_eq!(
        m["rejected_facts"],
        json!([{"subject": "Loom", "predicate": "uses", "object": "Bundler"}])
    );

    // The rejected facts come from the episode's words, so they go with it.
    forget_episode(&pool, &ns, ep.id, "user asked")
        .await
        .expect("forget");
    let m = metrics(&pool, ep.id).await;
    assert!(m.get("rejected_facts").is_none(), "{m}");
    assert_eq!(m["facts_extracted"], 1);
}

#[tokio::test]
async fn a_rejected_fact_does_not_corroborate_an_existing_one() {
    let pool = setup_test_pool().await;
    let ns = format!("test-ns-{}", Uuid::new_v4());
    let first = episode(&pool, &ns, "Loom uses Rust and Bundler.").await;
    let second = episode(&pool, &ns, "Loom is written in Rust.").await;

    let (_server, client, config) = mock_llm(chat(json!({"checks": [
        {"fact": "F1", "quote": "Loom uses Rust", "verdict": "supported"},
        {"fact": "F2", "quote": "and Bundler", "verdict": "supported"},
    ]})))
    .await;
    run(&pool, &client, &config, &first).await;
    let (_server, client, config) = mock_llm(rejects_bundler()).await;
    run(&pool, &client, &config, &second).await;

    let sources: Vec<(String, Vec<Uuid>)> = sqlx::query_as(
        "SELECT o.name, f.source_episodes FROM loom_facts f
         JOIN loom_entities o ON o.id = f.object_id
         WHERE f.namespace = $1 ORDER BY o.name",
    )
    .bind(&ns)
    .fetch_all(&pool)
    .await
    .expect("read facts");
    assert_eq!(
        sources,
        [
            ("Bundler".to_string(), vec![first.id]),
            ("Rust".to_string(), vec![first.id, second.id]),
        ]
    );
}

#[tokio::test]
async fn a_failed_check_keeps_the_facts_and_completes_the_episode() {
    let pool = setup_test_pool().await;
    let ns = format!("test-ns-{}", Uuid::new_v4());
    let ep = episode(&pool, &ns, "Loom is written in Rust.").await;
    let (_server, client, config) =
        mock_llm(ResponseTemplate::new(400).set_body_string("bad request")).await;

    run(&pool, &client, &config, &ep).await;

    assert_eq!(stored_objects(&pool, &ns).await, ["Bundler", "Rust"]);
    let status: String =
        sqlx::query_scalar("SELECT processing_status FROM loom_episodes WHERE id = $1")
            .bind(ep.id)
            .fetch_one(&pool)
            .await
            .expect("status");
    assert_eq!(status, "completed");
}

/// System prompts sent for one episode, by schema name.
async fn system_prompts(server: &MockServer) -> Vec<(String, String)> {
    server
        .received_requests()
        .await
        .expect("recording is on")
        .iter()
        .filter(|r| r.url.path() == "/v1/chat/completions")
        .map(|r| {
            let body: Value = r.body_json().expect("JSON body");
            let text = |v: &Value| v.as_str().unwrap_or_default().to_string();
            (
                text(&body["response_format"]["json_schema"]["name"]),
                text(&body["messages"][0]["content"]),
            )
        })
        .collect()
}

#[tokio::test]
async fn the_owner_is_named_to_extraction_and_check_in_labelled_chats_only() {
    let pool = setup_test_pool().await;
    let ns = format!("test-ns-{}", Uuid::new_v4());
    let chat_ep = episode(&pool, &ns, "Human: Loom is written in Rust.").await;
    let essay = episode(&pool, &ns, "Loom is written in Rust.").await;
    sqlx::query(
        "UPDATE loom_namespace_config SET owner_name = 'Ada Lovelace' WHERE namespace = $1",
    )
    .bind(&ns)
    .execute(&pool)
    .await
    .expect("set owner");

    for (ep, named) in [(&chat_ep, true), (&essay, false)] {
        let (server, client, config) = mock_llm(rejects_bundler()).await;
        run(&pool, &client, &config, ep).await;
        let prompts = system_prompts(&server).await;
        for schema in ["entity_extraction", "fact_extraction", "fact_check"] {
            let (_, prompt) = prompts.iter().find(|(n, _)| n == schema).expect(schema);
            assert_eq!(prompt.contains("Ada Lovelace"), named, "{schema}");
        }
    }
}

#[tokio::test]
async fn only_approved_definitions_of_this_namespace_reach_the_check() {
    let pool = setup_test_pool().await;
    let ns = format!("test-ns-{}", Uuid::new_v4());
    let other_ns = format!("test-ns-{}", Uuid::new_v4());
    let ep = episode(&pool, &ns, "Loom is written in Rust.").await;
    let define = async |ns: &str, name: &str, text: &str, status: &str| {
        sqlx::query(
            "INSERT INTO loom_definitions
               (namespace, name, entity_type, definition, origin, aliases, status)
             VALUES ($1, $2, 'project', $3, 'Ada Lovelace', '{loom}', $4)",
        )
        .bind(ns)
        .bind(name)
        .bind(text)
        .bind(status)
        .execute(&pool)
        .await
        .expect("insert definition");
    };
    define(&ns, "Draft Loom", "DRAFT-TEXT", "draft").await;
    define(&other_ns, "Project Loom", "OTHER-TEXT", "approved").await;

    let (server, client, config) = mock_llm(rejects_bundler()).await;
    run(&pool, &client, &config, &ep).await;
    let before = bodies(&server).await;
    for (schema, body) in &before {
        for text in ["DRAFT-TEXT", "OTHER-TEXT", "## Definitions"] {
            assert!(!body.contains(text), "{schema} got {text}");
        }
    }

    define(&ns, "Project Loom", "APPROVED-TEXT", "approved").await;
    let (server, client, config) = mock_llm(rejects_bundler()).await;
    run(&pool, &client, &config, &ep).await;
    for (schema, body) in bodies(&server).await {
        // The extractor must never see one: it would use it as filler.
        let check = schema == "fact_check";
        for text in ["APPROVED-TEXT", "Origin: Ada Lovelace", "## Definitions"] {
            assert_eq!(body.contains(text), check, "{schema}: {text}");
        }
        assert!(!body.contains("DRAFT-TEXT"), "{schema}");
    }
}

/// All message text sent for one episode, by schema name.
async fn bodies(server: &MockServer) -> Vec<(String, String)> {
    server
        .received_requests()
        .await
        .expect("recording is on")
        .iter()
        .filter(|r| r.url.path() == "/v1/chat/completions")
        .map(|r| {
            let body: Value = r.body_json().expect("JSON body");
            let name = body["response_format"]["json_schema"]["name"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let text = body["messages"]
                .as_array()
                .expect("messages")
                .iter()
                .filter_map(|m| m["content"].as_str())
                .collect::<Vec<_>>()
                .join("\n");
            (name, text)
        })
        .collect()
}
