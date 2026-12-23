//! The user's decisions on supersessions (ADR-021), against the real test
//! database. The LLM judgment is replaced by hand-built supersessions.

use chrono::Utc;
use loom_engine::db::entities::{insert_entity, NewEntity};
use loom_engine::db::episodes::{insert_episode, NewEpisode};
use loom_engine::db::facts::{get_fact_by_id, insert_fact, NewFact};
use loom_engine::db::reextract::reextract_namespace;
use loom_engine::db::supersession_review::{
    decide, list_supersessions, Decision, ReviewError, SupersessionReview,
};
use loom_engine::pipeline::offline::supersede::{apply_supersessions, Supersession};
use loom_engine::types::fact::Fact;
use sqlx::PgPool;
use uuid::Uuid;

const DEFAULT_TEST_DB_URL: &str = "postgres://loom_test:loom_test@localhost:5433/loom_test";

/// `Loom uses gemma4`, retired by `Loom uses Qwen` in its own namespace.
struct Case {
    pool: PgPool,
    ns: String,
    loom: Uuid,
    gemma: Uuid,
    qwen: Uuid,
    old: Fact,
    new: Fact,
}

async fn entity(pool: &PgPool, ns: &str, name: &str) -> Uuid {
    insert_entity(
        pool,
        &NewEntity {
            name: name.to_string(),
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

async fn fact(pool: &PgPool, ns: &str, subject: Uuid, object: Uuid) -> Fact {
    insert_fact(
        pool,
        &NewFact {
            subject_id: subject,
            predicate: "uses".to_string(),
            object_id: object,
            namespace: ns.to_string(),
            source_episodes: vec![Uuid::new_v4()],
            evidence_status: "extracted".to_string(),
            evidence_strength: None,
            properties: None,
        },
    )
    .await
    .expect("insert fact")
    .fact
}

async fn judge(pool: &PgPool, old: &Fact, new: &Fact) -> usize {
    apply_supersessions(
        pool,
        &[Supersession {
            old_fact_id: old.id,
            new_fact_id: new.id,
            valid_until: new.valid_from,
        }],
    )
    .await
    .expect("apply")
}

async fn case() -> Case {
    let url =
        std::env::var("DATABASE_URL_TEST").unwrap_or_else(|_| DEFAULT_TEST_DB_URL.to_string());
    let pool = PgPool::connect(&url)
        .await
        .expect("connect to test database");
    sqlx::migrate!("./migrations")
        .run(&pool)
        .await
        .expect("run migrations");
    let ns = format!("test-ns-{}", Uuid::new_v4());
    let loom = entity(&pool, &ns, "Loom").await;
    let gemma = entity(&pool, &ns, "gemma4").await;
    let qwen = entity(&pool, &ns, "Qwen").await;
    let old = fact(&pool, &ns, loom, gemma).await;
    let new = fact(&pool, &ns, loom, qwen).await;
    assert_eq!(judge(&pool, &old, &new).await, 1);
    Case {
        pool,
        ns,
        loom,
        gemma,
        qwen,
        old,
        new,
    }
}

impl Case {
    async fn decide(&self, decision: Decision) {
        decide(&self.pool, &self.ns, self.old.id, self.new.id, decision)
            .await
            .expect("decide");
    }

    async fn old_is_current(&self) -> bool {
        let f = get_fact_by_id(&self.pool, self.old.id)
            .await
            .expect("get fact")
            .expect("fact exists");
        assert_eq!(f.valid_until.is_none(), f.superseded_by.is_none());
        assert_eq!(f.valid_until.is_none(), f.evidence_status != "superseded");
        f.valid_until.is_none()
    }

    async fn listed(&self) -> Vec<SupersessionReview> {
        list_supersessions(&self.pool)
            .await
            .expect("list")
            .into_iter()
            .filter(|r| r.namespace == self.ns)
            .collect()
    }
}

#[tokio::test]
async fn restoring_makes_the_fact_current_and_overrules_the_judge() {
    let c = case().await;
    let listed = c.listed().await;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].old_object, "gemma4");
    assert_eq!(listed[0].new_object, "Qwen");
    assert_eq!(listed[0].decision, None);

    c.decide(Decision::Restored).await;
    assert!(c.old_is_current().await);
    assert_eq!(c.listed().await[0].decision, Some(Decision::Restored));

    assert_eq!(judge(&c.pool, &c.old, &c.new).await, 0);
    assert!(c.old_is_current().await);

    // Only that pair is settled: a different new fact can still retire it.
    let other = entity(&c.pool, &c.ns, "Mistral").await;
    let newer = fact(&c.pool, &c.ns, c.loom, other).await;
    assert_eq!(judge(&c.pool, &c.old, &newer).await, 1);
    assert!(!c.old_is_current().await);
}

#[tokio::test]
async fn either_decision_can_be_changed() {
    let c = case().await;
    c.decide(Decision::Kept).await;
    assert!(!c.old_is_current().await);
    assert_eq!(c.listed().await[0].decision, Some(Decision::Kept));

    c.decide(Decision::Restored).await;
    assert!(c.old_is_current().await);

    c.decide(Decision::Kept).await;
    assert!(!c.old_is_current().await);
    let listed = c.listed().await;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].decision, Some(Decision::Kept));
}

