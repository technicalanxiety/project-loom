//! Scheduled background jobs via tokio, all cancellable via
//! [`tokio_util::sync::CancellationToken`].
//!
//! Daily and weekly jobs run at clock times in the engine's local timezone
//! (set `TZ`). Every [`SCHEDULE_TICK`] each job compares its most recent
//! slot with its last start in `loom_scheduler_runs`, so a restart neither
//! delays a job by a full interval nor runs it twice: after downtime that
//! spans a slot, the job runs once on the first tick.
//!
//! - **Hot tier snapshot** (daily, [`SNAPSHOT_AT`]) — captures hot entities,
//!   facts, and procedures per namespace and stores a snapshot in
//!   `loom_snapshots`.
//! - **Consolidation** (daily, per namespace at `consolidation_schedule`) —
//!   synthesis and forgetting.
//! - **Tier management** (daily, [`TIER_MANAGEMENT_AT`], after the default
//!   consolidation time) — decays salience, evaluates promotion and demotion
//!   criteria, and archives facts unused for 90 days (ADR-013).
//! - **Entity health check** (weekly, [`HEALTH_CHECK_AT`]) — identifies
//!   potential duplicate entity pairs by embedding similarity and logs them
//!   for dashboard surfacing.
//! - **Embedding backfill** — at startup and every 15 minutes, embeds every
//!   live entity and fact still missing a serving embedding, in every
//!   namespace. Extraction only backfills the namespace it just processed,
//!   so a quiet namespace would otherwise stay partly invisible to
//!   similarity matching and fact lookup.
//! - **Passage building** — at startup and every minute, cuts live episodes
//!   that have no passages into verbatim passages and embeds them (ADR-017).
//!   It runs apart from episode processing, so a new episode is searchable
//!   within a minute whether or not extraction has finished.

use std::time::Duration;

use chrono::{DateTime, Datelike, Days, Local, NaiveDate, NaiveTime, TimeZone, Utc, Weekday};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::config::LlmConfig;
use crate::db::scheduler_runs;
use crate::db::snapshots::{self, NewSnapshot};
use crate::llm::client::LlmClient;
use crate::pipeline::offline::{extract, passages, state};
use crate::worker::consolidator;

// ---------------------------------------------------------------------------
// Error type
// ---------------------------------------------------------------------------

