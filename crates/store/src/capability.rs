//! Loads `capability_manifest` rows (`crates/store/migrations/0003_registry.sql`)
//! for the turn loop's visible-tool-list step. Sibling to how `jobs.rs`
//! (coordinator crate) loads `tool_manifest` -- this module only queries
//! and maps the row; it does not decide visibility or authorization.

/// Mirrors the `capability_manifest` row. `image` and `credentials` exist
/// on the table (a capability runs as a long-running workload with its own
/// credential grant, spec §6) but the turn loop's visible-tool-list step
/// only needs `name`, `endpoint` and `hooks` -- `hooks` names the
/// `kubeclaw/`-prefixed tools a capability offers that must be hidden from
/// the model (Task 5 consumes them, this task only filters them out).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapabilityRow {
    pub name: String,
    pub endpoint: String,
    pub hooks: Vec<String>,
    pub uses: crate::registry::Uses,
}

pub async fn load_all_capability_manifests(
    pool: &sqlx::PgPool,
) -> anyhow::Result<Vec<CapabilityRow>> {
    let rows: Vec<(String, String, Vec<String>, serde_json::Value)> =
        sqlx::query_as("SELECT name, endpoint, hooks, uses FROM capability_manifest")
            .fetch_all(pool)
            .await?;

    Ok(rows
        .into_iter()
        .map(|(name, endpoint, hooks, uses)| CapabilityRow {
            name,
            endpoint,
            hooks,
            // a malformed JSONB can only mean "declares nothing" (fail closed)
            uses: serde_json::from_value(uses).unwrap_or_default(),
        })
        .collect())
}
