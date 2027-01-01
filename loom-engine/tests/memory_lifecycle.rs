//! Integration tests for the memory lifecycle (supersession, pruning,
//! summary recall, forgetting), run against the real test database.
//!
//! Supersession and pruning both shipped with bugs that only show up
//! against Postgres: pruning referenced a column `loom_procedures` does not
//! have, and supersession retired facts for every predicate. These tests run
//! the production functions end to end; do not replace them with simulated
//! logic. Supersession's LLM judgment is replaced by a hand-written response;
//! candidate selection and the writes run for real.
//!
//! Requires the test database to be running:
//! ```sh
//! docker compose -f docker-compose.test.yml up -d postgres-test
//! ```

use sqlx::PgPool;
use uuid::Uuid;

use loom_engine::db::consolidation::insert_consolidation_log;
use loom_engine::db::entities::{insert_entity, NewEntity};
use loom_engine::db::facts::{get_fact_by_id, insert_fact, supersede_fact, NewFact};
use loom_engine::db::procedures::{insert_procedure, NewProcedure};
use loom_engine::pipeline::offline::supersede::{
    apply_supersessions, load_judgement_input, supersessions_from_response, SupersessionPair,
    SupersessionResponse,
};
use loom_engine::types::fact::Fact;
use loom_engine::worker::consolidator::run_pruning_phase;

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

async fn entity(pool: &PgPool, ns: &str, name: &str) -> Uuid {
    insert_entity(
        pool,
        &NewEntity {
            name: format!("{name}-{}", Uuid::new_v4()),
            entity_type: "project".to_string(),
            namespace: ns.to_string(),
            properties: None,
            source_episodes: None,
        },
    )
    .await
    .expect("insert entity")
    .id
}

async fn fact(pool: &PgPool, ns: &str, subject: Uuid, predicate: &str, object: Uuid) -> Fact {
    insert_fact(
        pool,
        &NewFact {
            subject_id: subject,
            predicate: predicate.to_string(),
            object_id: object,
            namespace: ns.to_string(),
            source_episodes: vec![Uuid::new_v4()],
            evidence_status: "extracted".to_string(),
            evidence_strength: Some("explicit".to_string()),
            properties: None,
        },
    )
    .await
    .expect("insert fact")
    .fact
}

async fn reload(pool: &PgPool, id: Uuid) -> Fact {
    get_fact_by_id(pool, id)
        .await
        .expect("get fact")
        .expect("fact exists")
}

fn assert_current(f: &Fact) {
    assert!(f.valid_until.is_none(), "fact {} should be current", f.id);
    assert!(
        f.superseded_by.is_none(),
        "fact {} should not be superseded",
        f.id
    );
    assert_ne!(f.evidence_status, "superseded");
}

// ---------------------------------------------------------------------------
// Supersession
// ---------------------------------------------------------------------------

mod supersession {
    use super::*;

    async fn age(pool: &PgPool, fact: Uuid, days: i32) {
        // No source episode exists, so a fact is asserted at its valid_from.
        sqlx::query(
            "UPDATE loom_facts SET valid_from = now() + (INTERVAL '1 day' * $2) WHERE id = $1",
        )
        .bind(fact)
        .bind(days as i64)
        .execute(pool)
        .await
        .expect("age fact");
    }

    fn pair(old: usize, new: usize) -> SupersessionResponse {
        SupersessionResponse {
            superseded: vec![SupersessionPair {
                old: format!("E{}", old + 1),
                new: format!("N{}", new + 1),
            }],
        }
    }

    #[tokio::test]
    async fn candidates_share_an_entity_and_exclude_the_batch() {
        let pool = setup_test_pool().await;
        let ns = unique_ns();
        let loom = entity(&pool, &ns, "Loom").await;
        let gemma = entity(&pool, &ns, "gemma4").await;
        let qwen = entity(&pool, &ns, "Qwen3.8").await;
        let ollama = entity(&pool, &ns, "Ollama").await;
        let postgres = entity(&pool, &ns, "Postgres").await;
        let other = entity(&pool, &ns, "Other").await;
        let rust = entity(&pool, &ns, "Rust").await;

        let on_subject = fact(&pool, &ns, loom, "extracts_facts_with", gemma).await;
        let on_object = fact(&pool, &ns, qwen, "served_by", ollama).await;
        let unrelated = fact(&pool, &ns, other, "written_in", rust).await;
        let retired = fact(&pool, &ns, loom, "stored_in", rust).await;
        let later = fact(&pool, &ns, loom, "deployed_on", ollama).await;
        for f in [&on_subject, &on_object, &unrelated, &retired, &later] {
            age(&pool, f.id, -10).await;
        }
        age(&pool, later.id, 10).await;

        let new = fact(&pool, &ns, loom, "extracts_facts_with", qwen).await;
        let sibling = fact(&pool, &ns, loom, "stores_data_in", postgres).await;
        supersede_fact(&pool, retired.id, sibling.id)
            .await
            .expect("retire");

        let input = load_judgement_input(&pool, &ns, &[new.id, sibling.id])
            .await
            .expect("load")
            .expect("has candidates");

        let new_ids: Vec<Uuid> = input.new_facts.iter().map(|f| f.id).collect();
        assert_eq!(new_ids, [new.id, sibling.id]);
        let candidate_ids: Vec<Uuid> = input.candidates.iter().map(|f| f.id).collect();
        // Shared subject first, then shared object.
        assert_eq!(candidate_ids, [on_subject.id, on_object.id]);
    }

    #[tokio::test]
    async fn no_candidates_means_no_judgement() {
        let pool = setup_test_pool().await;
        let ns = unique_ns();
        let a = entity(&pool, &ns, "A").await;
        let b = entity(&pool, &ns, "B").await;
        let new = fact(&pool, &ns, a, "uses", b).await;

        assert!(load_judgement_input(&pool, &ns, &[new.id])
            .await
            .expect("load")
            .is_none());
    }

    // A retry can return facts an earlier attempt saw superseded; they are
    // not judged again.
    #[tokio::test]
    async fn non_current_new_facts_are_not_judged() {
        let pool = setup_test_pool().await;
        let ns = unique_ns();
        let loom = entity(&pool, &ns, "Loom").await;
        let a = entity(&pool, &ns, "A").await;
        let b = entity(&pool, &ns, "B").await;
        let existing = fact(&pool, &ns, loom, "uses", a).await;
        let new = fact(&pool, &ns, loom, "uses", b).await;
        let newer = fact(&pool, &ns, loom, "relies_on", b).await;
        supersede_fact(&pool, new.id, newer.id)
            .await
            .expect("retire new");

        assert!(load_judgement_input(&pool, &ns, &[new.id])
            .await
            .expect("load")
            .is_none());
        assert_current(&reload(&pool, existing.id).await);
    }

    #[tokio::test]
    async fn judged_pair_supersedes_and_invalidates_summaries() {
        let pool = setup_test_pool().await;
        let ns = unique_ns();
        let loom = entity(&pool, &ns, "Loom").await;
        let gemma = entity(&pool, &ns, "gemma4").await;
        let qwen = entity(&pool, &ns, "Qwen3.8").await;
        let rust = entity(&pool, &ns, "Rust").await;
        let old = fact(&pool, &ns, loom, "extracts_facts_with", gemma).await;
        let kept = fact(&pool, &ns, loom, "written_in", rust).await;
        age(&pool, old.id, -10).await;
        age(&pool, kept.id, -10).await;
        let summary: Uuid = sqlx::query_scalar(
            "INSERT INTO loom_summaries
               (namespace, subject_entity_id, summary_text, source_facts, cluster_facts,
                fact_count, synthesis_model, synthesis_prompt_ver)
             VALUES ($1, $2, 'summary', $3, $3, 1, 'test', 'test') RETURNING id",
        )
        .bind(&ns)
        .bind(loom)
        .bind(vec![old.id])
        .fetch_one(&pool)
        .await
        .expect("insert summary");

        let new = fact(&pool, &ns, loom, "extracts_facts_with", qwen).await;
        let input = load_judgement_input(&pool, &ns, &[new.id])
            .await
            .expect("load")
            .expect("has candidates");
        let old_label = input
            .candidates
            .iter()
            .position(|f| f.id == old.id)
            .unwrap();

        let supersessions = supersessions_from_response(&pair(old_label, 0), &input);
        assert_eq!(
            apply_supersessions(&pool, &supersessions)
                .await
                .expect("apply"),
            1
        );

        let retired = reload(&pool, old.id).await;
        assert_eq!(retired.superseded_by, Some(new.id));
        assert_eq!(retired.evidence_status, "superseded");
        assert_eq!(retired.valid_until, Some(new.valid_from));
        assert_current(&reload(&pool, kept.id).await);
        assert_current(&reload(&pool, new.id).await);

        let invalidated: bool = sqlx::query_scalar(
            "SELECT invalidated_at IS NOT NULL FROM loom_summaries WHERE id = $1",
        )
        .bind(summary)
        .fetch_one(&pool)
        .await
        .expect("read summary");
        assert!(invalidated);
    }
}

// ---------------------------------------------------------------------------
// Pruning
// ---------------------------------------------------------------------------

mod pruning {
    use super::*;

    async fn procedure(pool: &PgPool, ns: &str, days_since_observed: i32) -> Uuid {
        let p = insert_procedure(
            pool,
            &NewProcedure {
                pattern: format!("pattern-{}", Uuid::new_v4()),
                category: None,
                namespace: ns.to_string(),
                source_episodes: vec![Uuid::new_v4()],
                evidence_status: "extracted".to_string(),
                confidence: 0.3,
            },
        )
        .await
        .expect("insert procedure");

        sqlx::query(
            "UPDATE loom_procedures
             SET last_observed = now() - (INTERVAL '1 day' * $2)
             WHERE id = $1",
        )
        .bind(p.id)
        .bind(days_since_observed as i64)
        .execute(pool)
        .await
        .expect("age procedure");
        p.id
    }