/// Errors that can occur during scheduled task execution.
#[derive(Debug, thiserror::Error)]
pub enum SchedulerError {
    /// An underlying sqlx / PostgreSQL error.
    #[error("database error: {0}")]
    Sqlx(#[from] sqlx::Error),

    /// A snapshot insertion error.
    #[error("snapshot error: {0}")]
    Snapshot(#[from] snapshots::SnapshotError),

    /// An extraction-pipeline error (embedding backfill).
    #[error("pipeline error: {0}")]
    Pipeline(#[from] extract::PipelineError),

    /// A serving-state error (salience decay, archival).
    #[error("serving state error: {0}")]
    State(#[from] state::StateError),
}

// ---------------------------------------------------------------------------
// Schedule intervals
// ---------------------------------------------------------------------------

/// Interval for the embedding backfill job.
const EMBEDDING_BACKFILL_INTERVAL: Duration = Duration::from_secs(15 * 60);

/// Interval for the passage-building job.
const PASSAGE_INTERVAL: Duration = Duration::from_secs(60);

/// How often clock-scheduled jobs check whether they are due.
const SCHEDULE_TICK: Duration = Duration::from_secs(5 * 60);

/// When a clock-scheduled job runs, in the engine's local timezone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Schedule {
    Daily(NaiveTime),
    Weekly(Weekday, NaiveTime),
}

const fn at(hour: u32, min: u32) -> NaiveTime {
    match NaiveTime::from_hms_opt(hour, min, 0) {
        Some(t) => t,
        None => panic!("invalid schedule time"),
    }
}

const SNAPSHOT_AT: Schedule = Schedule::Daily(at(1, 30));
const TIER_MANAGEMENT_AT: Schedule = Schedule::Daily(at(3, 0));
const HEALTH_CHECK_AT: Schedule = Schedule::Weekly(Weekday::Sun, at(4, 0));

/// Used when a namespace's `consolidation_schedule` is not `HH:MM`.
const DEFAULT_CONSOLIDATION_AT: NaiveTime = at(2, 0);

impl Schedule {
    /// The most recent scheduled time at or before `now`.
    fn latest_slot<Tz: TimeZone>(&self, now: &DateTime<Tz>) -> DateTime<Tz> {
        let tz = now.timezone();
        let today = now.date_naive();
        let (day, time) = match *self {
            Schedule::Daily(time) => (today, time),
            Schedule::Weekly(weekday, time) => {
                let back = (7 + today.weekday().num_days_from_monday()
                    - weekday.num_days_from_monday())
                    % 7;
                (today - Days::new(u64::from(back)), time)
            }
        };
        let slot = local_time(&tz, day, time);
        if slot <= *now {
            return slot;
        }
        let period = match self {
            Schedule::Daily(_) => 1,
            Schedule::Weekly(..) => 7,
        };
        local_time(&tz, day - Days::new(period), time)
    }
}

/// `day` at `time` in `tz`. A time that a DST jump skips resolves to the
/// same wall-clock time an hour later.
fn local_time<Tz: TimeZone>(tz: &Tz, day: NaiveDate, time: NaiveTime) -> DateTime<Tz> {
    let naive = day.and_time(time);
    tz.from_local_datetime(&naive)
        .earliest()
        .or_else(|| {
            tz.from_local_datetime(&(naive + chrono::Duration::hours(1)))
                .earliest()
        })
        .expect("a local time exists within an hour of any DST gap")
}

/// Whether a job last started at `last_started` is due for `slot`.
fn is_due(last_started: Option<DateTime<Utc>>, slot: DateTime<Utc>) -> bool {
    last_started.is_none_or(|t| t < slot)
}

/// Parse a `consolidation_schedule` value (`HH:MM`).
fn parse_schedule_time(value: &str) -> Option<NaiveTime> {
    NaiveTime::parse_from_str(value.trim(), "%H:%M").ok()
}

// ---------------------------------------------------------------------------
// Result types for scheduled queries
// ---------------------------------------------------------------------------

/// A namespace row returned from `loom_namespace_config`.
#[derive(Debug, Clone, sqlx::FromRow)]
struct NamespaceRow {
    namespace: String,
    hot_tier_budget: Option<i32>,
}

/// A hot-tier entity summary used when building snapshot JSONB.
#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
struct HotEntity {
    id: Uuid,
    name: String,
    entity_type: String,
}

/// A hot-tier fact summary used when building snapshot JSONB.
#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
struct HotFact {
    id: Uuid,
    subject_id: Uuid,
    predicate: String,
    object_id: Uuid,
}

/// A hot-tier procedure summary used when building snapshot JSONB.
#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
struct HotProcedure {
    id: Uuid,
    pattern: String,
}

/// A potential duplicate entity pair from the health check.
#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct DuplicateEntityPair {
    /// First entity in the pair.
    pub entity_a: Uuid,
    /// Second entity in the pair.
    pub entity_b: Uuid,
    /// Entity name of the first entity.
    pub name_a: String,
    /// Entity name of the second entity.
    pub name_b: String,
    /// Shared entity type.
    pub entity_type: String,
    /// Shared namespace.
    pub namespace: String,
    /// Cosine similarity between the two entity embeddings.
    pub similarity: f64,
}

// ---------------------------------------------------------------------------
// Public API — start_scheduler
// ---------------------------------------------------------------------------

/// Start all scheduled background jobs.
///
/// Spawns six tokio tasks:
/// 1. Daily hot tier snapshot (every 24 hours).
/// 2. Daily tier promotion/demotion check (every 24 hours).
/// 3. Weekly entity health check (every 7 days).
/// 4. Daily consolidation cycle (every 24 hours, checks per-namespace schedules).
/// 5. Embedding backfill (once at startup, then every 15 minutes).
/// 6. Passage building (once at startup, then every minute).
///
/// All tasks are cancellable via the provided [`CancellationToken`].
/// Returns a `Vec` of [`tokio::task::JoinHandle`] for each spawned task.
///
/// # Arguments
///
/// * `pool` — The **offline** database connection pool.
/// * `llm` — The LLM client for synthesis and embeddings.
/// * `llm_config` — Model settings for consolidation synthesis and the
///   embedding backfill.
/// * `cancel_token` — Token to signal graceful shutdown of all jobs.
pub fn start_scheduler(
    pool: PgPool,
    llm: LlmClient,
    llm_config: LlmConfig,
    cancel_token: CancellationToken,
) -> Vec<tokio::task::JoinHandle<()>> {
    tracing::info!("starting scheduled task runner");

    let snapshot_pool = pool.clone();
    let snapshot_token = cancel_token.clone();
    let snapshot_handle = tokio::spawn(async move {
        run_every_tick("daily_snapshot", snapshot_token, move || {
            let p = snapshot_pool.clone();
            async move {
                run_if_due(&p, "daily_snapshot", SNAPSHOT_AT, run_daily_snapshot(&p)).await
            }
        })
        .await;
    });

    let tier_pool = pool.clone();
    let tier_token = cancel_token.clone();
    let tier_handle = tokio::spawn(async move {
        run_every_tick("daily_tier_management", tier_token, move || {
            let p = tier_pool.clone();
            async move {
                run_if_due(
                    &p,
                    "daily_tier_management",
                    TIER_MANAGEMENT_AT,
                    run_tier_management(&p),
                )
                .await
            }
        })
        .await;
    });

    let health_pool = pool.clone();
    let health_token = cancel_token.clone();
    let health_handle = tokio::spawn(async move {
        run_every_tick("weekly_entity_health_check", health_token, move || {
            let p = health_pool.clone();
            async move {
                run_if_due(
                    &p,
                    "weekly_entity_health_check",
                    HEALTH_CHECK_AT,
                    run_entity_health_check(&p),
                )
                .await
            }
        })
        .await;
    });

    let consolidation_pool = pool.clone();
    let consolidation_llm = llm.clone();
    let consolidation_config = llm_config.clone();
    let consolidation_token = cancel_token.clone();
    let consolidation_handle = tokio::spawn(async move {
        run_every_tick("daily_consolidation", consolidation_token, move || {
            let p = consolidation_pool.clone();
            let l = consolidation_llm.clone();
            let c = consolidation_config.clone();
            async move { run_due_consolidations(&p, &l, &c).await }
        })
        .await;
    });

    let passage_pool = pool.clone();
    let passage_llm = llm.clone();
    let passage_config = llm_config.clone();
    let passage_token = cancel_token.clone();
    let passage_handle = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = passage_token.cancelled() => break,
                result = passages::build_pending_passages(&passage_pool, &passage_llm, &passage_config) => {
                    match result {
                        Ok(0) => {}
                        Ok(n) => tracing::info!(task = "passage_build", episodes = n, "passages built"),
                        Err(e) => tracing::error!(task = "passage_build", error = %e, "passage build failed"),
                    }
                }
            }
            tokio::select! {
                _ = passage_token.cancelled() => break,
                _ = tokio::time::sleep(PASSAGE_INTERVAL) => {}
            }
        }
    });

    let backfill_pool = pool.clone();
    let backfill_llm = llm.clone();
    let backfill_token = cancel_token.clone();
    let backfill_handle = tokio::spawn(async move {
        tokio::select! {
            _ = backfill_token.cancelled() => return,
            result = run_embedding_backfill(&backfill_pool, &backfill_llm, &llm_config) => {
                if let Err(e) = result {
                    tracing::error!(task = "embedding_backfill", error = %e, "startup embedding backfill failed");
                }
            }
        }
        run_periodic(
            "embedding_backfill",
            EMBEDDING_BACKFILL_INTERVAL,
            backfill_token,
            move || {
                let p = backfill_pool.clone();
                let l = backfill_llm.clone();
                let c = llm_config.clone();
                async move { run_embedding_backfill(&p, &l, &c).await }
            },
        )
        .await;
    });

    vec![
        snapshot_handle,
        tier_handle,
        health_handle,
        consolidation_handle,
        backfill_handle,
        passage_handle,
    ]
}

// ---------------------------------------------------------------------------
// Embedding backfill
// ---------------------------------------------------------------------------

