//! Passage storage and search against a real PostgreSQL (ADR-017).
//!
//! Embeddings are synthetic unit vectors, so these tests need no Ollama.
//!
//! Run with:
//!   DATABASE_URL_TEST=postgres://loom_test:loom_test@localhost:5433/loom_test \
//!     cargo nextest run --profile integration --test passages

use chrono::Utc;
use pgvector::Vector;
use sqlx::PgPool;
use uuid::Uuid;

use loom_engine::db::episodes::{insert_episode, soft_delete_episode, NewEpisode};
use loom_engine::db::forget::forget_episode;
use loom_engine::db::passages::{episodes_without_passages, replace_passages, NewPassage};
use loom_engine::pipeline::offline::passages::chunk;
use loom_engine::pipeline::online::retrieve::{
    execute_passage_search, CandidatePayload, RetrievalCandidate,
};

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

fn unique_ns() -> String {
    format!("test-ns-{}", Uuid::new_v4())
}

fn axis(i: usize) -> Vector {
    let mut v = vec![0.0f32; 768];
    v[i] = 1.0;
    Vector::from(v)
}

async fn episode(pool: &PgPool, ns: &str, content: &str) -> Uuid {
    insert_episode(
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
    .id
}

/// Store `content`'s passages, every one embedded along `axis(dim)`.
async fn store_passages(pool: &PgPool, ns: &str, episode_id: Uuid, content: &str, dim: usize) {
    let rows: Vec<NewPassage> = chunk(content)
        .into_iter()
        .map(|p| NewPassage {
            seq: p.seq,
            char_start: p.char_start as i32,
            char_end: p.char_end as i32,
            content: p.text,
            embedding: axis(dim),
        })
        .collect();
    replace_passages(pool, episode_id, ns, &rows)
        .await
        .expect("replace passages");
}

fn passage_episodes(candidates: &[RetrievalCandidate]) -> Vec<Uuid> {
    candidates
        .iter()
        .map(|c| match &c.payload {
            CandidatePayload::Passage(p) => p.episode_id,
            other => panic!("expected a passage, got {other:?}"),
        })
        .collect()
}

#[tokio::test]
async fn stored_passages_are_exact_slices_of_the_episode() {
    let pool = setup_test_pool().await;
    let ns = unique_ns();
    let content = format!(
        "Opening paragraph about Sonarr.\n\n{}\n\nThe group is users [100], so set PGID=100 → done.",
        "filler sentence. ".repeat(150)
    );
    let ep = episode(&pool, &ns, &content).await;
    store_passages(&pool, &ns, ep, &content, 3).await;

    let mismatches: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM loom_episode_passages p
         JOIN loom_episodes e ON e.id = p.episode_id
         WHERE p.episode_id = $1
           AND p.content <> substr(e.content, p.char_start + 1, p.char_end - p.char_start)",
    )
    .bind(ep)
    .fetch_one(&pool)
    .await
    .expect("count mismatches");
    assert_eq!(mismatches, 0);

    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM loom_episode_passages WHERE episode_id = $1")
            .bind(ep)
            .fetch_one(&pool)
            .await
            .expect("count passages");
    assert!(count >= 2, "a long episode should give several passages");
}

#[tokio::test]
async fn replacing_passages_does_not_duplicate() {
    let pool = setup_test_pool().await;
    let ns = unique_ns();
    let content = "One.\n\nTwo.";
    let ep = episode(&pool, &ns, content).await;
    store_passages(&pool, &ns, ep, content, 1).await;
    store_passages(&pool, &ns, ep, content, 1).await;

    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM loom_episode_passages WHERE episode_id = $1")
            .bind(ep)
            .fetch_one(&pool)
            .await
            .expect("count passages");
    assert_eq!(count, 1);

    let pending = episodes_without_passages(&pool, 10_000)
        .await
        .expect("pending episodes");
    assert!(pending.iter().all(|e| e.id != ep));
}

#[tokio::test]
async fn vector_arm_finds_nearest_passage_within_namespace_only() {
    let pool = setup_test_pool().await;
    let ns = unique_ns();
    let other_ns = unique_ns();

    let near = episode(&pool, &ns, "Near passage.").await;
    let far = episode(&pool, &ns, "Far passage.").await;
    let foreign = episode(&pool, &other_ns, "Foreign passage.").await;
    store_passages(&pool, &ns, near, "Near passage.", 11).await;
    store_passages(&pool, &ns, far, "Far passage.", 12).await;
    store_passages(&pool, &other_ns, foreign, "Foreign passage.", 11).await;

    let found = execute_passage_search(&pool, &axis(11), "unrelated words", &ns)
        .await
        .expect("passage search");
    let episodes = passage_episodes(&found);

    assert_eq!(episodes.first(), Some(&near), "nearest passage ranks first");
    assert!(
        !episodes.contains(&foreign),
        "no passage from another namespace"
    );
    assert!(
        (found[0].score - 1.0).abs() < 1e-6,
        "score is cosine similarity"
    );
}

