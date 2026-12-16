//! Run records for scheduled jobs (`loom_scheduler_runs`).

use chrono::{DateTime, Utc};
use sqlx::PgPool;

/// When `task` last started, or `None` if it never has.
pub async fn last_started_at(
    pool: &PgPool,
    task: &str,
) -> Result<Option<DateTime<Utc>>, sqlx::Error> {
    sqlx::query_scalar("SELECT last_started_at FROM loom_scheduler_runs WHERE task = $1")
        .bind(task)
        .fetch_optional(pool)
        .await
}

/// Record that `task` is starting now, clearing the previous outcome.
pub async fn record_started(pool: &PgPool, task: &str) -> Result<(), sqlx::Error> {
    sqlx::query(
        r#"
        INSERT INTO loom_scheduler_runs (task, last_started_at)
        VALUES ($1, now())
        ON CONFLICT (task) DO UPDATE
        SET last_started_at = now(), last_finished_at = NULL, last_error = NULL
        "#,
    )
    .bind(task)
    .execute(pool)
    .await?;
    Ok(())
}

/// Record that `task` finished, with its error message if it failed.
pub async fn record_finished(
    pool: &PgPool,
    task: &str,
    error: Option<&str>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE loom_scheduler_runs SET last_finished_at = now(), last_error = $2 WHERE task = $1",
    )
    .bind(task)
    .bind(error)
    .execute(pool)
    .await?;
    Ok(())
}