    async fn is_deleted(pool: &PgPool, table: &str, id: Uuid) -> bool {
        let sql = match table {
            "loom_procedures" => "SELECT deleted_at IS NOT NULL FROM loom_procedures WHERE id = $1",
            "loom_summaries" => "SELECT deleted_at IS NOT NULL FROM loom_summaries WHERE id = $1",
            other => panic!("is_deleted: unsupported table {other}"),
        };
        sqlx::query_scalar::<_, bool>(sql)
            .bind(id)
            .fetch_one(pool)
            .await
            .expect("read deleted_at")
    }

    #[tokio::test]
    async fn pruning_cycle_runs_every_step_and_logs() {
        let pool = setup_test_pool().await;
        let ns = unique_ns();

        let stale_proc = procedure(&pool, &ns, 100).await;
        let fresh_proc = procedure(&pool, &ns, 10).await;

        let stale_conflict: Uuid = sqlx::query_scalar(
            "INSERT INTO loom_resolution_conflicts
               (entity_name, entity_type, namespace, candidates, created_at)
             VALUES ('X', 'project', $1, '[]'::jsonb, now() - INTERVAL '61 days')
             RETURNING id",
        )
        .bind(&ns)
        .fetch_one(&pool)
        .await
        .expect("insert conflict");

        let subject = entity(&pool, &ns, "Subject").await;
        let stale_summary: Uuid = sqlx::query_scalar(
            "INSERT INTO loom_summaries
               (namespace, subject_entity_id, summary_text, source_facts, fact_count,
                synthesis_model, synthesis_prompt_ver, invalidated_at)
             VALUES ($1, $2, 'summary', '{}', 0, 'test', 'test', now() - INTERVAL '31 days')
             RETURNING id",
        )
        .bind(&ns)
        .bind(subject)
        .fetch_one(&pool)
        .await
        .expect("insert summary");

        let log = run_pruning_phase(&pool, &ns, 90, 60, 30).await;

        assert_eq!(log.error_detail, None, "pruning reported errors");
        assert_eq!(log.procedures_pruned, Some(1));
        assert_eq!(log.conflicts_resolved, Some(1));
        assert_eq!(log.summaries_invalidated, Some(1));

        assert!(is_deleted(&pool, "loom_procedures", stale_proc).await);
        assert!(!is_deleted(&pool, "loom_procedures", fresh_proc).await);
        assert!(is_deleted(&pool, "loom_summaries", stale_summary).await);
        let resolved: bool =
            sqlx::query_scalar("SELECT resolved FROM loom_resolution_conflicts WHERE id = $1")
                .bind(stale_conflict)
                .fetch_one(&pool)
                .await
                .expect("read conflict");
        assert!(resolved);

        let row = insert_consolidation_log(&pool, &log)
            .await
            .expect("pruning log insert");
        assert_eq!(row.status, "completed");
        assert!(row.completed_at.is_some());
    }

    #[tokio::test]
    async fn failed_run_is_logged_as_failed() {
        let pool = setup_test_pool().await;
        let mut log = run_pruning_phase(&pool, &unique_ns(), 90, 60, 30).await;
        log.error_detail = Some("procedures: simulated".to_string());

        let row = insert_consolidation_log(&pool, &log)
            .await
            .expect("log insert");
        assert_eq!(row.status, "failed");
        assert_eq!(row.error_detail.as_deref(), Some("procedures: simulated"));
    }
}

// ---------------------------------------------------------------------------
// Summary recall
// ---------------------------------------------------------------------------

mod summary_recall {
    use super::*;
    use loom_engine::pipeline::online::retrieve::{
        execute_profiles, CandidatePayload, MemoryType, RetrievalProfile,
    };
    use loom_engine::types::classification::TaskClass;
    use pgvector::Vector;

    /// A unit vector along one axis, so cosine similarity is exact.
    fn axis(i: usize) -> Vector {
        let mut v = vec![0.0f32; 768];
        v[i] = 1.0;
        Vector::from(v)
    }

    async fn summary(
        pool: &PgPool,
        ns: &str,
        subject: Uuid,
        embedding: Vector,
        invalidated: bool,
    ) -> Uuid {
        let id: Uuid = sqlx::query_scalar(
            "INSERT INTO loom_summaries
               (namespace, subject_entity_id, summary_text, source_facts, fact_count,
                synthesis_model, synthesis_prompt_ver, invalidated_at)
             VALUES ($1, $2, 'Loom is a Rust engine backed by PostgreSQL.', '{}', 2,
                     'test', 'test', CASE WHEN $3 THEN now() END)
             RETURNING id",
        )
        .bind(ns)
        .bind(subject)
        .bind(invalidated)
        .fetch_one(pool)
        .await
        .expect("insert summary");
        sqlx::query("INSERT INTO loom_summary_state (summary_id, embedding, token_count) VALUES ($1, $2, 20)")
            .bind(id)
            .bind(embedding)
            .execute(pool)
            .await
            .expect("insert summary state");
        id
    }

