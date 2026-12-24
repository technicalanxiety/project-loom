//! The processing loop must start episodes in `occurred_at` order, because
//! judged supersession (ADR-019) needs history replayed in time order.
//!
//! The loop claims any pending row it finds, so this runs in a database of
//! its own rather than the one the other integration tests share.

use std::str::FromStr;
use std::time::Duration;

use chrono::{TimeZone, Utc};
use loom_engine::config::LlmConfig;
use loom_engine::db::episodes::{insert_episode, NewEpisode};
use loom_engine::llm::client::LlmClient;
use loom_engine::telemetry::active::ActiveEpisodes;
use loom_engine::worker::processor::{start_processing_loop, RetryPolicy};
use sqlx::postgres::{PgConnectOptions, PgPool};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use wiremock::MockServer;

const DEFAULT_TEST_DB_URL: &str = "postgres://loom_test:loom_test@localhost:5433/loom_test";
const EPISODES: i32 = 6;

// Multi-threaded like the engine: tokio's default test runtime polls tasks in
// spawn order, which would hide the bug.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn worker_starts_episodes_in_occurred_order() {
    let url =
        std::env::var("DATABASE_URL_TEST").unwrap_or_else(|_| DEFAULT_TEST_DB_URL.to_string());
    let options = PgConnectOptions::from_str(&url).expect("parse test database URL");
    let admin = PgPool::connect_with(options.clone())
        .await
        .expect("connect to test database");
    let db_name = format!("loom_claim_order_{}", Uuid::new_v4().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {db_name}")))
        .execute(&admin)
        .await
        .expect("create database");
    let pool = PgPool::connect_with(options.database(&db_name))
        .await
        .expect("connect to own database");
    // The shared test database gets this from the container's init script.
    sqlx::query("CREATE EXTENSION vector")
        .execute(&pool)
        .await
        .expect("create vector extension");
    sqlx::migrate!("./migrations")
        .run(&pool)
        .await
        .expect("run migrations");

    for i in (0..EPISODES).rev() {
        insert_episode(
            &pool,
            &NewEpisode {
                source: "test".to_string(),
                source_id: None,
                source_event_id: Some(format!("evt-{i}")),
                content: format!("episode {i}"),
                content_hash: format!("hash-{i}"),
                occurred_at: Utc.with_ymd_and_hms(2000 + i, 1, 1, 0, 0, 0).unwrap(),
                namespace: "claim-order".to_string(),
                metadata: None,
                participants: None,
                ingestion_mode: "live_mcp_capture".to_string(),
                parser_version: None,
                parser_source_schema: None,
            },
        )
        .await
        .expect("insert episode");
    }

    // With no mocks mounted every LLM call gets a 404, so each run fails and
    // frees the slot. The long backoff keeps failed episodes from running twice.
    let llm = MockServer::start().await;
    let config = LlmConfig {
        ollama_url: llm.uri(),
        extraction_model: "test".to_string(),
        classification_model: "test".to_string(),
        embedding_model: "test".to_string(),
        azure_openai_url: None,
        azure_openai_key: None,
        extraction_timeout_secs: None,
    };
    let cancel = CancellationToken::new();
    let worker = start_processing_loop(
        pool.clone(),
        LlmClient::new(&config).expect("build client"),
        config,
        RetryPolicy::new(5, 3600),
        ActiveEpisodes::new(),
        cancel.clone(),
        Some(Duration::from_millis(20)),
        Some(1),
    );

    let started: Vec<String> = tokio::time::timeout(Duration::from_secs(100), async {
        loop {
            let ids: Vec<String> = sqlx::query_scalar(
                "SELECT source_event_id FROM loom_episodes
                 WHERE processing_last_attempt IS NOT NULL
                 ORDER BY processing_last_attempt",
            )
            .fetch_all(&pool)
            .await
            .expect("read claims");
            if ids.len() == EPISODES as usize {
                break ids;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("every episode should be claimed");

    cancel.cancel();
    worker.await.expect("worker should stop");
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "DROP DATABASE {db_name} WITH (FORCE)"
    )))
    .execute(&admin)
    .await
    .expect("drop database");

    let expected: Vec<String> = (0..EPISODES).map(|i| format!("evt-{i}")).collect();
    assert_eq!(started, expected);
}
