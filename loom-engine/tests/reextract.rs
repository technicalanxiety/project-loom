//! Namespace re-extract against a real PostgreSQL.
//!
//! Run with:
//!   DATABASE_URL_TEST=postgres://loom_test:loom_test@localhost:5433/loom_test \
//!     cargo nextest run --profile integration --test reextract

use chrono::Utc;
use sqlx::PgPool;
use uuid::Uuid;

use loom_engine::db::entities::{insert_entity, NewEntity};
use loom_engine::db::episodes::{insert_episode, NewEpisode};
use loom_engine::db::facts::{insert_fact, NewFact};
use loom_engine::db::procedures::{insert_procedure, NewProcedure};
use loom_engine::db::reextract::{reextract_namespace, ReextractError};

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

async fn episode(pool: &PgPool, ns: &str, status: &str) -> Uuid {
    let id = insert_episode(
        pool,
        &NewEpisode {
            source: "test".to_string(),
            source_id: None,
            source_event_id: None,
            content: format!("episode {}", Uuid::new_v4()),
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
    sqlx::query(
        "UPDATE loom_episodes SET processing_status = $2, processing_attempts = 2 WHERE id = $1",
    )
    .bind(id)
    .bind(status)
    .execute(pool)
    .await
    .expect("set status");
    id
}

async fn entity(pool: &PgPool, ns: &str, name: &str) -> Uuid {
    insert_entity(
        pool,
        &NewEntity {
            name: name.to_string(),
            entity_type: "technology".to_string(),
            namespace: ns.to_string(),
            properties: None,
            source_episodes: None,
        },
    )
    .await
    .expect("insert entity")
    .id
}

async fn fact(pool: &PgPool, ns: &str, episode_id: Uuid, predicate: &str) -> Uuid {
    let subject = entity(pool, ns, "Loom").await;
    let object = entity(pool, ns, "PostgreSQL").await;
    insert_fact(
        pool,
        &NewFact {
            subject_id: subject,
            predicate: predicate.to_string(),
            object_id: object,
            namespace: ns.to_string(),
            source_episodes: vec![episode_id],
            evidence_status: "extracted".to_string(),
            evidence_strength: Some("explicit".to_string()),
            properties: None,
        },
    )
    .await
    .expect("insert fact")
    .fact
    .id
}

async fn is_deleted(pool: &PgPool, table: &str, id: Uuid) -> bool {
    let sql = match table {
        "loom_facts" => "SELECT deleted_at IS NOT NULL FROM loom_facts WHERE id = $1",
        "loom_procedures" => "SELECT deleted_at IS NOT NULL FROM loom_procedures WHERE id = $1",
        _ => unreachable!("unexpected table {table}"),
    };
    sqlx::query_scalar(sql)
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("read row")
}

#[tokio::test]
async fn reextract_clears_derived_knowledge_and_requeues_episodes() {
    let pool = setup_test_pool().await;
    let ns = format!("test-ns-{}", Uuid::new_v4());
    let other_ns = format!("test-ns-{}", Uuid::new_v4());

    let ep = episode(&pool, &ns, "completed").await;
    let failed = episode(&pool, &ns, "failed").await;
    let wrong = fact(&pool, &ns, ep, "uses").await;
    let pinned = fact(&pool, &ns, ep, "depends_on").await;
    sqlx::query(
        "INSERT INTO loom_fact_state (fact_id, pinned) VALUES ($1, true)
         ON CONFLICT (fact_id) DO UPDATE SET pinned = true",
    )
    .bind(pinned)
    .execute(&pool)
    .await
    .expect("pin fact");
    let procedure = insert_procedure(
        &pool,
        &NewProcedure {
            pattern: "run the tests before committing".to_string(),
            category: None,
            namespace: ns.clone(),
            source_episodes: vec![ep],
            evidence_status: "extracted".to_string(),
            confidence: 0.3,
        },
    )
    .await
    .expect("insert procedure")
    .id;

    let other_ep = episode(&pool, &other_ns, "completed").await;
    let other_fact = fact(&pool, &other_ns, other_ep, "uses").await;

    let report = reextract_namespace(&pool, &ns).await.expect("reextract");

    assert_eq!(report.facts_deleted, 1);
    assert_eq!(report.procedures_deleted, 1);
    assert_eq!(report.episodes_requeued, 2);
    assert!(is_deleted(&pool, "loom_facts", wrong).await);
    assert!(!is_deleted(&pool, "loom_facts", pinned).await);
    assert!(is_deleted(&pool, "loom_procedures", procedure).await);
    assert!(!is_deleted(&pool, "loom_facts", other_fact).await);

    for id in [ep, failed] {
        let (status, attempts): (String, i32) = sqlx::query_as(
            "SELECT processing_status, processing_attempts FROM loom_episodes WHERE id = $1",
        )
        .bind(id)
        .fetch_one(&pool)
        .await
        .expect("read episode");
        assert_eq!((status.as_str(), attempts), ("pending", 0));
    }
    let other_status: String =
        sqlx::query_scalar("SELECT processing_status FROM loom_episodes WHERE id = $1")
            .bind(other_ep)
            .fetch_one(&pool)
            .await
            .expect("read episode");
    assert_eq!(other_status, "completed");
}

#[tokio::test]
async fn reextract_refuses_while_an_episode_is_processing() {
    let pool = setup_test_pool().await;
    let ns = format!("test-ns-{}", Uuid::new_v4());
    let ep = episode(&pool, &ns, "completed").await;
    let busy = episode(&pool, &ns, "processing").await;
    let kept = fact(&pool, &ns, ep, "uses").await;

    let err = reextract_namespace(&pool, &ns).await.unwrap_err();

    assert!(matches!(err, ReextractError::Processing(id) if id == busy));
    assert!(!is_deleted(&pool, "loom_facts", kept).await);
}

#[tokio::test]
async fn reextract_rejects_an_unknown_namespace() {
    let pool = setup_test_pool().await;
    let err = reextract_namespace(&pool, &format!("missing-{}", Uuid::new_v4()))
        .await
        .unwrap_err();
    assert!(matches!(err, ReextractError::NotFound(_)));
}