#[tokio::test]
async fn a_restore_survives_a_reextract() {
    let c = case().await;
    // Gives the namespace its config row, which re-extract requires.
    insert_episode(
        &c.pool,
        &NewEpisode {
            source: "test".to_string(),
            source_id: None,
            source_event_id: None,
            content: "Loom uses Qwen".to_string(),
            content_hash: Uuid::new_v4().to_string(),
            occurred_at: Utc::now(),
            namespace: c.ns.clone(),
            metadata: None,
            participants: None,
            ingestion_mode: "live_mcp_capture".to_string(),
            parser_version: None,
            parser_source_schema: None,
        },
    )
    .await
    .expect("insert episode");
    c.decide(Decision::Restored).await;
    reextract_namespace(&c.pool, &c.ns)
        .await
        .expect("reextract");

    let old = fact(&c.pool, &c.ns, c.loom, c.gemma).await;
    let new = fact(&c.pool, &c.ns, c.loom, c.qwen).await;
    assert_ne!(old.id, c.old.id);
    assert_eq!(judge(&c.pool, &old, &new).await, 0);
}

#[tokio::test]
async fn a_restore_survives_an_entity_merge() {
    let c = case().await;
    c.decide(Decision::Restored).await;
    let project_loom = entity(&c.pool, &c.ns, "Project Loom").await;
    sqlx::query("SELECT * FROM loom_merge_entities($1, $2)")
        .bind(c.loom)
        .bind(project_loom)
        .execute(&c.pool)
        .await
        .expect("merge");
    assert_eq!(judge(&c.pool, &c.old, &c.new).await, 0);
}

#[tokio::test]
async fn restoring_a_fact_that_was_restated_does_not_duplicate_it() {
    let c = case().await;
    let restated = fact(&c.pool, &c.ns, c.loom, c.gemma).await;
    assert_ne!(restated.id, c.old.id);
    c.decide(Decision::Restored).await;
    assert!(
        !c.old_is_current().await,
        "the restated row is the current one"
    );
    assert_eq!(c.listed().await[0].decision, Some(Decision::Restored));
    assert_eq!(judge(&c.pool, &restated, &c.new).await, 0);
}

#[tokio::test]
async fn wrong_namespace_and_stale_pairs_are_refused() {
    let c = case().await;
    let wrong_ns = decide(&c.pool, "elsewhere", c.old.id, c.new.id, Decision::Restored).await;
    assert!(matches!(wrong_ns, Err(ReviewError::NotFound)));

    let unrelated = fact(&c.pool, &c.ns, c.qwen, c.gemma).await;
    let stale = decide(&c.pool, &c.ns, c.old.id, unrelated.id, Decision::Restored).await;
    assert!(matches!(stale, Err(ReviewError::Stale)));
    assert!(!c.old_is_current().await);
}
