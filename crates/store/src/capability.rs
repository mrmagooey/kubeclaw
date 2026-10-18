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
    /// Operator `per_user` service template names this capability spends per user (forgejo #118); the names reaching
    /// the `ToolSource::Capability` arm.
    pub user_credentials: Vec<String>,
    pub uses: crate::registry::Uses,
    pub identity_claims: Option<crate::registry::IdentityClaimsDecl>,
}

/// (name, endpoint, hooks, user_credentials, uses, identity_claims)
type CapabilitySqlRow = (
    String,
    String,
    Vec<String>,
    Vec<String>,
    serde_json::Value,
    Option<serde_json::Value>,
);

fn into_row(
    (name, endpoint, hooks, user_credentials, uses, identity_claims): CapabilitySqlRow,
) -> CapabilityRow {
    let uses = crate::registry::uses_from_db("capability", &name, uses);
    let identity_claims =
        crate::registry::identity_claims_from_db("capability", &name, identity_claims);
    CapabilityRow {
        name,
        endpoint,
        hooks,
        user_credentials,
        uses,
        identity_claims,
    }
}

pub async fn load_all_capability_manifests(
    pool: &sqlx::PgPool,
) -> anyhow::Result<Vec<CapabilityRow>> {
    let rows: Vec<CapabilitySqlRow> = sqlx::query_as(
        "SELECT name, endpoint, hooks, user_credentials, uses, identity_claims FROM capability_manifest",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(into_row).collect())
}

/// One capability by name; `None` when it is not registered (the lifecycle worker gives up on such a row).
pub async fn load_capability_manifest(
    pool: &sqlx::PgPool,
    name: &str,
) -> anyhow::Result<Option<CapabilityRow>> {
    let row: Option<CapabilitySqlRow> = sqlx::query_as(
        "SELECT name, endpoint, hooks, user_credentials, uses, identity_claims FROM capability_manifest WHERE name = $1",
    )
    .bind(name)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(into_row))
}