/// Embed every live entity and fact still missing a serving embedding.
///
/// Works namespace by namespace in batches of [`extract::EMBED_BATCH`]. A
/// short batch means the namespace is drained or the embedder failed (the
/// failure is already logged); either way move on and let the next run
/// pick up the rest.
async fn run_embedding_backfill(
    pool: &PgPool,
    llm: &LlmClient,
    config: &LlmConfig,
) -> Result<(), SchedulerError> {
    let namespaces: Vec<String> = sqlx::query_scalar(
        r#"
        SELECT e.namespace FROM loom_entities e
        JOIN loom_entity_state es ON es.entity_id = e.id
        WHERE e.deleted_at IS NULL AND es.embedding IS NULL
        UNION
        SELECT f.namespace FROM loom_facts f
        JOIN loom_fact_state fs ON fs.fact_id = f.id
        WHERE f.deleted_at IS NULL AND fs.embedding IS NULL
        UNION
        SELECT namespace FROM loom_episodes
        WHERE deleted_at IS NULL AND processing_status = 'completed' AND embedding IS NULL
        "#,
    )
    .fetch_all(pool)
    .await?;

    for namespace in &namespaces {
        let mut entities = 0;
        loop {
            let n = extract::embed_pending_entities(pool, llm, config, namespace).await?;
            entities += n;
            if (n as i64) < extract::EMBED_BATCH {
                break;
            }
        }
        let mut facts = 0;
        loop {
            let n = extract::embed_pending_facts(pool, llm, config, namespace).await?;
            facts += n;
            if (n as i64) < extract::EMBED_BATCH {
                break;
            }
        }
        let mut episodes = 0;
        loop {
            let n = extract::embed_pending_episodes(pool, llm, config, namespace).await?;
            episodes += n;
            if (n as i64) < extract::EMBED_BATCH {
                break;
            }
        }
        tracing::info!(
            namespace,
            entities,
            facts,
            episodes,
            "embedding backfill pass complete"
        );
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Generic periodic runner
// ---------------------------------------------------------------------------

/// Call `task_fn` now and then every [`SCHEDULE_TICK`] until cancelled.
///
/// Cancellation also abandons a call in flight; a job interrupted that way
/// already has its start recorded and runs again at its next slot.
async fn run_every_tick<F, Fut>(name: &str, cancel_token: CancellationToken, task_fn: F)
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Result<(), SchedulerError>>,
{
    tracing::info!(task = name, "scheduled task registered");
    loop {
        tokio::select! {
            _ = cancel_token.cancelled() => break,
            result = task_fn() => {
                if let Err(e) = result {
                    tracing::error!(task = name, error = %e, "scheduled task failed");
                }
            }
        }
        tokio::select! {
            _ = cancel_token.cancelled() => break,
            _ = tokio::time::sleep(SCHEDULE_TICK) => {}
        }
    }
    tracing::info!(task = name, "scheduled task received cancellation, exiting");
}

/// Run `job` if `schedule`'s most recent slot is later than the task's last
/// recorded start. The start is recorded before running, so a failed or
/// interrupted job waits for its next slot instead of retrying every tick.
async fn run_if_due(
    pool: &PgPool,
    task: &str,
    schedule: Schedule,
    job: impl std::future::Future<Output = Result<(), SchedulerError>>,
) -> Result<(), SchedulerError> {
    let slot = schedule.latest_slot(&Local::now()).with_timezone(&Utc);
    if !is_due(scheduler_runs::last_started_at(pool, task).await?, slot) {
        return Ok(());
    }

    tracing::info!(task, %slot, "executing scheduled task");
    scheduler_runs::record_started(pool, task).await?;
    let result = job.await;
    let error = result.as_ref().err().map(ToString::to_string);
    scheduler_runs::record_finished(pool, task, error.as_deref()).await?;
    if result.is_ok() {
        tracing::info!(task, "scheduled task completed successfully");
    }
    result
}

/// Run a task function on a fixed interval until the cancellation token fires.
async fn run_periodic<F, Fut>(
    name: &str,
    interval: Duration,
    cancel_token: CancellationToken,
    task_fn: F,
) where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Result<(), SchedulerError>>,
{
    tracing::info!(
        task = name,
        interval_secs = interval.as_secs(),
        "scheduled task registered"
    );

    loop {
        tokio::select! {
            _ = cancel_token.cancelled() => {
                tracing::info!(task = name, "scheduled task received cancellation, exiting");
                break;
            }
            _ = tokio::time::sleep(interval) => {
                tracing::info!(task = name, "executing scheduled task");
                match task_fn().await {
                    Ok(()) => {
                        tracing::info!(task = name, "scheduled task completed successfully");
                    }
                    Err(e) => {
                        tracing::error!(task = name, error = %e, "scheduled task failed");
                    }
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Daily hot tier snapshot
// ---------------------------------------------------------------------------

/// Capture a snapshot of the hot tier for every namespace.
///
/// For each namespace in `loom_namespace_config`:
/// 1. Query hot-tier entities from `loom_entity_state`.
/// 2. Query hot-tier facts from `loom_fact_state`.
/// 3. Query hot-tier procedures from `loom_procedures`.
/// 4. Compute a rough total token count.
/// 5. Store the snapshot in `loom_snapshots`.
///
/// **Validates: Requirements 29.1, 29.2, 29.3, 29.4, 29.5**
pub async fn run_daily_snapshot(pool: &PgPool) -> Result<(), SchedulerError> {
    let namespaces = list_namespaces(pool).await?;

    if namespaces.is_empty() {
        tracing::debug!("no namespaces configured, skipping snapshot");
        return Ok(());
    }

    for ns in &namespaces {
        let hot_entities = query_hot_entities(pool, &ns.namespace).await?;
        let hot_facts = query_hot_facts(pool, &ns.namespace).await?;
        let hot_procedures = query_hot_procedures(pool, &ns.namespace).await?;

        // Rough token estimate: count of items as a proxy. A real implementation
        // would sum actual token counts from content, but the schema stores an
        // integer total_tokens field for the snapshot.
        let total_tokens = estimate_hot_tier_tokens(&hot_entities, &hot_facts, &hot_procedures);

        let entities_json = serde_json::to_value(&hot_entities).ok();
        let facts_json = serde_json::to_value(&hot_facts).ok();
        let procedures_json = serde_json::to_value(&hot_procedures).ok();

        let new_snapshot = NewSnapshot {
            namespace: ns.namespace.clone(),
            hot_entities: entities_json,
            hot_facts: facts_json,
            hot_procedures: procedures_json,
            total_tokens: Some(total_tokens),
        };

        snapshots::insert_snapshot(pool, &new_snapshot).await?;

        tracing::info!(
            namespace = %ns.namespace,
            hot_entities = hot_entities.len(),
            hot_facts = hot_facts.len(),
            hot_procedures = hot_procedures.len(),
            total_tokens,
            "hot tier snapshot stored"
        );
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Daily tier management
// ---------------------------------------------------------------------------

/// Decay salience, then evaluate promotion, demotion, and archival.
///
/// **Salience decay**: by elapsed time since the last decay, per namespace
/// `salience_daily_decay` (see [`state::decay_salience`]).
///
/// **Promotion criteria** (warm → hot):
/// - Item used in 5+ compilations within the last 14 days.
///
/// **Demotion criteria** (hot → warm):
/// - Hot item not accessed in 30 days.
/// - Fact is superseded (`evidence_status = 'superseded'`).
/// - Hot tier exceeds namespace budget → demote lowest-salience item.
///
/// **Archival** (warm → archived): current fact not selected or restated in
/// `archival_ttl_days` (see [`state::archive_stale_facts`]).
///
/// **Validates: Requirements 24.1, 24.2, 24.3, 24.4, 24.5**
pub async fn run_tier_management(pool: &PgPool) -> Result<(), SchedulerError> {
    // Decay runs first so budget overflow demotes by up-to-date salience.
    let decayed = state::decay_salience(pool).await?;
    tracing::info!(decayed_count = decayed, "salience decayed");

    // --- Promotions --------------------------------------------------------
    let promoted = promote_eligible_items(pool).await?;
    tracing::info!(promoted_count = promoted, "tier promotions applied");

    // --- Demotions: stale hot items (not accessed in 30 days) --------------
    let demoted_stale = demote_stale_hot_items(pool).await?;
    tracing::info!(demoted_stale = demoted_stale, "stale hot items demoted");

    // --- Demotions: superseded facts ---------------------------------------
    let demoted_superseded = demote_superseded_facts(pool).await?;
    tracing::info!(
        demoted_superseded = demoted_superseded,
        "superseded facts demoted"
    );

    // --- Demotions: budget overflow ----------------------------------------
    let demoted_overflow = demote_budget_overflow(pool).await?;
    tracing::info!(
        demoted_overflow = demoted_overflow,
        "budget overflow items demoted"
    );

    // --- Archival: warm facts unused for archival_ttl_days -----------------
    let archived = state::archive_stale_facts(pool).await?;
    tracing::info!(archived_count = archived, "stale warm facts archived");

    Ok(())
}

// ---------------------------------------------------------------------------
// Weekly entity health check
// ---------------------------------------------------------------------------

/// Identify potential duplicate entity pairs by embedding similarity.
///
/// Queries entity pairs in the same namespace and type where cosine
/// similarity exceeds 0.85. Returns the top 50 pairs ranked by
/// similarity descending. Excludes soft-deleted entities.
///
/// Results are logged for dashboard surfacing.
///
/// **Validates: Requirements 24.1, 24.2, 24.3, 24.4, 24.5**
pub async fn run_entity_health_check(pool: &PgPool) -> Result<(), SchedulerError> {
    let pairs = query_duplicate_entity_pairs(pool).await?;

    if pairs.is_empty() {
        tracing::info!("entity health check: no potential duplicates found");
        return Ok(());
    }

    tracing::info!(
        pair_count = pairs.len(),
        "entity health check: potential duplicate pairs found"
    );

    for pair in &pairs {
        tracing::info!(
            entity_a = %pair.entity_a,
            entity_b = %pair.entity_b,
            name_a = %pair.name_a,
            name_b = %pair.name_b,
            entity_type = %pair.entity_type,
            namespace = %pair.namespace,
            similarity = pair.similarity,
            "potential duplicate entity pair"
        );
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Helper queries
// ---------------------------------------------------------------------------

/// List all configured namespaces.
async fn list_namespaces(pool: &PgPool) -> Result<Vec<NamespaceRow>, SchedulerError> {
    let rows = sqlx::query_as::<_, NamespaceRow>(
        "SELECT namespace, hot_tier_budget FROM loom_namespace_config ORDER BY namespace",
    )
    .fetch_all(pool)
    .await?;

    Ok(rows)
}

/// Query hot-tier entities for a namespace.
async fn query_hot_entities(
    pool: &PgPool,
    namespace: &str,
) -> Result<Vec<HotEntity>, SchedulerError> {
    let rows = sqlx::query_as::<_, HotEntity>(
        r#"
        SELECT e.id, e.name, e.entity_type
        FROM loom_entities e
        JOIN loom_entity_state es ON es.entity_id = e.id
        WHERE e.namespace = $1
          AND e.deleted_at IS NULL
          AND es.tier = 'hot'
        ORDER BY es.salience_score DESC
        "#,
    )
    .bind(namespace)
    .fetch_all(pool)
    .await?;

    Ok(rows)
}

/// Query hot-tier facts for a namespace.
async fn query_hot_facts(pool: &PgPool, namespace: &str) -> Result<Vec<HotFact>, SchedulerError> {
    let rows = sqlx::query_as::<_, HotFact>(
        r#"
        SELECT f.id, f.subject_id, f.predicate, f.object_id
        FROM loom_facts f
        JOIN loom_fact_state fs ON fs.fact_id = f.id
        WHERE f.namespace = $1
          AND f.deleted_at IS NULL
          AND f.valid_until IS NULL
          AND fs.tier = 'hot'
        ORDER BY fs.salience_score DESC
        "#,
    )
    .bind(namespace)
    .fetch_all(pool)
    .await?;

    Ok(rows)
}

/// Query hot-tier procedures for a namespace.
async fn query_hot_procedures(
    pool: &PgPool,
    namespace: &str,
) -> Result<Vec<HotProcedure>, SchedulerError> {
    let rows = sqlx::query_as::<_, HotProcedure>(
        r#"
        SELECT id, pattern
        FROM loom_procedures
        WHERE namespace = $1
          AND deleted_at IS NULL
          AND tier = 'hot'
        ORDER BY confidence DESC
        "#,
    )
    .bind(namespace)
    .fetch_all(pool)
    .await?;

    Ok(rows)
}

/// Rough token estimate for the hot tier contents.
///
/// Uses a simple heuristic: each entity ≈ 10 tokens, each fact ≈ 15 tokens,
/// each procedure ≈ 30 tokens. A production system would compute actual
/// token counts from content.
fn estimate_hot_tier_tokens(
    entities: &[HotEntity],
    facts: &[HotFact],
    procedures: &[HotProcedure],
) -> i32 {
    let entity_tokens = entities.len() as i32 * 10;
    let fact_tokens = facts.len() as i32 * 15;
    let procedure_tokens = procedures.len() as i32 * 30;
    entity_tokens + fact_tokens + procedure_tokens
}

/// Promote warm-tier items that have been used in 5+ compilations in the
/// last 14 days.
///
/// Checks both entity and fact serving state tables. Returns the number
/// of items promoted.
async fn promote_eligible_items(pool: &PgPool) -> Result<usize, SchedulerError> {
    // Promote entities: warm → hot where access_count >= 5 and last_accessed
    // within 14 days.
    let entity_promoted = sqlx::query(
        r#"
        UPDATE loom_entity_state
        SET tier = 'hot', updated_at = now()
        WHERE tier = 'warm'
          AND access_count >= 5
          AND last_accessed >= now() - INTERVAL '14 days'
          AND pinned = false
        "#,
    )
    .execute(pool)
    .await?
    .rows_affected();

    // Promote facts: warm → hot where access_count >= 5 and last_accessed
    // within 14 days, and the fact is not superseded.
    let fact_promoted = sqlx::query(
        r#"
        UPDATE loom_fact_state
        SET tier = 'hot', updated_at = now()
        WHERE tier = 'warm'
          AND access_count >= 5
          AND last_accessed >= now() - INTERVAL '14 days'
          AND pinned = false
          AND fact_id NOT IN (
              SELECT id FROM loom_facts
              WHERE evidence_status = 'superseded'
          )
        "#,
    )
    .execute(pool)
    .await?
    .rows_affected();

    let total = (entity_promoted + fact_promoted) as usize;

    if total > 0 {
        tracing::info!(
            entities = entity_promoted,
            facts = fact_promoted,
            "promoted items to hot tier"
        );
    }

    Ok(total)
}

/// Demote hot-tier items that have not been accessed in 30 days.
///
/// Returns the number of items demoted.
async fn demote_stale_hot_items(pool: &PgPool) -> Result<usize, SchedulerError> {
    let entity_demoted = sqlx::query(
        r#"
        UPDATE loom_entity_state
        SET tier = 'warm', updated_at = now()
        WHERE tier = 'hot'
          AND pinned = false
          AND (last_accessed IS NULL OR last_accessed < now() - INTERVAL '30 days')
        "#,
    )
    .execute(pool)
    .await?
    .rows_affected();

    let fact_demoted = sqlx::query(
        r#"
        UPDATE loom_fact_state
        SET tier = 'warm', updated_at = now()
        WHERE tier = 'hot'
          AND pinned = false
          AND (last_accessed IS NULL OR last_accessed < now() - INTERVAL '30 days')
        "#,
    )
    .execute(pool)
    .await?
    .rows_affected();

    Ok((entity_demoted + fact_demoted) as usize)
}

/// Demote superseded facts from hot tier to warm tier.
///
/// Facts with `evidence_status = 'superseded'` should never remain in the
/// hot tier.
///
/// Returns the number of facts demoted.
async fn demote_superseded_facts(pool: &PgPool) -> Result<usize, SchedulerError> {
    let demoted = sqlx::query(
        r#"
        UPDATE loom_fact_state
        SET tier = 'warm', updated_at = now()
        WHERE tier = 'hot'
          AND fact_id IN (
              SELECT id FROM loom_facts
              WHERE evidence_status = 'superseded'
          )
        "#,
    )
    .execute(pool)
    .await?
    .rows_affected();

    Ok(demoted as usize)
}

/// Demote the lowest-salience hot item when a namespace exceeds its budget.
///
/// For each namespace, checks if the estimated hot tier token count exceeds
/// the configured `hot_tier_budget`. If so, demotes the lowest-salience
/// entity or fact until the budget is satisfied.
///
/// Returns the total number of items demoted across all namespaces.
async fn demote_budget_overflow(pool: &PgPool) -> Result<usize, SchedulerError> {
    let namespaces = list_namespaces(pool).await?;
    let mut total_demoted: usize = 0;

    for ns in &namespaces {
        let budget = ns.hot_tier_budget.unwrap_or(500);

        loop {
            let hot_entities = query_hot_entities(pool, &ns.namespace).await?;
            let hot_facts = query_hot_facts(pool, &ns.namespace).await?;
            let hot_procedures = query_hot_procedures(pool, &ns.namespace).await?;
            let current_tokens =
                estimate_hot_tier_tokens(&hot_entities, &hot_facts, &hot_procedures);

            if current_tokens <= budget {
                break;
            }

            // Find the lowest-salience unpinned hot entity.
            let lowest = sqlx::query_as::<_, LowestSalienceItem>(
                r#"
                SELECT entity_id AS item_id, salience_score, 'entity' AS item_kind
                FROM loom_entity_state
                WHERE tier = 'hot' AND pinned = false
                  AND entity_id IN (
                      SELECT id FROM loom_entities
                      WHERE namespace = $1 AND deleted_at IS NULL
                  )
                UNION ALL
                SELECT fact_id AS item_id, salience_score, 'fact' AS item_kind
                FROM loom_fact_state
                WHERE tier = 'hot' AND pinned = false
                  AND fact_id IN (
                      SELECT id FROM loom_facts
                      WHERE namespace = $1 AND deleted_at IS NULL
                  )
                ORDER BY salience_score ASC
                LIMIT 1
                "#,
            )
            .bind(&ns.namespace)
            .fetch_optional(pool)
            .await?;

            match lowest {
                Some(item) => {
                    match item.item_kind.as_str() {
                        "entity" => {
                            sqlx::query(
                                "UPDATE loom_entity_state SET tier = 'warm', updated_at = now() WHERE entity_id = $1",
                            )
                            .bind(item.item_id)
                            .execute(pool)
                            .await?;
                        }
                        "fact" => {
                            sqlx::query(
                                "UPDATE loom_fact_state SET tier = 'warm', updated_at = now() WHERE fact_id = $1",
                            )
                            .bind(item.item_id)
                            .execute(pool)
                            .await?;
                        }
                        _ => break,
                    }
                    total_demoted += 1;
                    tracing::debug!(
                        namespace = %ns.namespace,
                        item_id = %item.item_id,
                        item_kind = %item.item_kind,
                        salience = item.salience_score,
                        "demoted lowest-salience item due to budget overflow"
                    );
                }
                None => break, // No unpinned items to demote.
            }
        }
    }

    Ok(total_demoted)
}

/// Helper row for finding the lowest-salience hot item.
#[derive(Debug, Clone, sqlx::FromRow)]
struct LowestSalienceItem {
    item_id: Uuid,
    salience_score: f64,
    item_kind: String,
}

/// Query entity pairs in the same namespace and type with embedding
/// similarity above 0.85.
///
/// Returns the top 50 pairs ranked by similarity descending. Excludes
/// soft-deleted entities.
async fn query_duplicate_entity_pairs(
    pool: &PgPool,
) -> Result<Vec<DuplicateEntityPair>, SchedulerError> {
    let rows = sqlx::query_as::<_, DuplicateEntityPair>(
        r#"
        SELECT
            e1.id AS entity_a,
            e2.id AS entity_b,
            e1.name AS name_a,
            e2.name AS name_b,
            e1.entity_type,
            e1.namespace,
            1.0 - (es1.embedding <=> es2.embedding) AS similarity
        FROM loom_entities e1
        JOIN loom_entity_state es1 ON es1.entity_id = e1.id
        JOIN loom_entities e2 ON e2.entity_type = e1.entity_type
                              AND e2.namespace = e1.namespace
                              AND e2.id > e1.id
        JOIN loom_entity_state es2 ON es2.entity_id = e2.id
        WHERE e1.deleted_at IS NULL
          AND e2.deleted_at IS NULL
          AND es1.embedding IS NOT NULL
          AND es2.embedding IS NOT NULL
          AND 1.0 - (es1.embedding <=> es2.embedding) > 0.85
        ORDER BY similarity DESC
        LIMIT 50
        "#,
    )
    .fetch_all(pool)
    .await?;

    Ok(rows)
}

// ---------------------------------------------------------------------------
// Consolidation Phase
// ---------------------------------------------------------------------------

/// Run synthesis and pruning for every namespace whose
/// `consolidation_schedule` slot has passed since its last run.
async fn run_due_consolidations(
    pool: &PgPool,
    llm: &LlmClient,
    llm_config: &LlmConfig,
) -> Result<(), SchedulerError> {
    let namespaces = sqlx::query_as::<_, (String, Option<String>)>(
        "SELECT namespace, consolidation_schedule FROM loom_namespace_config ORDER BY namespace",
    )
    .fetch_all(pool)
    .await?;

    for (namespace, schedule) in namespaces {
        let time = schedule
            .as_deref()
            .and_then(parse_schedule_time)
            .unwrap_or_else(|| {
                tracing::warn!(
                    namespace = %namespace,
                    schedule = ?schedule,
                    "consolidation_schedule is not HH:MM; using the default"
                );
                DEFAULT_CONSOLIDATION_AT
            });
        let task = format!("consolidation:{namespace}");
        let job = consolidate_namespace(pool, llm, llm_config, &namespace);
        if let Err(e) = run_if_due(pool, &task, Schedule::Daily(time), job).await {
            tracing::warn!(namespace = %namespace, error = %e, "consolidation run failed");
        }
    }

    Ok(())
}

/// Synthesis then pruning for one namespace. Phase failures are logged and
/// recorded in `loom_consolidation_log`, not returned.
async fn consolidate_namespace(
    pool: &PgPool,
    llm: &LlmClient,
    llm_config: &LlmConfig,
    namespace: &str,
) -> Result<(), SchedulerError> {
    let (min_cluster_opt, procedure_ttl_opt, conflict_ttl_opt, summary_ttl) =
        sqlx::query_as::<_, (Option<i32>, Option<i32>, Option<i32>, i32)>(
            r#"
            SELECT consolidation_min_cluster,
                   pruning_procedure_ttl_days,
                   pruning_conflict_ttl_days,
                   COALESCE(summary_invalidation_ttl_days, 30) as summary_invalidation_ttl_days
            FROM loom_namespace_config
            WHERE namespace = $1
            "#,
        )
        .bind(namespace)
        .fetch_one(pool)
        .await?;

    let min_cluster = min_cluster_opt.unwrap_or(5);
    let procedure_ttl = procedure_ttl_opt.unwrap_or(90);
    let conflict_ttl = conflict_ttl_opt.unwrap_or(60);

    // Run consolidation phase
    match consolidator::run_consolidation_phase(pool, llm, llm_config, namespace, min_cluster).await
    {
        Ok(log) => {
            if let Err(e) = crate::db::consolidation::insert_consolidation_log(pool, &log).await {
                tracing::warn!(namespace = %namespace, error = %e, "failed to log consolidation");
            }
        }
        Err(e) => {
            tracing::warn!(namespace = %namespace, error = %e, "consolidation phase failed");
        }
    }

    // Run pruning phase
    let log =
        consolidator::run_pruning_phase(pool, namespace, procedure_ttl, conflict_ttl, summary_ttl)
            .await;
    if let Err(e) = crate::db::consolidation::insert_consolidation_log(pool, &log).await {
        tracing::warn!(namespace = %namespace, error = %e, "failed to log pruning");
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // -- Error display ------------------------------------------------------

    #[test]
    fn scheduler_error_sqlx_displays_message() {
        let err = SchedulerError::Sqlx(sqlx::Error::RowNotFound);
        assert!(err.to_string().contains("database error"));
    }

    #[test]
    fn scheduler_error_snapshot_displays_message() {
        let err =
            SchedulerError::Snapshot(snapshots::SnapshotError::Sqlx(sqlx::Error::RowNotFound));
        assert!(err.to_string().contains("snapshot error"));
    }

    // -- Token estimation ---------------------------------------------------

    #[test]
    fn estimate_tokens_empty() {
        let tokens = estimate_hot_tier_tokens(&[], &[], &[]);
        assert_eq!(tokens, 0);
    }

    #[test]
    fn estimate_tokens_with_items() {
        let entities = vec![
            HotEntity {
                id: Uuid::new_v4(),
                name: "Foo".to_string(),
                entity_type: "service".to_string(),
            },
            HotEntity {
                id: Uuid::new_v4(),
                name: "Bar".to_string(),
                entity_type: "project".to_string(),
            },
        ];
        let facts = vec![HotFact {
            id: Uuid::new_v4(),
            subject_id: Uuid::new_v4(),
            predicate: "uses".to_string(),
            object_id: Uuid::new_v4(),
        }];
        let procedures = vec![HotProcedure {
            id: Uuid::new_v4(),
            pattern: "check logs first".to_string(),
        }];

        // 2*10 + 1*15 + 1*30 = 65
        assert_eq!(estimate_hot_tier_tokens(&entities, &facts, &procedures), 65);
    }

    // -- DuplicateEntityPair serialization ----------------------------------

    #[test]
    fn duplicate_pair_serializes_to_json() {
        let pair = DuplicateEntityPair {
            entity_a: Uuid::new_v4(),
            entity_b: Uuid::new_v4(),
            name_a: "APIM".to_string(),
            name_b: "Azure API Management".to_string(),
            entity_type: "service".to_string(),
            namespace: "default".to_string(),
            similarity: 0.91,
        };
        let json = serde_json::to_value(&pair).expect("should serialize");
        assert_eq!(json["name_a"], "APIM");
        assert!(json["similarity"].as_f64().unwrap() > 0.9);
    }

    // -- Clock schedule --------------------------------------------------------

    fn utc(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, mo, d, h, mi, 0).unwrap()
    }

    #[test]
    fn daily_slot_is_today_once_the_time_has_passed() {
        let s = Schedule::Daily(at(2, 0));
        assert_eq!(
            s.latest_slot(&utc(2026, 12, 16, 9, 0)),
            utc(2026, 12, 16, 2, 0)
        );
        assert_eq!(
            s.latest_slot(&utc(2026, 12, 16, 2, 0)),
            utc(2026, 12, 16, 2, 0)
        );
    }

    #[test]
    fn daily_slot_is_yesterday_before_the_time() {
        let s = Schedule::Daily(at(2, 0));
        assert_eq!(
            s.latest_slot(&utc(2026, 12, 16, 1, 59)),
            utc(2026, 12, 15, 2, 0)
        );
    }

    #[test]
    fn weekly_slot_finds_the_most_recent_weekday() {
        let s = Schedule::Weekly(Weekday::Sun, at(4, 0));
        // 2026-12-16 is a Wednesday; the previous Sunday is the 13th.
        assert_eq!(
            s.latest_slot(&utc(2026, 12, 16, 9, 0)),
            utc(2026, 12, 13, 4, 0)
        );
        // Sunday before 04:00 belongs to the week before.
        assert_eq!(
            s.latest_slot(&utc(2026, 12, 13, 3, 0)),
            utc(2026, 12, 6, 4, 0)
        );
        assert_eq!(
            s.latest_slot(&utc(2026, 12, 13, 5, 0)),
            utc(2026, 12, 13, 4, 0)
        );
    }

    #[test]
    fn slot_uses_the_wall_clock_of_the_given_timezone() {
        let central = chrono::FixedOffset::west_opt(6 * 3600).unwrap();
        let now = utc(2026, 12, 16, 9, 0).with_timezone(&central); // 03:00 local
        let slot = Schedule::Daily(at(2, 0)).latest_slot(&now);
        assert_eq!(slot.with_timezone(&Utc), utc(2026, 12, 16, 8, 0));
    }

    #[test]
    fn due_when_never_run_or_last_run_predates_slot() {
        let slot = utc(2026, 12, 16, 2, 0);
        assert!(is_due(None, slot));
        assert!(is_due(Some(utc(2026, 12, 15, 2, 0)), slot));
        // A restart after today's run must not run it again.
        assert!(!is_due(Some(utc(2026, 12, 16, 2, 1)), slot));
    }

    #[test]
    fn parses_hh_mm_schedule_times() {
        assert_eq!(parse_schedule_time("02:00"), Some(at(2, 0)));
        assert_eq!(parse_schedule_time(" 23:45 "), Some(at(23, 45)));
        assert_eq!(parse_schedule_time("25:00"), None);
        assert_eq!(parse_schedule_time("nightly"), None);
    }

    // -- CancellationToken stops scheduler ----------------------------------

    #[tokio::test]
    async fn cancellation_stops_scheduler() {
        let cancel_token = CancellationToken::new();
        let pool = dummy_pool();

        let handles = start_scheduler(
            pool,
            dummy_llm_client(),
            dummy_llm_config(),
            cancel_token.clone(),
        );
        assert_eq!(handles.len(), 6, "should spawn 6 scheduled tasks");

        // Cancel immediately.
        cancel_token.cancel();

        for handle in handles {
            let result = tokio::time::timeout(Duration::from_secs(2), handle).await;
            assert!(result.is_ok(), "scheduled task should exit on cancellation");
        }
    }

    // -- run_periodic exits on cancellation ---------------------------------

    #[tokio::test]
    async fn run_periodic_exits_on_cancel() {
        let token = CancellationToken::new();
        let token_clone = token.clone();

        let handle = tokio::spawn(async move {
            run_periodic(
                "test_task",
                Duration::from_secs(3600),
                token_clone,
                || async { Ok(()) },
            )
            .await;
        });

        token.cancel();

        let result = tokio::time::timeout(Duration::from_secs(2), handle).await;
        assert!(result.is_ok(), "run_periodic should exit on cancellation");
    }

    /// Create a dummy pool that will panic if used. Only for testing
    /// cancellation paths where the pool is never actually accessed.
    fn dummy_pool() -> PgPool {
        use sqlx::postgres::PgPoolOptions;
        PgPoolOptions::new()
            .max_connections(1)
            .connect_lazy("postgres://invalid:5432/nonexistent")
            .expect("connect_lazy should not fail")
    }

    /// Create an LlmClient pointed at an unreachable URL. Only for testing
    /// cancellation paths where the client is never actually invoked —
    /// `LlmClient::new` builds a plain reqwest client with no network call,
    /// so this never fails or connects.
    fn dummy_llm_client() -> LlmClient {
        LlmClient::new(&dummy_llm_config()).expect("should build client")
    }

    fn dummy_llm_config() -> LlmConfig {
        crate::config::LlmConfig {
            ollama_url: "http://invalid.invalid:0".to_string(),
            extraction_model: "test-model".to_string(),
            classification_model: "test-model".to_string(),
            embedding_model: "test-model".to_string(),
            azure_openai_url: None,
            azure_openai_key: None,
            extraction_timeout_secs: None,
        }
    }

    // -- Snapshot token estimation ------------------------------------------

    #[test]
    fn estimate_tokens_scales_linearly() {
        let entities: Vec<HotEntity> = (0..10)
            .map(|i| HotEntity {
                id: Uuid::new_v4(),
                name: format!("entity_{i}"),
                entity_type: "service".to_string(),
            })
            .collect();
        let facts: Vec<HotFact> = (0..5)
            .map(|_| HotFact {
                id: Uuid::new_v4(),
                subject_id: Uuid::new_v4(),
                predicate: "uses".to_string(),
                object_id: Uuid::new_v4(),
            })
            .collect();
        let procedures: Vec<HotProcedure> = (0..3)
            .map(|_| HotProcedure {
                id: Uuid::new_v4(),
                pattern: "check logs".to_string(),
            })
            .collect();

        // 10*10 + 5*15 + 3*30 = 100 + 75 + 90 = 265
        let tokens = estimate_hot_tier_tokens(&entities, &facts, &procedures);
        assert_eq!(tokens, 265);
    }

    #[test]
    fn estimate_tokens_entities_only() {
        let entities = vec![HotEntity {
            id: Uuid::new_v4(),
            name: "single".to_string(),
            entity_type: "project".to_string(),
        }];
        assert_eq!(estimate_hot_tier_tokens(&entities, &[], &[]), 10);
    }

    #[test]
    fn estimate_tokens_facts_only() {
        let facts = vec![HotFact {
            id: Uuid::new_v4(),
            subject_id: Uuid::new_v4(),
            predicate: "depends_on".to_string(),
            object_id: Uuid::new_v4(),
        }];
        assert_eq!(estimate_hot_tier_tokens(&[], &facts, &[]), 15);
    }

    #[test]
    fn estimate_tokens_procedures_only() {
        let procedures = vec![HotProcedure {
            id: Uuid::new_v4(),
            pattern: "always run tests".to_string(),
        }];
        assert_eq!(estimate_hot_tier_tokens(&[], &[], &procedures), 30);
    }

    // -- HotEntity / HotFact / HotProcedure serialization -------------------

    #[test]
    fn hot_entity_serializes_all_fields() {
        let entity = HotEntity {
            id: Uuid::new_v4(),
            name: "TestService".to_string(),
            entity_type: "service".to_string(),
        };
        let json = serde_json::to_value(&entity).expect("should serialize");
        assert!(json["id"].is_string());
        assert_eq!(json["name"], "TestService");
        assert_eq!(json["entity_type"], "service");
    }

    #[test]
    fn hot_fact_serializes_all_fields() {
        let fact = HotFact {
            id: Uuid::new_v4(),
            subject_id: Uuid::new_v4(),
            predicate: "uses".to_string(),
            object_id: Uuid::new_v4(),
        };
        let json = serde_json::to_value(&fact).expect("should serialize");
        assert!(json["id"].is_string());
        assert!(json["subject_id"].is_string());
        assert_eq!(json["predicate"], "uses");
        assert!(json["object_id"].is_string());
    }

    #[test]
    fn hot_procedure_serializes_all_fields() {
        let proc = HotProcedure {
            id: Uuid::new_v4(),
            pattern: "check logs first".to_string(),
        };
        let json = serde_json::to_value(&proc).expect("should serialize");
        assert!(json["id"].is_string());
        assert_eq!(json["pattern"], "check logs first");
    }

    // -- Snapshot JSONB structure (Req 29.1) --------------------------------

    #[test]
    fn snapshot_jsonb_structure_is_valid() {
        let entities = vec![HotEntity {
            id: Uuid::new_v4(),
            name: "APIM".to_string(),
            entity_type: "service".to_string(),
        }];
        let facts = vec![HotFact {
            id: Uuid::new_v4(),
            subject_id: Uuid::new_v4(),
            predicate: "deployed_to".to_string(),
            object_id: Uuid::new_v4(),
        }];
        let procedures = vec![HotProcedure {
            id: Uuid::new_v4(),
            pattern: "check APIM logs first".to_string(),
        }];

        let entities_json = serde_json::to_value(&entities).expect("entities serialize");
        let facts_json = serde_json::to_value(&facts).expect("facts serialize");
        let procedures_json = serde_json::to_value(&procedures).expect("procedures serialize");

        // Verify JSON arrays.
        assert!(entities_json.is_array());
        assert!(facts_json.is_array());
        assert!(procedures_json.is_array());

        // Verify array lengths.
        assert_eq!(entities_json.as_array().unwrap().len(), 1);
        assert_eq!(facts_json.as_array().unwrap().len(), 1);
        assert_eq!(procedures_json.as_array().unwrap().len(), 1);

        // Verify total tokens.
        let total_tokens = estimate_hot_tier_tokens(&entities, &facts, &procedures);
        assert_eq!(total_tokens, 10 + 15 + 30); // 55
    }

    // -- Scheduler spawns correct number of tasks ---------------------------

    #[tokio::test]
    async fn scheduler_spawns_five_tasks() {
        let cancel_token = CancellationToken::new();
        let pool = dummy_pool();

        let handles = start_scheduler(
            pool,
            dummy_llm_client(),
            dummy_llm_config(),
            cancel_token.clone(),
        );
        assert_eq!(handles.len(), 6, "scheduler should spawn exactly 6 tasks");

        cancel_token.cancel();
        for handle in handles {
            let result = tokio::time::timeout(Duration::from_secs(2), handle).await;
            assert!(result.is_ok(), "each task should exit on cancellation");
        }
    }

    // -- run_periodic with immediate cancellation ---------------------------

    #[tokio::test]
    async fn run_periodic_never_executes_on_immediate_cancel() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let counter = Arc::new(AtomicUsize::new(0));
        let counter_clone = Arc::clone(&counter);

        let token = CancellationToken::new();
        let token_clone = token.clone();

        // Cancel before starting.
        token.cancel();

        let handle = tokio::spawn(async move {
            run_periodic(
                "test_never_runs",
                Duration::from_millis(10),
                token_clone,
                move || {
                    let c = Arc::clone(&counter_clone);
                    async move {
                        c.fetch_add(1, Ordering::SeqCst);
                        Ok(())
                    }
                },
            )
            .await;
        });

        let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;

        assert_eq!(
            counter.load(Ordering::SeqCst),
            0,
            "task function should never execute when cancelled immediately"
        );
    }

    // -- DuplicateEntityPair round-trip -------------------------------------

    #[test]
    fn duplicate_pair_round_trip_serialization() {
        let pair = DuplicateEntityPair {
            entity_a: Uuid::new_v4(),
            entity_b: Uuid::new_v4(),
            name_a: "APIM".to_string(),
            name_b: "Azure API Management".to_string(),
            entity_type: "service".to_string(),
            namespace: "default".to_string(),
            similarity: 0.91,
        };

        let json_str = serde_json::to_string(&pair).expect("should serialize");
        let deserialized: DuplicateEntityPair =
            serde_json::from_str(&json_str).expect("should deserialize");

        assert_eq!(deserialized.entity_a, pair.entity_a);
        assert_eq!(deserialized.entity_b, pair.entity_b);
        assert_eq!(deserialized.name_a, pair.name_a);
        assert_eq!(deserialized.name_b, pair.name_b);
        assert_eq!(deserialized.entity_type, pair.entity_type);
        assert_eq!(deserialized.namespace, pair.namespace);
        assert!((deserialized.similarity - pair.similarity).abs() < f64::EPSILON);
    }

    // -- SchedulerError variants --------------------------------------------

    #[test]
    fn scheduler_error_from_sqlx() {
        let err: SchedulerError = sqlx::Error::RowNotFound.into();
        assert!(err.to_string().contains("database error"));
    }

    #[test]
    fn scheduler_error_from_snapshot() {
        let snap_err = snapshots::SnapshotError::Sqlx(sqlx::Error::RowNotFound);
        let err: SchedulerError = snap_err.into();
        assert!(err.to_string().contains("snapshot error"));
    }
}