    #[tokio::test]
    async fn fact_lookup_returns_current_summaries_only() {
        let pool = setup_test_pool().await;
        let ns = unique_ns();
        let loom = entity(&pool, &ns, "Loom").await;

        let current = summary(&pool, &ns, loom, axis(0), false).await;
        let invalidated = summary(&pool, &ns, loom, axis(0), true).await;

        let result = execute_profiles(
            &pool,
            &[RetrievalProfile::FactLookup],
            &axis(0),
            "Loom",
            &ns,
            &["Loom".to_string()],
            &TaskClass::Architecture,
        )
        .await
        .expect("execute profiles");

        let summaries: Vec<_> = result
            .candidates
            .iter()
            .filter(|c| c.memory_type == MemoryType::Summary)
            .collect();
        assert_eq!(summaries.len(), 1, "exactly the current summary");
        assert_eq!(summaries[0].id, current);
        assert_ne!(summaries[0].id, invalidated);
        match &summaries[0].payload {
            CandidatePayload::Summary(s) => assert!(s.subject_name.starts_with("Loom")),
            other => panic!("expected summary payload, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn debug_queries_see_summaries_without_fact_lookup() {
        let pool = setup_test_pool().await;
        let ns = unique_ns();
        let loom = entity(&pool, &ns, "Loom").await;
        let current = summary(&pool, &ns, loom, axis(0), false).await;

        let result = execute_profiles(
            &pool,
            &[RetrievalProfile::GraphNeighborhood],
            &axis(0),
            "Loom",
            &ns,
            &["Loom".to_string()],
            &TaskClass::Debug,
        )
        .await
        .expect("execute profiles");

        assert!(
            result.candidates.iter().any(|c| c.id == current),
            "debug retrieval should include the current summary"
        );
    }
}

// ---------------------------------------------------------------------------
// Procedure recall
// ---------------------------------------------------------------------------

mod procedure_recall {
    use super::*;
    use loom_engine::pipeline::online::compile::{compile_package, CompilationInput};
    use loom_engine::pipeline::online::rank::rank_candidates;
    use loom_engine::pipeline::online::retrieve::{execute_profiles, merge_profiles};
    use loom_engine::pipeline::online::weight::apply_weights;
    use loom_engine::types::classification::TaskClass;
    use loom_engine::types::compilation::OutputFormat;
    use pgvector::Vector;

    fn axis(i: usize) -> Vector {
        let mut v = vec![0.0f32; 768];
        v[i] = 1.0;
        Vector::from(v)
    }

    /// Insert a procedure with an embedding; `promoted` sets it to the state
    /// the offline flagger leaves after enough observations.
    async fn procedure(pool: &PgPool, ns: &str, pattern: &str, promoted: bool) -> Uuid {
        let p = insert_procedure(
            pool,
            &NewProcedure {
                pattern: pattern.to_string(),
                category: None,
                namespace: ns.to_string(),
                source_episodes: vec![Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4()],
                evidence_status: "extracted".to_string(),
                confidence: 0.3,
            },
        )
        .await
        .expect("insert procedure");
        if promoted {
            sqlx::query(
                "UPDATE loom_procedures
                 SET evidence_status = 'promoted', confidence = 0.9, observation_count = 4
                 WHERE id = $1",
            )
            .bind(p.id)
            .execute(pool)
            .await
            .expect("promote procedure");
        }
        sqlx::query("UPDATE loom_procedures SET embedding = $2 WHERE id = $1")
            .bind(p.id)
            .bind(axis(0))
            .execute(pool)
            .await
            .expect("embed procedure");
        p.id
    }

    /// Run the online pipeline the way `loom_think` does, minus classification
    /// and query embedding.
    async fn compile(pool: &PgPool, ns: &str, class: TaskClass, format: OutputFormat) -> String {
        let profiles = merge_profiles(&class, None);
        let retrieved = execute_profiles(pool, &profiles, &axis(0), "", ns, &[], &class)
            .await
            .expect("execute profiles");
        let ranked = rank_candidates(apply_weights(retrieved.candidates, &class));
        compile_package(CompilationInput {
            namespace: ns.to_string(),
            task_class: class,
            target_model: "test".to_string(),
            format,
            warm_tier_budget: 3000,
            hot_tier_items: vec![],
            ranked_candidates: ranked,
        })
        .package
        .context_package
    }

    #[tokio::test]
    async fn promoted_procedure_reaches_both_package_formats() {
        let pool = setup_test_pool().await;
        let ns = unique_ns();
        let other_ns = unique_ns();
        let pattern = format!("Check APIM logs before the app logs {}", Uuid::new_v4());
        let unpromoted = format!("Unpromoted pattern {}", Uuid::new_v4());
        let foreign = format!("Other namespace pattern {}", Uuid::new_v4());
        procedure(&pool, &ns, &pattern, true).await;
        procedure(&pool, &ns, &unpromoted, false).await;
        procedure(&pool, &other_ns, &foreign, true).await;

        // Writing maps only to fact_lookup: procedures must not depend on a
        // profile slot to appear.
        let structured = compile(&pool, &ns, TaskClass::Writing, OutputFormat::Structured).await;
        let patterns = structured
            .split("<patterns>")
            .nth(1)
            .and_then(|rest| rest.split("</patterns>").next())
            .expect("structured package has a <patterns> section");
        assert!(
            patterns.contains(&pattern),
            "procedure in <patterns>: {structured}"
        );
        assert!(
            !structured.contains(&unpromoted),
            "unpromoted procedure leaked"
        );
        assert!(
            !structured.contains(&foreign),
            "other namespace's procedure leaked"
        );

        let compact = compile(&pool, &ns, TaskClass::Debug, OutputFormat::Compact).await;
        let parsed: serde_json::Value = serde_json::from_str(&compact).expect("compact is JSON");
        let patterns = parsed["patterns"].as_array().expect("patterns array");
        assert_eq!(
            patterns.len(),
            1,
            "exactly the promoted procedure: {compact}"
        );
        assert_eq!(patterns[0]["p"], pattern.as_str());
    }

    #[tokio::test]
    async fn compliance_packages_carry_no_procedures() {
        let pool = setup_test_pool().await;
        let ns = unique_ns();
        let pattern = format!("Skip the change review {}", Uuid::new_v4());
        procedure(&pool, &ns, &pattern, true).await;

        let structured = compile(&pool, &ns, TaskClass::Compliance, OutputFormat::Structured).await;
        assert!(!structured.contains(&pattern), "compliance got a procedure");
    }
}

// ---------------------------------------------------------------------------
// Forgetting
// ---------------------------------------------------------------------------

mod forgetting {
    use super::*;
    use loom_engine::db::episodes::{insert_episode, NewEpisode};
    use loom_engine::db::forget::{forget_episode, forget_fact, ForgetError};

    async fn episode(pool: &PgPool, ns: &str, content: &str) -> Uuid {
        insert_episode(
            pool,
            &NewEpisode {
                source: "test".to_string(),
                source_id: None,
                source_event_id: Some(format!("evt-{}", Uuid::new_v4())),
                content: content.to_string(),
                content_hash: format!("hash-{}", Uuid::new_v4()),
                occurred_at: chrono::Utc::now(),
                namespace: ns.to_string(),
                metadata: Some(serde_json::json!({"session": "secret-session"})),
                participants: Some(vec!["jason".to_string()]),
                ingestion_mode: "live_mcp_capture".to_string(),
                parser_version: None,
                parser_source_schema: None,
            },
        )
        .await
        .expect("insert episode")
        .id
    }

    async fn entity_from(pool: &PgPool, ns: &str, name: &str, episodes: Vec<Uuid>) -> Uuid {
        insert_entity(
            pool,
            &NewEntity {
                name: format!("{name}-{}", Uuid::new_v4()),
                entity_type: "technology".to_string(),
                namespace: ns.to_string(),
                properties: None,
                source_episodes: Some(episodes),
            },
        )
        .await
        .expect("insert entity")
        .id
    }

    async fn fact_from(
        pool: &PgPool,
        ns: &str,
        subject: Uuid,
        object: Uuid,
        episodes: Vec<Uuid>,
    ) -> Uuid {
        insert_fact(
            pool,
            &NewFact {
                subject_id: subject,
                predicate: "uses".to_string(),
                object_id: object,
                namespace: ns.to_string(),
                source_episodes: episodes,
                evidence_status: "extracted".to_string(),
                evidence_strength: None,
                properties: None,
            },
        )
        .await
        .expect("insert fact")
        .fact
        .id
    }

    async fn summary_citing(pool: &PgPool, ns: &str, subject: Uuid, facts: &[Uuid]) -> Uuid {
        sqlx::query_scalar(
            "INSERT INTO loom_summaries
               (namespace, subject_entity_id, summary_text, source_facts, fact_count,
                synthesis_model, synthesis_prompt_ver)
             VALUES ($1, $2, 'summary', $3, $4, 'test', 'test')
             RETURNING id",
        )
        .bind(ns)
        .bind(subject)
        .bind(facts)
        .bind(facts.len() as i32)
        .fetch_one(pool)
        .await
        .expect("insert summary")
    }

    #[tokio::test]
    async fn forgetting_an_episode_purges_content_and_cascades() {
        let pool = setup_test_pool().await;
        let ns = unique_ns();
        let forgotten = episode(&pool, &ns, "Loom uses a secret database").await;
        let kept = episode(&pool, &ns, "Loom uses Rust").await;

        let loom = entity_from(&pool, &ns, "Loom", vec![forgotten, kept]).await;
        let secret_db = entity_from(&pool, &ns, "SecretDB", vec![forgotten]).await;
        let rust = entity_from(&pool, &ns, "Rust", vec![kept]).await;

        let sole = fact_from(&pool, &ns, loom, secret_db, vec![forgotten]).await;
        let shared = fact_from(&pool, &ns, loom, rust, vec![forgotten, kept]).await;
        let summary = summary_citing(&pool, &ns, loom, &[sole, shared]).await;

        let report = forget_episode(&pool, &ns, forgotten, "user asked")
            .await
            .expect("forget");

        assert_eq!(report.episodes_purged, 1);
        assert_eq!(report.facts_deleted, 1);
        assert_eq!(report.facts_detached, 1);
        assert_eq!(report.summaries_invalidated, 1);
        assert_eq!(report.entities_deleted, 1);

        let (content, has_embedding, metadata, participants, reason): (
            String,
            bool,
            serde_json::Value,
            Option<Vec<String>>,
            Option<String>,
        ) = sqlx::query_as(
            "SELECT content, embedding IS NOT NULL, metadata, participants, deletion_reason
             FROM loom_episodes WHERE id = $1 AND deleted_at IS NOT NULL",
        )
        .bind(forgotten)
        .fetch_one(&pool)
        .await
        .expect("tombstone row");
        assert_eq!(content, "");
        assert!(!has_embedding);
        assert_eq!(metadata, serde_json::json!({}));
        assert_eq!(participants, None);
        assert_eq!(reason.as_deref(), Some("user asked"));

        assert!(reload(&pool, sole).await.deleted_at.is_some());
        let shared = reload(&pool, shared).await;
        assert!(shared.deleted_at.is_none());
        assert_eq!(shared.source_episodes, vec![kept]);

        let invalidated: bool = sqlx::query_scalar(
            "SELECT invalidated_at IS NOT NULL FROM loom_summaries WHERE id = $1",
        )
        .bind(summary)
        .fetch_one(&pool)
        .await
        .expect("summary");
        assert!(invalidated);

        let deleted: Vec<(Uuid, bool)> = sqlx::query_as(
            "SELECT id, deleted_at IS NOT NULL FROM loom_entities WHERE id = ANY($1)",
        )
        .bind(vec![loom, secret_db, rust])
        .fetch_all(&pool)
        .await
        .expect("entities");
        for (id, is_deleted) in deleted {
            assert_eq!(is_deleted, id == secret_db, "entity {id}");
        }

        // Forgetting twice is a clean not-found, not a silent success.
        assert!(matches!(
            forget_episode(&pool, &ns, forgotten, "again").await,
            Err(ForgetError::NotFound(..))
        ));
    }

    #[tokio::test]
    async fn forgetting_respects_namespace_isolation() {
        let pool = setup_test_pool().await;
        let ns = unique_ns();
        let ep = episode(&pool, &ns, "private").await;

        assert!(matches!(
            forget_episode(&pool, &unique_ns(), ep, "wrong ns").await,
            Err(ForgetError::NotFound(..))
        ));

        let content: String = sqlx::query_scalar("SELECT content FROM loom_episodes WHERE id = $1")
            .bind(ep)
            .fetch_one(&pool)
            .await
            .expect("episode");
        assert_eq!(content, "private");
    }

    #[tokio::test]
    async fn episode_mid_processing_is_refused() {
        let pool = setup_test_pool().await;
        let ns = unique_ns();
        let ep = episode(&pool, &ns, "in flight").await;
        sqlx::query("UPDATE loom_episodes SET processing_status = 'processing' WHERE id = $1")
            .bind(ep)
            .execute(&pool)
            .await
            .expect("mark processing");

        assert!(matches!(
            forget_episode(&pool, &ns, ep, "too soon").await,
            Err(ForgetError::Processing(_))
        ));
    }

    #[tokio::test]
    async fn forgetting_a_fact_invalidates_its_summaries() {
        let pool = setup_test_pool().await;
        let ns = unique_ns();
        let a = entity(&pool, &ns, "A").await;
        let b = entity(&pool, &ns, "B").await;
        let f = fact(&pool, &ns, a, "uses", b).await;
        let summary = summary_citing(&pool, &ns, a, &[f.id]).await;

        let report = forget_fact(&pool, &ns, f.id).await.expect("forget fact");
        assert_eq!(report.facts_deleted, 1);
        assert_eq!(report.summaries_invalidated, 1);
        assert!(reload(&pool, f.id).await.deleted_at.is_some());

        let invalidated: bool = sqlx::query_scalar(
            "SELECT invalidated_at IS NOT NULL FROM loom_summaries WHERE id = $1",
        )
        .bind(summary)
        .fetch_one(&pool)
        .await
        .expect("summary");
        assert!(invalidated);

        assert!(matches!(
            forget_fact(&pool, &ns, f.id).await,
            Err(ForgetError::NotFound(..))
        ));
    }

    #[tokio::test]
    async fn forgetting_the_newer_value_restores_the_older_one() {
        let pool = setup_test_pool().await;
        let ns = unique_ns();
        let x = entity(&pool, &ns, "X").await;
        let alice = entity(&pool, &ns, "Alice").await;
        let bob = entity(&pool, &ns, "Bob").await;
        let old = fact(&pool, &ns, x, "owned_by", alice).await;
        let new = fact(&pool, &ns, x, "owned_by", bob).await;
        supersede_fact(&pool, old.id, new.id)
            .await
            .expect("supersede");

        let report = forget_fact(&pool, &ns, new.id).await.expect("forget");
        assert_eq!(report.facts_restored, 1);

        let old = reload(&pool, old.id).await;
        assert_current(&old);
        assert_eq!(old.superseded_by, None);
        assert_eq!(old.evidence_status, "extracted");
    }

    #[tokio::test]
    async fn forgetting_a_middle_value_repoints_the_chain() {
        let pool = setup_test_pool().await;
        let ns = unique_ns();
        let x = entity(&pool, &ns, "X").await;
        let (a, b, c) = (
            entity(&pool, &ns, "Alice").await,
            entity(&pool, &ns, "Bob").await,
            entity(&pool, &ns, "Carol").await,
        );
        let fa = fact(&pool, &ns, x, "owned_by", a).await;
        let fb = fact(&pool, &ns, x, "owned_by", b).await;
        let fc = fact(&pool, &ns, x, "owned_by", c).await;
        supersede_fact(&pool, fa.id, fb.id)
            .await
            .expect("supersede a");
        supersede_fact(&pool, fb.id, fc.id)
            .await
            .expect("supersede b");

        let report = forget_fact(&pool, &ns, fb.id).await.expect("forget");
        assert_eq!(report.facts_restored, 0);

        let fa = reload(&pool, fa.id).await;
        assert!(fa.valid_until.is_some(), "Alice stays retired behind Carol");
        assert_eq!(fa.superseded_by, Some(fc.id));
        assert_current(&reload(&pool, fc.id).await);
    }

    #[tokio::test]
    async fn forgetting_scrubs_snapshots_and_audit_queries() {
        let pool = setup_test_pool().await;
        let ns = unique_ns();
        let a = entity(&pool, &ns, "A").await;
        let b = entity(&pool, &ns, "B").await;
        let gone = fact(&pool, &ns, a, "uses", b).await;
        let kept = fact(&pool, &ns, b, "uses", a).await;

        let snapshot: Uuid = sqlx::query_scalar(
            "INSERT INTO loom_snapshots (namespace, hot_entities, hot_facts, hot_procedures, total_tokens)
             VALUES ($1, '[]', $2, NULL, 30) RETURNING id",
        )
        .bind(&ns)
        .bind(serde_json::json!([
            {"id": gone.id, "subject_id": a, "predicate": "uses", "object_id": b},
            {"id": kept.id, "subject_id": b, "predicate": "uses", "object_id": a},
        ]))
        .fetch_one(&pool)
        .await
        .expect("insert snapshot");

        let audit = |selected: Uuid, hot: Uuid, query: &'static str| {
            let pool = pool.clone();
            let ns = ns.clone();
            async move {
                sqlx::query_scalar::<_, Uuid>(
                    "INSERT INTO loom_audit_log (task_class, namespace, query_text, primary_class,
                                                 retrieval_profile, selected_items, hot_items)
                     VALUES ('chat', $1, $2, 'chat', 'fact_lookup', $3, $4) RETURNING id",
                )
                .bind(&ns)
                .bind(query)
                .bind(serde_json::json!([{"id": selected, "memory_type": "semantic"}]))
                .bind(serde_json::json!([{"id": hot, "memory_type": "semantic"}]))
                .fetch_one(&pool)
                .await
                .expect("insert audit")
            }
        };
        let unrelated_id = Uuid::new_v4();
        let surfaced_warm = audit(gone.id, unrelated_id, "what does A use?").await;
        let surfaced_hot = audit(kept.id, gone.id, "tell me about A").await;
        let unrelated = audit(kept.id, unrelated_id, "what does B use?").await;

        let report = forget_fact(&pool, &ns, gone.id).await.expect("forget");
        assert_eq!(report.snapshots_scrubbed, 1);
        assert_eq!(report.audit_queries_cleared, 2);

        let hot_facts: serde_json::Value =
            sqlx::query_scalar("SELECT hot_facts FROM loom_snapshots WHERE id = $1")
                .bind(snapshot)
                .fetch_one(&pool)
                .await
                .expect("snapshot");
        let ids: Vec<&str> = hot_facts
            .as_array()
            .expect("array")
            .iter()
            .map(|f| f["id"].as_str().expect("id"))
            .collect();
        assert_eq!(ids, vec![kept.id.to_string().as_str()]);

        let queries: Vec<(Uuid, Option<String>)> =
            sqlx::query_as("SELECT id, query_text FROM loom_audit_log WHERE id = ANY($1)")
                .bind(vec![surfaced_warm, surfaced_hot, unrelated])
                .fetch_all(&pool)
                .await
                .expect("audit rows");
        for (id, text) in queries {
            assert_eq!(text.is_none(), id != unrelated, "audit row {id}");
        }
    }
}

