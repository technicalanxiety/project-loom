//! Episode embedding backfill against a real PostgreSQL (migration 030).
//!
//! The embedding endpoint is a wiremock server, so these tests need no Ollama.
//!
//! Run with:
//!   DATABASE_URL_TEST=postgres://loom_test:loom_test@localhost:5433/loom_test \
//!     cargo nextest run --profile integration --test embedding_backfill

use chrono::Utc;
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;
use wiremock::matchers::{body_partial_json, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use loom_engine::config::LlmConfig;
use loom_engine::db::episodes::{insert_episode, NewEpisode};
use loom_engine::llm::client::LlmClient;
use loom_engine::pipeline::offline::extract::embed_pending_episodes;

const DEFAULT_TEST_DB_URL: &str = "postgres://loom_test:loom_test@localhost:5433/loom_test";

async fn setup_test_pool() -> PgPool {
    let db_url =
        std::env::var("DATABASE_URL_TEST").unwrap_or_else(|_| DEFAULT_TEST_DB_URL.to_string());
    let pool = PgPool::connect(&db_url)
        .await
        .expect("Failed to connect to test database");
    sqlx::migrate!("./migrations")
        .run(&pool)
        .await
        .expect("Failed to run migrations");
    pool
}

async fn episode(pool: &PgPool, ns: &str, content: &str, status: &str) -> Uuid {
    let id = insert_episode(
        pool,
        &NewEpisode {
            source: "test".to_string(),
            source_id: None,
            source_event_id: None,
            content: content.to_string(),
            content_hash: format!("hash-{}", Uuid::new_v4()),
            occurred_at: Utc::now(),
            namespace: ns.to_string(),
            metadata: None,
            participants: None,
            ingestion_mode: "user_authored_seed".to_string(),
            parser_version: None,
            parser_source_schema: None,
        },
    )
    .await
    .expect("insert episode")
    .id;
    sqlx::query("UPDATE loom_episodes SET processing_status = $2 WHERE id = $1")
        .bind(id)
        .bind(status)
        .execute(pool)
        .await
        .expect("set status");
    id
}

async fn has_embedding(pool: &PgPool, id: Uuid) -> bool {
    sqlx::query_scalar("SELECT embedding IS NOT NULL FROM loom_episodes WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("read episode")
}

#[tokio::test]
async fn backfill_embeds_completed_episodes_as_documents_and_skips_pending() {
    let pool = setup_test_pool().await;
    let ns = format!("test-ns-{}", Uuid::new_v4());
    let completed = episode(&pool, &ns, "the completed episode", "completed").await;
    let pending = episode(&pool, &ns, "the pending episode", "pending").await;

    let server = MockServer::start().await;
    let vector: Vec<f32> = (0..768).map(|i| i as f32 * 0.001).collect();
    Mock::given(method("POST"))
        .and(path("/v1/embeddings"))
        .and(body_partial_json(
            json!({ "input": "search_document: the completed episode" }),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [{ "embedding": vector }]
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
    let client = LlmClient::new(&config).expect("build client");

    let embedded = embed_pending_episodes(&pool, &client, &config, &ns)
        .await
        .expect("backfill");

    assert_eq!(embedded, 1);
    assert!(has_embedding(&pool, completed).await);
    assert!(!has_embedding(&pool, pending).await);
}