#[tokio::test]
async fn full_text_arm_finds_exact_identifiers_the_vector_misses() {
    let pool = setup_test_pool().await;
    let ns = unique_ns();

    // The keyword passage sits on an axis orthogonal to the query vector.
    let keyword = episode(&pool, &ns, "Set PGID=100 for the sonarr container.").await;
    store_passages(
        &pool,
        &ns,
        keyword,
        "Set PGID=100 for the sonarr container.",
        20,
    )
    .await;
    for i in 0..40 {
        let text = format!("Unrelated note number {i}.");
        let ep = episode(&pool, &ns, &text).await;
        store_passages(&pool, &ns, ep, &text, 21).await;
    }

    let found = execute_passage_search(
        &pool,
        &axis(21),
        "What PGID should the Sonarr container use?",
        &ns,
    )
    .await
    .expect("passage search");

    assert!(
        passage_episodes(&found).contains(&keyword),
        "full-text match on 'sonarr' should bring the passage in"
    );
}

#[tokio::test]
async fn soft_deleted_episodes_are_not_searched() {
    let pool = setup_test_pool().await;
    let ns = unique_ns();
    let ep = episode(&pool, &ns, "Soon deleted.").await;
    store_passages(&pool, &ns, ep, "Soon deleted.", 30).await;
    soft_delete_episode(&pool, ep, "test")
        .await
        .expect("soft delete");

    let found = execute_passage_search(&pool, &axis(30), "deleted", &ns)
        .await
        .expect("passage search");
    assert!(found.is_empty());
}

#[tokio::test]
async fn forgetting_an_episode_deletes_its_passages() {
    let pool = setup_test_pool().await;
    let ns = unique_ns();
    let ep = episode(&pool, &ns, "Secret detail.\n\nMore secret detail.").await;
    store_passages(&pool, &ns, ep, "Secret detail.\n\nMore secret detail.", 40).await;

    let report = forget_episode(&pool, &ns, ep, "test")
        .await
        .expect("forget episode");
    assert_eq!(report.passages_deleted, 1);

    let left: i64 =
        sqlx::query_scalar("SELECT count(*) FROM loom_episode_passages WHERE episode_id = $1")
            .bind(ep)
            .fetch_one(&pool)
            .await
            .expect("count passages");
    assert_eq!(left, 0);
}

/// The audit log records a passage by its own id, so a query that reached the
/// episode only through passages names nothing else that is forgotten.
#[tokio::test]
async fn forgetting_an_episode_clears_queries_that_surfaced_only_its_passages() {
    let pool = setup_test_pool().await;
    let ns = unique_ns();
    let text = format!("{}\n\nLast words.", "Secret detail. ".repeat(200));
    let gone = episode(&pool, &ns, &text).await;
    let kept = episode(&pool, &ns, "Unrelated.").await;
    store_passages(&pool, &ns, gone, &text, 41).await;
    store_passages(&pool, &ns, kept, "Unrelated.", 42).await;

    let mut audits = Vec::new();
    for ep in [gone, kept] {
        let passages: Vec<Uuid> =
            sqlx::query_scalar("SELECT id FROM loom_episode_passages WHERE episode_id = $1")
                .bind(ep)
                .fetch_all(&pool)
                .await
                .expect("passage ids");
        for passage in passages {
            let audit: Uuid = sqlx::query_scalar(
                "INSERT INTO loom_audit_log (task_class, namespace, query_text, primary_class,
                                             retrieval_profile, selected_items)
                 VALUES ('chat', $1, 'a question', 'chat', 'passage_search', $2) RETURNING id",
            )
            .bind(&ns)
            .bind(serde_json::json!([{"id": passage, "memory_type": "episodic"}]))
            .fetch_one(&pool)
            .await
            .expect("insert audit");
            audits.push((audit, ep));
        }
    }
    let surfaced = audits.iter().filter(|(_, ep)| *ep == gone).count() as u64;
    assert!(surfaced >= 2, "every passage must count, not just one");

    let report = forget_episode(&pool, &ns, gone, "test")
        .await
        .expect("forget episode");
    assert_eq!(report.passages_deleted, surfaced);
    assert_eq!(report.audit_queries_cleared, surfaced);

    for (audit, ep) in audits {
        let query: Option<String> =
            sqlx::query_scalar("SELECT query_text FROM loom_audit_log WHERE id = $1")
                .bind(audit)
                .fetch_one(&pool)
                .await
                .expect("audit row");
        assert_eq!(query.is_none(), ep == gone, "audit row {audit}");
    }
}