// ---------------------------------------------------------------------------
// Fact embeddings
// ---------------------------------------------------------------------------

mod fact_embeddings {
    use super::*;
    use loom_engine::config::LlmConfig;
    use loom_engine::llm::client::LlmClient;
    use loom_engine::pipeline::offline::extract::embed_pending_facts;
    use loom_engine::pipeline::offline::state::initialize_fact_serving_state;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// Fact lookup retrieval only sees facts with a serving embedding. The
    /// pipeline used to initialize serving state without one, so fact lookup
    /// returned nothing in production.
    #[tokio::test]
    async fn extraction_embeds_facts_for_fact_lookup() {
        let pool = setup_test_pool().await;
        let ns = unique_ns();
        let a = entity(&pool, &ns, "Loom").await;
        let b = entity(&pool, &ns, "Rust").await;
        let f = fact(&pool, &ns, a, "implemented_by", b).await;
        initialize_fact_serving_state(&pool, &[f.id])
            .await
            .expect("init state");

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/embeddings"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{ "embedding": vec![0.01f32; 768] }]
            })))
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
        let client = LlmClient::new(&config).expect("client");

        let embedded = embed_pending_facts(&pool, &client, &config, &ns)
            .await
            .expect("embed");
        assert_eq!(embedded, 1);

        let has_embedding: bool = sqlx::query_scalar(
            "SELECT embedding IS NOT NULL FROM loom_fact_state WHERE fact_id = $1",
        )
        .bind(f.id)
        .fetch_one(&pool)
        .await
        .expect("fact state");
        assert!(has_embedding);

        // Nothing left to embed: the next run does no work.
        let again = embed_pending_facts(&pool, &client, &config, &ns)
            .await
            .expect("embed again");
        assert_eq!(again, 0);
    }
}

// ---------------------------------------------------------------------------
// Entity resolution
// ---------------------------------------------------------------------------

