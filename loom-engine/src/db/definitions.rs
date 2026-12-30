//! The user's definitions of the things in a namespace (ADR-023).

use sqlx::{FromRow, PgPool};

/// An approved definition, as the fact check uses it.
#[derive(Debug, Clone, FromRow)]
pub struct Definition {
    pub name: String,
    pub entity_type: String,
    pub definition: String,
    pub origin: Option<String>,
    pub aliases: Vec<String>,
}

/// The namespace's approved definitions, by name. Drafts are never returned.
pub async fn approved_definitions(
    pool: &PgPool,
    namespace: &str,
) -> Result<Vec<Definition>, sqlx::Error> {
    sqlx::query_as(
        "SELECT name, entity_type, definition, origin, aliases
         FROM loom_definitions
         WHERE namespace = $1 AND status = 'approved'
         ORDER BY name",
    )
    .bind(namespace)
    .fetch_all(pool)
    .await
}