mod entity_resolution {
    use super::*;
    use loom_engine::config::LlmConfig;
    use loom_engine::llm::client::LlmClient;
    use loom_engine::pipeline::offline::resolve::resolve_entity;
    use loom_engine::types::entity::ExtractedEntity;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// An embedder that returns the same vector for every input: the worst
    /// case, where every candidate scores a perfect 1.0.
    async fn constant_embedder() -> (MockServer, LlmClient, LlmConfig) {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/embeddings"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{ "embedding": vec![0.01f32; 768] }]
            })))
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
        let client = LlmClient::new(&config).expect("client");
        (server, client, config)
    }

    fn extracted(name: &str) -> ExtractedEntity {
        ExtractedEntity {
            name: name.to_string(),
            entity_type: "technology".to_string(),
            aliases: vec![],
            properties: serde_json::json!({}),
        }
    }

    /// Regression: "a React app served by Caddy" merged Caddy into React
    /// because both embedded as near-identical. Two names the extractor
    /// emitted for one episode are two entities, whatever the similarity.
    #[tokio::test]
    async fn same_episode_entities_never_merge() {
        let pool = setup_test_pool().await;
        let ns = unique_ns();
        let (_server, client, config) = constant_embedder().await;
        let episode = Uuid::new_v4();

        let react = resolve_entity(&pool, &client, &config, &extracted("React"), episode, &ns)
            .await
            .expect("resolve React");
        let caddy = resolve_entity(&pool, &client, &config, &extracted("Caddy"), episode, &ns)
            .await
            .expect("resolve Caddy");

        assert_eq!(caddy.method, "new");
        assert_ne!(caddy.entity_id, react.entity_id);
    }

    /// The guard is per episode: semantic resolution still merges across
    /// episodes, and a merge does not reset the existing entity's state.
    #[tokio::test]
    async fn cross_episode_semantic_merge_keeps_serving_state() {
        let pool = setup_test_pool().await;
        let ns = unique_ns();
        let (_server, client, config) = constant_embedder().await;

        let k8s = resolve_entity(
            &pool,
            &client,
            &config,
            &extracted("Kubernetes"),
            Uuid::new_v4(),
            &ns,
        )
        .await
        .expect("resolve Kubernetes");
        sqlx::query(
            "UPDATE loom_entity_state SET salience_score = 0.9, access_count = 7 WHERE entity_id = $1",
        )
        .bind(k8s.entity_id)
        .execute(&pool)
        .await
        .expect("bump state");

        let second = Uuid::new_v4();
        let merged = resolve_entity(&pool, &client, &config, &extracted("K8s"), second, &ns)
            .await
            .expect("resolve K8s");
        assert_eq!(merged.method, "semantic");
        assert_eq!(merged.entity_id, k8s.entity_id);

        let (salience, access, episodes): (f64, i32, Vec<Uuid>) = sqlx::query_as(
            "SELECT es.salience_score, es.access_count, e.source_episodes
             FROM loom_entities e JOIN loom_entity_state es ON es.entity_id = e.id
             WHERE e.id = $1",
        )
        .bind(k8s.entity_id)
        .fetch_one(&pool)
        .await
        .expect("entity state");
        assert!((salience - 0.9).abs() < 1e-9);
        assert_eq!(access, 7);
        assert!(episodes.contains(&second));
    }

    async fn insert(pool: &PgPool, ns: &str, name: &str, aliases: &[&str]) -> Uuid {
        insert_entity(
            pool,
            &NewEntity {
                name: name.to_string(),
                entity_type: "project".to_string(),
                namespace: ns.to_string(),
                properties: Some(serde_json::json!({ "aliases": aliases })),
                source_episodes: None,
            },
        )
        .await
        .expect("insert entity")
        .id
    }

    /// Regression: "Loom" is on file as an alias of Project Loom, but the
    /// extractor also called it "loom-engine", another entity's name. The two
    /// counted as an ambiguous match and "Loom" became a third entity.
    #[tokio::test]
    async fn an_alias_on_file_beats_the_extractors_aliases() {
        let pool = setup_test_pool().await;
        let ns = unique_ns();
        let (_server, client, config) = constant_embedder().await;
        let project = insert(&pool, &ns, "Project Loom", &["Loom"]).await;
        insert(&pool, &ns, "loom-engine", &[]).await;

        let mut loom = extracted("Loom");
        loom.aliases = vec!["loom-engine".to_string()];
        let resolved = resolve_entity(&pool, &client, &config, &loom, Uuid::new_v4(), &ns)
            .await
            .expect("resolve Loom");

        assert_eq!(resolved.method, "alias");
        assert_eq!(resolved.entity_id, project);
    }

    /// Regression: a new entity stored every alias the extractor gave it, so
    /// "Super Loom" ended up on two entities and the next mention of it
    /// matched both and became a third.
    #[tokio::test]
    async fn a_new_entity_does_not_take_names_already_on_file() {
        let pool = setup_test_pool().await;
        let ns = unique_ns();
        let (_server, client, config) = constant_embedder().await;
        let crucible = insert(&pool, &ns, "Project Crucible", &["Super Loom"]).await;
        insert(&pool, &ns, "Borg", &[]).await;
        insert(&pool, &ns, "loom-engine", &[]).await;

        let mut enterprise = extracted("Enterprise Loom");
        enterprise.aliases = ["super loom", "borg", "Loom-Engine", "Loom for Teams"]
            .map(String::from)
            .to_vec();
        let created = resolve_entity(&pool, &client, &config, &enterprise, Uuid::new_v4(), &ns)
            .await
            .expect("resolve Enterprise Loom");
        assert_eq!(created.method, "new");
        let aliases: serde_json::Value =
            sqlx::query_scalar("SELECT properties->'aliases' FROM loom_entities WHERE id = $1")
                .bind(created.entity_id)
                .fetch_one(&pool)
                .await
                .expect("aliases");
        assert_eq!(aliases, serde_json::json!(["Loom for Teams"]));

        let again = resolve_entity(
            &pool,
            &client,
            &config,
            &extracted("Super Loom"),
            Uuid::new_v4(),
            &ns,
        )
        .await
        .expect("resolve Super Loom");
        assert_eq!(again.entity_id, crucible);
    }

    /// An alias on file for two entities names neither of them, and the
    /// extractor's own aliases still resolve a name nobody has on file.
    #[tokio::test]
    async fn shared_aliases_stay_ambiguous_and_reverse_matches_still_work() {
        let pool = setup_test_pool().await;
        let ns = unique_ns();
        let (_server, client, config) = constant_embedder().await;
        insert(&pool, &ns, "Part 3: Memory", &["Part 3"]).await;
        insert(&pool, &ns, "Part 3: Adoption", &["Part 3"]).await;
        let k8s = insert(&pool, &ns, "K8s", &[]).await;

        let part = resolve_entity(
            &pool,
            &client,
            &config,
            &extracted("Part 3"),
            Uuid::new_v4(),
            &ns,
        )
        .await
        .expect("resolve Part 3");
        assert_eq!(part.method, "new");

        let mut kubernetes = extracted("Kubernetes");
        kubernetes.aliases = vec!["K8s".to_string()];
        let resolved = resolve_entity(&pool, &client, &config, &kubernetes, Uuid::new_v4(), &ns)
            .await
            .expect("resolve Kubernetes");
        assert_eq!(resolved.entity_id, k8s);
    }
}

// ---------------------------------------------------------------------------
// One current fact per triple
// ---------------------------------------------------------------------------

mod fact_merge {
    use super::*;
    use loom_engine::db::forget::forget_episode;

    fn new_fact(ns: &str, s: Uuid, o: Uuid, episode: Uuid, strength: &str) -> NewFact {
        NewFact {
            subject_id: s,
            predicate: "uses".to_string(),
            object_id: o,
            namespace: ns.to_string(),
            source_episodes: vec![episode],
            evidence_status: "extracted".to_string(),
            evidence_strength: Some(strength.to_string()),
            properties: None,
        }
    }

    #[tokio::test]
    async fn restated_fact_merges_sources_into_one_row() {
        let pool = setup_test_pool().await;
        let ns = unique_ns();
        let loom = entity(&pool, &ns, "Loom").await;
        let pg = entity(&pool, &ns, "PostgreSQL").await;
        let (ep1, ep2) = (Uuid::new_v4(), Uuid::new_v4());

        let first = insert_fact(&pool, &new_fact(&ns, loom, pg, ep1, "implied"))
            .await
            .expect("first");
        let second = insert_fact(&pool, &new_fact(&ns, loom, pg, ep2, "explicit"))
            .await
            .expect("second");
        // A retry of episode 2 changes nothing.
        let retry = insert_fact(&pool, &new_fact(&ns, loom, pg, ep2, "explicit"))
            .await
            .expect("retry");

        assert!(first.created);
        assert!(!second.created);
        assert!(!retry.created);
        assert_eq!(second.fact.id, first.fact.id);
        assert_eq!(retry.fact.source_episodes, vec![ep1, ep2]);
        assert_eq!(retry.fact.evidence_strength.as_deref(), Some("explicit"));

        let current: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM loom_facts
             WHERE namespace = $1 AND deleted_at IS NULL AND valid_until IS NULL",
        )
        .bind(&ns)
        .fetch_one(&pool)
        .await
        .expect("count");
        assert_eq!(current, 1);
    }

    /// With sources merged, forgetting one of two episodes that stated a fact
    /// keeps the fact and only drops that episode from its provenance.
    #[tokio::test]
    async fn forgetting_one_source_keeps_a_corroborated_fact() {
        let pool = setup_test_pool().await;
        let ns = unique_ns();
        let mut episodes = Vec::new();
        for text in ["Loom uses PostgreSQL", "Loom still uses PostgreSQL"] {
            let id: Uuid = sqlx::query_scalar(
                "INSERT INTO loom_episodes
                   (source, content, content_hash, occurred_at, namespace, ingestion_mode)
                 VALUES ('test', $1, $2, now(), $3, 'live_mcp_capture')
                 RETURNING id",
            )
            .bind(text)
            .bind(format!("hash-{}", Uuid::new_v4()))
            .bind(&ns)
            .fetch_one(&pool)
            .await
            .expect("episode");
            episodes.push(id);
        }
        let loom = entity(&pool, &ns, "Loom").await;
        let pg = entity(&pool, &ns, "PostgreSQL").await;
        for &ep in &episodes {
            insert_fact(&pool, &new_fact(&ns, loom, pg, ep, "explicit"))
                .await
                .expect("insert");
        }

        let report = forget_episode(&pool, &ns, episodes[0], "test")
            .await
            .expect("forget");
        assert_eq!(report.facts_deleted, 0);
        assert_eq!(report.facts_detached, 1);

        let sources: Vec<Uuid> = sqlx::query_scalar(
            "SELECT source_episodes FROM loom_facts
             WHERE namespace = $1 AND deleted_at IS NULL",
        )
        .bind(&ns)
        .fetch_one(&pool)
        .await
        .expect("fact");
        assert_eq!(sources, vec![episodes[1]]);
    }
}

// ---------------------------------------------------------------------------
// Conflict merge
// ---------------------------------------------------------------------------

mod conflict_merge {
    use super::*;
    use loom_engine::db::entity_merge::{merge_conflict, MergeError};

    async fn named(pool: &PgPool, ns: &str, name: &str, episodes: Vec<Uuid>) -> Uuid {
        insert_entity(
            pool,
            &NewEntity {
                name: name.to_string(),
                entity_type: "technology".to_string(),
                namespace: ns.to_string(),
                properties: Some(serde_json::json!({ "aliases": ["kube"] })),
                source_episodes: Some(episodes),
            },
        )
        .await
        .expect("insert entity")
        .id
    }

    async fn conflict_for(pool: &PgPool, ns: &str, name: &str) -> Uuid {
        sqlx::query_scalar(
            "INSERT INTO loom_resolution_conflicts (entity_name, entity_type, namespace, candidates)
             VALUES ($1, 'technology', $2, '[]') RETURNING id",
        )
        .bind(name)
        .bind(ns)
        .fetch_one(pool)
        .await
        .expect("conflict")
    }

    #[tokio::test]
    async fn merge_moves_facts_and_retires_the_duplicate_entity() {
        let pool = setup_test_pool().await;
        let ns = unique_ns();
        let (ep_t, ep_s) = (Uuid::new_v4(), Uuid::new_v4());
        let target = named(&pool, &ns, "Kubernetes", vec![ep_t]).await;
        let source = named(&pool, &ns, "K8s", vec![ep_s]).await;
        let workers = entity(&pool, &ns, "Workers").await;
        let helm = entity(&pool, &ns, "Helm").await;

        // Repointed: only the source knows this.
        let runs = fact(&pool, &ns, workers, "deployed_to", source).await;
        // Folded: both entities use Helm.
        let t_helm = fact(&pool, &ns, target, "uses", helm).await;
        let s_helm = fact(&pool, &ns, source, "uses", helm).await;
        // Deleted: would become Kubernetes depends_on Kubernetes.
        let loop_fact = fact(&pool, &ns, source, "depends_on", target).await;

        let conflict = conflict_for(&pool, &ns, "K8s").await;
        let report = merge_conflict(&pool, conflict, target)
            .await
            .expect("merge");

        assert_eq!(report.merged_entity_id, source);
        assert_eq!(report.facts_repointed, 1);
        assert_eq!(report.facts_folded, 1);
        assert_eq!(report.facts_deleted, 1);

        assert_eq!(reload(&pool, runs.id).await.object_id, target);
        assert!(reload(&pool, s_helm.id).await.deleted_at.is_some());
        let t_helm = reload(&pool, t_helm.id).await;
        assert!(t_helm.deleted_at.is_none());
        assert!(t_helm.source_episodes.contains(&s_helm.source_episodes[0]));
        assert!(reload(&pool, loop_fact.id).await.deleted_at.is_some());

        let (source_deleted, merged_into): (bool, Option<String>) = sqlx::query_as(
            "SELECT deleted_at IS NOT NULL, properties->>'merged_into' FROM loom_entities WHERE id = $1",
        )
        .bind(source)
        .fetch_one(&pool)
        .await
        .expect("source");
        assert!(source_deleted);
        assert_eq!(merged_into, Some(target.to_string()));

        let (episodes, aliases): (Vec<Uuid>, serde_json::Value) = sqlx::query_as(
            "SELECT source_episodes, properties->'aliases' FROM loom_entities WHERE id = $1",
        )
        .bind(target)
        .fetch_one(&pool)
        .await
        .expect("target");
        assert_eq!(episodes, vec![ep_t, ep_s]);
        let aliases: Vec<String> = serde_json::from_value(aliases).expect("aliases");
        assert!(aliases.contains(&"K8s".to_string()));
        assert!(aliases.contains(&"kube".to_string()));
        assert!(!aliases.contains(&"Kubernetes".to_string()));

        let resolution: String =
            sqlx::query_scalar("SELECT resolution FROM loom_resolution_conflicts WHERE id = $1")
                .bind(conflict)
                .fetch_one(&pool)
                .await
                .expect("conflict");
        assert_eq!(resolution, format!("merged:{target}"));

        assert!(matches!(
            merge_conflict(&pool, conflict, target).await,
            Err(MergeError::AlreadyResolved(_))
        ));
    }

    #[tokio::test]
    async fn merge_target_must_be_live_in_the_same_namespace() {
        let pool = setup_test_pool().await;
        let ns = unique_ns();
        named(&pool, &ns, "K8s", vec![]).await;
        let elsewhere = named(&pool, &unique_ns(), "Kubernetes", vec![]).await;
        let conflict = conflict_for(&pool, &ns, "K8s").await;

        assert!(matches!(
            merge_conflict(&pool, conflict, elsewhere).await,
            Err(MergeError::InvalidTarget(..))
        ));
        let resolved: Option<bool> =
            sqlx::query_scalar("SELECT resolved FROM loom_resolution_conflicts WHERE id = $1")
                .bind(conflict)
                .fetch_one(&pool)
                .await
                .expect("conflict");
        assert_eq!(resolved, Some(false));
    }
}

// ---------------------------------------------------------------------------
// Salience, archival, and fact recency (ADR-013)
// ---------------------------------------------------------------------------

mod lifecycle_state {
    use super::*;
    use loom_engine::db::entities::{update_entity_aliases, update_entity_state};
    use loom_engine::db::facts::update_fact_state;
    use loom_engine::pipeline::offline::state::{
        decay_salience, record_selection, reinforce_facts,
    };
    use loom_engine::pipeline::online::rank::score_recency;
    use loom_engine::pipeline::online::retrieve::{
        execute_fact_lookup, execute_graph_neighborhood, CandidatePayload,
    };
    use loom_engine::worker::scheduler::run_tier_management;
    use pgvector::Vector;

    fn axis(i: usize) -> Vector {
        let mut v = vec![0.0f32; 768];
        v[i] = 1.0;
        Vector::from(v)
    }

    /// A fact with serving state and an embedding along `axis(7)`.
    async fn embedded_fact(pool: &PgPool, ns: &str, subject: Uuid, object: Uuid) -> Uuid {
        let f = fact(pool, ns, subject, "uses", object).await;
        update_fact_state(pool, f.id, Some(&axis(7)), 0.5, "warm", 0, None, false)
            .await
            .expect("fact state");
        f.id
    }

    async fn fact_state(pool: &PgPool, id: Uuid) -> (f64, i32, Option<String>, bool) {
        sqlx::query_as(
            "SELECT salience_score, access_count, tier, last_accessed IS NOT NULL
             FROM loom_fact_state WHERE fact_id = $1",
        )
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("fact state row")
    }

    async fn tier(pool: &PgPool, id: Uuid) -> String {
        fact_state(pool, id).await.2.expect("tier set")
    }

    async fn set_config(pool: &PgPool, ns: &str, decay: f64, ttl_days: i32) {
        sqlx::query(
            "INSERT INTO loom_namespace_config (namespace, salience_daily_decay, archival_ttl_days)
             VALUES ($1, $2, $3)",
        )
        .bind(ns)
        .bind(decay)
        .bind(ttl_days)
        .execute(pool)
        .await
        .expect("namespace config");
    }

    async fn backdate_access(pool: &PgPool, id: Uuid, days: i32) {
        sqlx::query(
            "UPDATE loom_fact_state SET last_accessed = now() - make_interval(days => $2)
             WHERE fact_id = $1",
        )
        .bind(id)
        .bind(days)
        .execute(pool)
        .await
        .expect("backdate access");
    }

    async fn fact_lookup_ids(pool: &PgPool, ns: &str) -> Vec<Uuid> {
        execute_fact_lookup(pool, &axis(7), ns, &[])
            .await
            .expect("fact lookup")
            .into_iter()
            .map(|c| c.id)
            .collect()
    }

    // -- Salience moves ------------------------------------------------------

    #[tokio::test]
    async fn selection_bumps_salience_and_access() {
        let pool = setup_test_pool().await;
        let ns = unique_ns();
        let a = entity(&pool, &ns, "A").await;
        let b = entity(&pool, &ns, "B").await;
        let f = embedded_fact(&pool, &ns, a, b).await;
        update_entity_state(&pool, a, None, 0.5, "warm", 0, None)
            .await
            .expect("entity state");

        // An id that is neither a fact nor an entity (e.g. an episode) is ignored.
        record_selection(&pool, &[f, a, Uuid::new_v4()])
            .await
            .expect("record selection");
        record_selection(&pool, &[f]).await.expect("record again");

        let (salience, access, _, accessed) = fact_state(&pool, f).await;
        // 0.5 → 0.55 → 0.595
        assert!((salience - 0.595).abs() < 1e-9, "fact salience {salience}");
        assert_eq!(access, 2);
        assert!(accessed);

        let (e_salience, e_access): (f64, i32) = sqlx::query_as(
            "SELECT salience_score, access_count FROM loom_entity_state WHERE entity_id = $1",
        )
        .bind(a)
        .fetch_one(&pool)
        .await
        .expect("entity state row");
        assert!(
            (e_salience - 0.55).abs() < 1e-9,
            "entity salience {e_salience}"
        );
        assert_eq!(e_access, 1);
    }

    #[tokio::test]
    async fn salience_decays_by_elapsed_days_and_is_idempotent() {
        let pool = setup_test_pool().await;
        let ns = unique_ns();
        set_config(&pool, &ns, 0.9, 90).await;
        let a = entity(&pool, &ns, "A").await;
        let b = entity(&pool, &ns, "B").await;
        let f = embedded_fact(&pool, &ns, a, b).await;
        let pinned = embedded_fact(&pool, &ns, b, a).await;

        sqlx::query(
            "UPDATE loom_fact_state
             SET salience_score = 0.8, salience_decayed_at = now() - INTERVAL '10 days',
                 pinned = (fact_id = $2)
             WHERE fact_id = ANY($1)",
        )
        .bind(vec![f, pinned])
        .bind(pinned)
        .execute(&pool)
        .await
        .expect("seed salience");

        decay_salience(&pool).await.expect("decay");
        let expected = 0.8 * 0.9f64.powi(10);
        let after_one = fact_state(&pool, f).await.0;
        assert!(
            (after_one - expected).abs() < 1e-4,
            "{after_one} vs {expected}"
        );
        assert!((fact_state(&pool, pinned).await.0 - 0.8).abs() < 1e-12);

        // A second run the same day does not decay again.
        decay_salience(&pool).await.expect("decay again");
        assert_eq!(fact_state(&pool, f).await.0, after_one);
    }

    #[tokio::test]
    async fn never_decayed_row_only_gets_stamped() {
        let pool = setup_test_pool().await;
        let ns = unique_ns();
        let a = entity(&pool, &ns, "A").await;
        let b = entity(&pool, &ns, "B").await;
        let f = embedded_fact(&pool, &ns, a, b).await;

        decay_salience(&pool).await.expect("decay");
        let (salience, stamped): (f64, bool) = sqlx::query_as(
            "SELECT salience_score, salience_decayed_at IS NOT NULL
             FROM loom_fact_state WHERE fact_id = $1",
        )
        .bind(f)
        .fetch_one(&pool)
        .await
        .expect("row");
        assert!((salience - 0.5).abs() < 1e-12);
        assert!(stamped);
    }

    // -- Archival ------------------------------------------------------------

    #[tokio::test]
    async fn tier_management_archives_unused_facts_out_of_fact_lookup() {
        let pool = setup_test_pool().await;
        let ns = unique_ns();
        let a = entity(&pool, &ns, "A").await;
        let b = entity(&pool, &ns, "B").await;
        let c = entity(&pool, &ns, "C").await;
        let stale = embedded_fact(&pool, &ns, a, b).await;
        let used = embedded_fact(&pool, &ns, a, c).await;
        let never_selected = embedded_fact(&pool, &ns, b, c).await;
        // Checked before backdating: tests run in parallel and any of them may
        // run tier management.
        assert_eq!(fact_lookup_ids(&pool, &ns).await.len(), 3);
        backdate_access(&pool, stale, 91).await;
        backdate_access(&pool, used, 89).await;
        // Never selected: aged from creation.
        sqlx::query("UPDATE loom_facts SET created_at = now() - INTERVAL '100 days' WHERE id = $1")
            .bind(never_selected)
            .execute(&pool)
            .await
            .expect("backdate creation");

        run_tier_management(&pool).await.expect("tier management");

        assert_eq!(tier(&pool, stale).await, "archived");
        assert_eq!(tier(&pool, never_selected).await, "archived");
        assert_eq!(tier(&pool, used).await, "warm");

        // Archived is not deleted: the fact row is untouched.
        assert_current(&reload(&pool, stale).await);

        let after = fact_lookup_ids(&pool, &ns).await;
        assert_eq!(after, vec![used]);
    }

    #[tokio::test]
    async fn archival_respects_pins_supersession_and_namespace_ttl() {
        let pool = setup_test_pool().await;
        let ns = unique_ns();
        let a = entity(&pool, &ns, "A").await;
        let b = entity(&pool, &ns, "B").await;
        let c = entity(&pool, &ns, "C").await;
        let pinned = embedded_fact(&pool, &ns, a, b).await;
        let old = embedded_fact(&pool, &ns, a, c).await;
        let new = embedded_fact(&pool, &ns, b, c).await;
        sqlx::query("UPDATE loom_fact_state SET pinned = true WHERE fact_id = $1")
            .bind(pinned)
            .execute(&pool)
            .await
            .expect("pin");
        supersede_fact(&pool, old, new).await.expect("supersede");
        for id in [pinned, old, new] {
            backdate_access(&pool, id, 120).await;
        }

        // A longer namespace TTL keeps a 120-day-old fact warm.
        let long_ns = unique_ns();
        set_config(&pool, &long_ns, 0.95, 365).await;
        let la = entity(&pool, &long_ns, "A").await;
        let lb = entity(&pool, &long_ns, "B").await;
        let long_lived = embedded_fact(&pool, &long_ns, la, lb).await;
        backdate_access(&pool, long_lived, 120).await;

        run_tier_management(&pool).await.expect("tier management");

        assert_eq!(tier(&pool, pinned).await, "warm");
        assert_eq!(
            tier(&pool, old).await,
            "warm",
            "superseded facts are left alone"
        );
        assert_eq!(tier(&pool, new).await, "archived");
        assert_eq!(tier(&pool, long_lived).await, "warm");
    }

    #[tokio::test]
    async fn archived_fact_is_reachable_by_graph_and_revived_by_selection() {
        let pool = setup_test_pool().await;
        let ns = unique_ns();
        let a = entity(&pool, &ns, "Archivist").await;
        let b = entity(&pool, &ns, "B").await;
        let f = embedded_fact(&pool, &ns, a, b).await;
        backdate_access(&pool, f, 91).await;
        run_tier_management(&pool).await.expect("tier management");
        assert_eq!(tier(&pool, f).await, "archived");

        // Naming the entity still reaches the fact.
        let graph = execute_graph_neighborhood(&pool, &ns, "archivist", &["archivist".to_string()])
            .await
            .expect("graph");
        assert!(
            graph.iter().any(|c| c.id == f),
            "graph should reach archived fact"
        );

        record_selection(&pool, &[f]).await.expect("select");
        let (_, access, t, _) = fact_state(&pool, f).await;
        assert_eq!(t.as_deref(), Some("warm"));
        assert_eq!(access, 1);
        assert_eq!(fact_lookup_ids(&pool, &ns).await, vec![f]);

        // And it is not re-archived on the next run.
        run_tier_management(&pool).await.expect("tier management");
        assert_eq!(tier(&pool, f).await, "warm");
    }

    /// After a merge the old name is only an alias, and a question may still
    /// use it: two words, two letters, or next to punctuation.
    #[tokio::test]
    async fn graph_lookup_finds_an_entity_by_an_alias_in_the_question() {
        let pool = setup_test_pool().await;
        let ns = unique_ns();
        let a = entity(&pool, &ns, "Project Crucible").await;
        let b = entity(&pool, &ns, "Receipt").await;
        let f = embedded_fact(&pool, &ns, a, b).await;
        let aliases = ["Super Loom", "PC", "crucible.example"].map(String::from);
        update_entity_aliases(&pool, a, &aliases)
            .await
            .expect("aliases");

        let reaches = async |ns: &str, question: &str| {
            execute_graph_neighborhood(&pool, ns, question, &[])
                .await
                .expect("graph")
                .iter()
                .any(|c| c.id == f)
        };
        assert!(reaches(&ns, "What does super loom produce?").await);
        assert!(reaches(&ns, "Is PC, the new one, finished?").await);
        assert!(reaches(&ns, "Where is crucible.example hosted").await);

        assert!(!reaches(&ns, "Which loom is super?").await, "whole alias");
        assert!(!reaches(&ns, "Did the PCs arrive?").await, "whole words");
        assert!(!reaches(&unique_ns(), "What does super loom produce?").await);
    }

    #[tokio::test]
    async fn restatement_revives_archived_fact_without_counting_as_access() {
        let pool = setup_test_pool().await;
        let ns = unique_ns();
        let a = entity(&pool, &ns, "A").await;
        let b = entity(&pool, &ns, "B").await;
        let f = embedded_fact(&pool, &ns, a, b).await;
        backdate_access(&pool, f, 91).await;
        run_tier_management(&pool).await.expect("tier management");
        assert_eq!(tier(&pool, f).await, "archived");

        // A new episode states the same triple: it merges into the same row.
        let again = insert_fact(
            &pool,
            &NewFact {
                subject_id: a,
                predicate: "uses".to_string(),
                object_id: b,
                namespace: ns.clone(),
                source_episodes: vec![Uuid::new_v4()],
                evidence_status: "extracted".to_string(),
                evidence_strength: Some("explicit".to_string()),
                properties: None,
            },
        )
        .await
        .expect("restate");
        assert!(!again.created);
        assert_eq!(again.fact.id, f);

        reinforce_facts(&pool, &[f]).await.expect("reinforce");
        let (salience, access, t, _) = fact_state(&pool, f).await;
        assert_eq!(t.as_deref(), Some("warm"));
        assert_eq!(access, 0);
        assert!((salience - 0.5).abs() < 1e-12);
        run_tier_management(&pool).await.expect("tier management");
        assert_eq!(tier(&pool, f).await, "warm");
    }

    // -- Fact recency --------------------------------------------------------

    #[tokio::test]
    async fn fact_recency_comes_from_valid_from_or_last_access() {
        let pool = setup_test_pool().await;
        let ns = unique_ns();
        let a = entity(&pool, &ns, "A").await;
        let b = entity(&pool, &ns, "B").await;
        let c = entity(&pool, &ns, "C").await;
        let fresh = embedded_fact(&pool, &ns, a, b).await;
        let old = embedded_fact(&pool, &ns, a, c).await;
        let old_but_used = embedded_fact(&pool, &ns, b, c).await;
        sqlx::query(
            "UPDATE loom_facts SET valid_from = now() - INTERVAL '60 days' WHERE id = ANY($1)",
        )
        .bind(vec![old, old_but_used])
        .execute(&pool)
        .await
        .expect("backdate valid_from");
        backdate_access(&pool, old_but_used, 1).await;

        let candidates = execute_fact_lookup(&pool, &axis(7), &ns, &[])
            .await
            .expect("fact lookup");
        let recency = |id: Uuid| {
            let c = candidates.iter().find(|c| c.id == id).expect("candidate");
            assert!(matches!(c.payload, CandidatePayload::Fact(_)));
            score_recency(c)
        };

        let (r_fresh, r_old, r_used) = (recency(fresh), recency(old), recency(old_but_used));
        assert!(r_fresh > 0.99, "fresh {r_fresh}");
        // Two 30-day half-lives.
        assert!((r_old - 0.25).abs() < 0.01, "old {r_old}");
        assert!(r_used > 0.97, "used {r_used}");
    }
}

// ---------------------------------------------------------------------------
// Consolidation cluster selection
// ---------------------------------------------------------------------------

mod cluster_selection {
    use super::*;
    use loom_engine::db::entities::{invalidate_entity_summaries, mark_consolidation_attempt};
    use loom_engine::worker::consolidator::identify_clusters;

    /// Insert `n` facts about `subject`, aged past the 48 h eligibility window.
    async fn old_facts(pool: &PgPool, ns: &str, subject: Uuid, n: usize) -> Vec<Uuid> {
        let mut ids = Vec::new();
        for _ in 0..n {
            let object = entity(pool, ns, "Object").await;
            let f = fact(pool, ns, subject, "uses", object).await;
            sqlx::query(
                "UPDATE loom_facts SET created_at = now() - INTERVAL '3 days' WHERE id = $1",
            )
            .bind(f.id)
            .execute(pool)
            .await
            .expect("age fact");
            ids.push(f.id);
        }
        ids
    }

    async fn summary(pool: &PgPool, ns: &str, subject: Uuid, source_facts: &[Uuid]) -> Uuid {
        sqlx::query_scalar(
            "INSERT INTO loom_summaries
               (namespace, subject_entity_id, summary_text, source_facts, cluster_facts,
                fact_count, synthesis_model, synthesis_prompt_ver)
             VALUES ($1, $2, 'summary', $3, $3, $4, 'test', 'test')
             RETURNING id",
        )
        .bind(ns)
        .bind(subject)
        .bind(source_facts)
        .bind(source_facts.len() as i32)
        .fetch_one(pool)
        .await
        .expect("insert summary")
    }

    async fn selected(pool: &PgPool, ns: &str) -> Vec<Uuid> {
        identify_clusters(pool, ns, 5)
            .await
            .expect("identify clusters")
            .into_iter()
            .map(|c| c.entity_id)
            .collect()
    }

    #[tokio::test]
    async fn recent_facts_do_not_count_toward_a_cluster() {
        let pool = setup_test_pool().await;
        let ns = unique_ns();
        let subject = entity(&pool, &ns, "Loom").await;
        old_facts(&pool, &ns, subject, 4).await;
        let object = entity(&pool, &ns, "Fresh").await;
        fact(&pool, &ns, subject, "uses", object).await;

        assert!(selected(&pool, &ns).await.is_empty());
    }

    #[tokio::test]
    async fn summarized_entity_drops_out_until_its_facts_change() {
        let pool = setup_test_pool().await;
        let ns = unique_ns();
        let subject = entity(&pool, &ns, "Loom").await;
        let facts = old_facts(&pool, &ns, subject, 5).await;
        assert_eq!(selected(&pool, &ns).await, vec![subject]);

        summary(&pool, &ns, subject, &facts).await;
        assert!(
            selected(&pool, &ns).await.is_empty(),
            "covered entity re-selected"
        );

        old_facts(&pool, &ns, subject, 1).await;
        assert_eq!(
            selected(&pool, &ns).await,
            vec![subject],
            "new fact not noticed"
        );
    }

    // Only cited facts are a summary's sources; the rest of its cluster is
    // still covered, so the entity is not re-synthesized every night.
    #[tokio::test]
    async fn summary_citing_part_of_its_cluster_still_covers_it() {
        let pool = setup_test_pool().await;
        let ns = unique_ns();
        let subject = entity(&pool, &ns, "Loom").await;
        let facts = old_facts(&pool, &ns, subject, 5).await;
        sqlx::query(
            "INSERT INTO loom_summaries
               (namespace, subject_entity_id, summary_text, source_facts, cluster_facts,
                fact_count, synthesis_model, synthesis_prompt_ver)
             VALUES ($1, $2, 'summary', $3, $4, 2, 'test', 'test')",
        )
        .bind(&ns)
        .bind(subject)
        .bind(&facts[..2])
        .bind(&facts)
        .execute(&pool)
        .await
        .expect("insert summary");
        assert!(selected(&pool, &ns).await.is_empty());

        old_facts(&pool, &ns, subject, 1).await;
        assert_eq!(selected(&pool, &ns).await, vec![subject]);
    }

    #[tokio::test]
    async fn invalidated_summary_no_longer_covers_its_entity() {
        let pool = setup_test_pool().await;
        let ns = unique_ns();
        let subject = entity(&pool, &ns, "Loom").await;
        let facts = old_facts(&pool, &ns, subject, 5).await;
        summary(&pool, &ns, subject, &facts).await;
        assert!(selected(&pool, &ns).await.is_empty());

        assert_eq!(
            invalidate_entity_summaries(&pool, subject)
                .await
                .expect("invalidate"),
            1
        );
        assert_eq!(selected(&pool, &ns).await, vec![subject]);
    }

    #[tokio::test]
    async fn cap_rotates_past_summarized_entities() {
        let pool = setup_test_pool().await;
        let ns = unique_ns();
        // 21 entities: the 20 largest fill the first run's cap.
        let mut subjects = Vec::new();
        for i in 0..21 {
            let subject = entity(&pool, &ns, "Topic").await;
            let facts = old_facts(&pool, &ns, subject, 5 + (20 - i)).await;
            subjects.push((subject, facts));
        }
        let smallest = subjects[20].0;

        let first = selected(&pool, &ns).await;
        assert_eq!(first.len(), 20);
        assert!(!first.contains(&smallest));

        for (subject, facts) in &subjects[..20] {
            summary(&pool, &ns, *subject, facts).await;
        }
        assert_eq!(selected(&pool, &ns).await, vec![smallest]);
    }

    #[tokio::test]
    async fn attempted_entity_goes_behind_the_rest_of_the_queue() {
        let pool = setup_test_pool().await;
        let ns = unique_ns();
        // 21 entities, largest first; the largest one has been attempted.
        let mut subjects = Vec::new();
        for i in 0..21 {
            let subject = entity(&pool, &ns, "Topic").await;
            old_facts(&pool, &ns, subject, 5 + (20 - i)).await;
            subjects.push(subject);
        }
        let (largest, smallest) = (subjects[0], subjects[20]);
        mark_consolidation_attempt(&pool, largest)
            .await
            .expect("mark attempt");

        let picked = selected(&pool, &ns).await;
        assert_eq!(picked.len(), 20);
        assert!(!picked.contains(&largest), "attempted entity kept its slot");
        assert!(picked.contains(&smallest));
    }
}

// ---------------------------------------------------------------------------
// Entity identity: name within a namespace, whatever the type
// ---------------------------------------------------------------------------

mod entity_identity {
    use super::*;
    use loom_engine::pipeline::offline::resolve::{pass1_exact_match, pass2_alias_match};

    async fn insert(pool: &PgPool, ns: &str, name: &str, entity_type: &str) -> Uuid {
        insert_entity(
            pool,
            &NewEntity {
                name: name.to_string(),
                entity_type: entity_type.to_string(),
                namespace: ns.to_string(),
                properties: None,
                source_episodes: None,
            },
        )
        .await
        .expect("insert entity")
        .id
    }

    #[tokio::test]
    async fn same_name_with_another_type_is_the_same_entity() {
        let pool = setup_test_pool().await;
        let ns = unique_ns();
        let service = insert(&pool, &ns, "Claude", "service").await;
        let again = insert(&pool, &ns, "claude", "technology").await;
        assert_eq!(again, service);

        let entity_type: String =
            sqlx::query_scalar("SELECT entity_type FROM loom_entities WHERE id = $1")
                .bind(service)
                .fetch_one(&pool)
                .await
                .expect("entity");
        assert_eq!(entity_type, "service", "first type is kept");
    }

    #[tokio::test]
    async fn exact_and_alias_passes_ignore_type() {
        let pool = setup_test_pool().await;
        let ns = unique_ns();
        let claude = insert(&pool, &ns, "Claude", "person").await;
        sqlx::query(
            "UPDATE loom_entities SET properties = '{\"aliases\": [\"Claude.ai\"]}' WHERE id = $1",
        )
        .bind(claude)
        .execute(&pool)
        .await
        .expect("aliases");

        let exact = pass1_exact_match(&pool, "CLAUDE", &ns)
            .await
            .expect("pass 1")
            .expect("exact match");
        assert_eq!(exact.entity_id, claude);

        let alias = pass2_alias_match(&pool, "Claude.ai", &[], &ns)
            .await
            .expect("pass 2")
            .expect("alias match");
        assert_eq!(alias.entity_id, claude);
    }

    // A stored alias "loom" must catch an extracted "Loom"; containment
    // matching was case-sensitive and created a duplicate entity instead.
    #[tokio::test]
    async fn alias_pass_ignores_case() {
        let pool = setup_test_pool().await;
        let ns = unique_ns();
        let project = insert(&pool, &ns, "Project Loom", "project").await;
        sqlx::query(
            "UPDATE loom_entities SET properties = '{\"aliases\": [\"loom\"]}' WHERE id = $1",
        )
        .bind(project)
        .execute(&pool)
        .await
        .expect("aliases");

        let alias = pass2_alias_match(&pool, "Loom", &[], &ns)
            .await
            .expect("pass 2")
            .expect("alias match");
        assert_eq!(alias.entity_id, project);
    }

    #[tokio::test]
    async fn names_stay_separate_across_namespaces() {
        let pool = setup_test_pool().await;
        let (a, b) = (unique_ns(), unique_ns());
        let in_a = insert(&pool, &a, "Claude", "service").await;
        let in_b = insert(&pool, &b, "Claude", "service").await;
        assert_ne!(in_a, in_b);
    }

    #[tokio::test]
    async fn a_soft_deleted_name_can_be_created_again() {
        let pool = setup_test_pool().await;
        let ns = unique_ns();
        let old = insert(&pool, &ns, "Claude", "service").await;
        sqlx::query("UPDATE loom_entities SET deleted_at = now() WHERE id = $1")
            .bind(old)
            .execute(&pool)
            .await
            .expect("forget");

        let new = insert(&pool, &ns, "Claude", "service").await;
        assert_ne!(new, old);
    }
}
