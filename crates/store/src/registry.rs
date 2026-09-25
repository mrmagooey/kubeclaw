//! Registry writes for tool, capability and channel manifests (spec
//! docs/specs/2026-09-24-v2-registry-manifests.md, R9). `put_*` upserts by
//! name/type (R2); `get_*`/`list_*`/`delete_*` are plain reads/deletes.
//! Sibling to `identity.rs`/`capability.rs`'s pattern: this module only
//! queries and writes rows -- it does not authorize, validate against a
//! JSON Schema, or log a change. Those are the admin routes' job
//! (crates/coordinator/src/admin/).
//!
//! The turn loop's own per-turn reads (`turn/tools.rs`,
//! `kubeclaw_store::capability::load_all_capability_manifests`,
//! `turn/hooks.rs`) are UNCHANGED by this module and keep reading these
//! same tables directly -- R6 (no cache) means a `put_*` here is visible
//! on the very next turn with no restart.
//!
//! `serde_json::Value` is bound/fetched directly for the `jsonb` columns
//! (not cast to `::text`), the same pattern `conversation.rs` already uses
//! in this crate -- unlike the coordinator crate, this crate's `sqlx`
//! dependency already carries the "json" feature.

use serde::{Deserialize, Serialize};
use sqlx::PgPool;

fn default_json_object() -> serde_json::Value {
    serde_json::json!({})
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolManifest {
    pub name: String,
    pub image: String,
    pub description: String,
    pub args_json_schema: serde_json::Value,
    #[serde(default)]
    pub credentials: Vec<String>,
    #[serde(default = "default_json_object")]
    pub resources: serde_json::Value,
    pub timeout_seconds: i32,
    pub needs_workspace: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CapabilityManifest {
    pub name: String,
    pub image: String,
    pub endpoint: String,
    #[serde(default)]
    pub credentials: Vec<String>,
    #[serde(default)]
    pub hooks: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ChannelManifest {
    #[serde(rename = "type")]
    pub type_: String,
    pub image: String,
    pub credential_mode: String,
    pub verification: String,
    #[serde(default = "default_json_object")]
    pub features: serde_json::Value,
}

/// The outcome of a `put_*` upsert: whether the row was freshly created, or
/// an existing one was replaced -- and if replaced, the credential set it
/// had BEFORE this write (R2: an update logs old and new credential sets
/// whenever they differ; this module supplies the "old" half, which is
/// otherwise unrecoverable once the row is overwritten).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PutOutcome {
    Created,
    Updated { old_credentials: Vec<String> },
}

/// A `delete_channel` was refused because a `channel_instance` row still
/// references this type via its FK (R7). The row was NOT deleted.
#[derive(Debug)]
pub struct InUse(pub String);

impl std::fmt::Display for InUse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?} is still referenced by a channel_instance", self.0)
    }
}

impl std::error::Error for InUse {}

// ---------- tool_manifest ----------

pub async fn put_tool(pool: &PgPool, m: &ToolManifest) -> anyhow::Result<PutOutcome> {
    let mut tx = pool.begin().await?;
    let existing: Option<Vec<String>> =
        sqlx::query_scalar("SELECT credentials FROM tool_manifest WHERE name = $1")
            .bind(&m.name)
            .fetch_optional(&mut *tx)
            .await?;
    sqlx::query(
        "INSERT INTO tool_manifest
            (name, image, description, args_json_schema, credentials, resources, timeout_seconds, needs_workspace)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
         ON CONFLICT (name) DO UPDATE SET
            image = EXCLUDED.image, description = EXCLUDED.description,
            args_json_schema = EXCLUDED.args_json_schema, credentials = EXCLUDED.credentials,
            resources = EXCLUDED.resources, timeout_seconds = EXCLUDED.timeout_seconds,
            needs_workspace = EXCLUDED.needs_workspace",
    )
    .bind(&m.name)
    .bind(&m.image)
    .bind(&m.description)
    .bind(&m.args_json_schema)
    .bind(&m.credentials)
    .bind(&m.resources)
    .bind(m.timeout_seconds)
    .bind(m.needs_workspace)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(match existing {
        Some(old_credentials) => PutOutcome::Updated { old_credentials },
        None => PutOutcome::Created,
    })
}

type ToolRow = (
    String,
    String,
    String,
    serde_json::Value,
    Vec<String>,
    serde_json::Value,
    i32,
    bool,
);

fn tool_from_row(row: ToolRow) -> ToolManifest {
    let (
        name,
        image,
        description,
        args_json_schema,
        credentials,
        resources,
        timeout_seconds,
        needs_workspace,
    ) = row;
    ToolManifest {
        name,
        image,
        description,
        args_json_schema,
        credentials,
        resources,
        timeout_seconds,
        needs_workspace,
    }
}

const TOOL_COLUMNS: &str =
    "name, image, description, args_json_schema, credentials, resources, timeout_seconds, needs_workspace";

pub async fn get_tool(pool: &PgPool, name: &str) -> anyhow::Result<Option<ToolManifest>> {
    let row: Option<ToolRow> = sqlx::query_as(&format!(
        "SELECT {TOOL_COLUMNS} FROM tool_manifest WHERE name = $1"
    ))
    .bind(name)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(tool_from_row))
}

pub async fn list_tools(pool: &PgPool) -> anyhow::Result<Vec<ToolManifest>> {
    let rows: Vec<ToolRow> = sqlx::query_as(&format!(
        "SELECT {TOOL_COLUMNS} FROM tool_manifest ORDER BY name"
    ))
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(tool_from_row).collect())
}

/// Tools are referenced only by allow-only grant strings (`tool:<name>`),
/// never by a foreign key (R7) -- a dangling grant grants nothing, so this
/// delete is always safe and never returns `InUse`.
pub async fn delete_tool(pool: &PgPool, name: &str) -> anyhow::Result<bool> {
    let res = sqlx::query("DELETE FROM tool_manifest WHERE name = $1")
        .bind(name)
        .execute(pool)
        .await?;
    Ok(res.rows_affected() == 1)
}

// ---------- capability_manifest ----------

pub async fn put_capability(pool: &PgPool, m: &CapabilityManifest) -> anyhow::Result<PutOutcome> {
    let mut tx = pool.begin().await?;
    let existing: Option<Vec<String>> =
        sqlx::query_scalar("SELECT credentials FROM capability_manifest WHERE name = $1")
            .bind(&m.name)
            .fetch_optional(&mut *tx)
            .await?;
    sqlx::query(
        "INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks)
         VALUES ($1, $2, $3, $4, $5)
         ON CONFLICT (name) DO UPDATE SET
            image = EXCLUDED.image, endpoint = EXCLUDED.endpoint,
            credentials = EXCLUDED.credentials, hooks = EXCLUDED.hooks",
    )
    .bind(&m.name)
    .bind(&m.image)
    .bind(&m.endpoint)
    .bind(&m.credentials)
    .bind(&m.hooks)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(match existing {
        Some(old_credentials) => PutOutcome::Updated { old_credentials },
        None => PutOutcome::Created,
    })
}

type CapabilityRow = (String, String, String, Vec<String>, Vec<String>);

fn capability_from_row(row: CapabilityRow) -> CapabilityManifest {
    let (name, image, endpoint, credentials, hooks) = row;
    CapabilityManifest {
        name,
        image,
        endpoint,
        credentials,
        hooks,
    }
}

const CAPABILITY_COLUMNS: &str = "name, image, endpoint, credentials, hooks";

pub async fn get_capability(
    pool: &PgPool,
    name: &str,
) -> anyhow::Result<Option<CapabilityManifest>> {
    let row: Option<CapabilityRow> = sqlx::query_as(&format!(
        "SELECT {CAPABILITY_COLUMNS} FROM capability_manifest WHERE name = $1"
    ))
    .bind(name)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(capability_from_row))
}

pub async fn list_capabilities(pool: &PgPool) -> anyhow::Result<Vec<CapabilityManifest>> {
    let rows: Vec<CapabilityRow> = sqlx::query_as(&format!(
        "SELECT {CAPABILITY_COLUMNS} FROM capability_manifest ORDER BY name"
    ))
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(capability_from_row).collect())
}

/// Same R7 reasoning as `delete_tool`: capabilities are referenced only by
/// allow-only `capability:<name>` grant strings, never by a foreign key.
pub async fn delete_capability(pool: &PgPool, name: &str) -> anyhow::Result<bool> {
    let res = sqlx::query("DELETE FROM capability_manifest WHERE name = $1")
        .bind(name)
        .execute(pool)
        .await?;
    Ok(res.rows_affected() == 1)
}

// ---------- channel_manifest ----------

pub async fn put_channel(pool: &PgPool, m: &ChannelManifest) -> anyhow::Result<PutOutcome> {
    let mut tx = pool.begin().await?;
    // channel_manifest carries no `credentials` column (0003_registry.sql) --
    // `old_credentials` is always empty here, kept only so the return type
    // matches put_tool/put_capability for a uniform admin-route call site.
    let existed: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM channel_manifest WHERE type = $1)")
            .bind(&m.type_)
            .fetch_one(&mut *tx)
            .await?;
    sqlx::query(
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features)
         VALUES ($1, $2, $3, $4, $5)
         ON CONFLICT (type) DO UPDATE SET
            image = EXCLUDED.image, credential_mode = EXCLUDED.credential_mode,
            verification = EXCLUDED.verification, features = EXCLUDED.features",
    )
    .bind(&m.type_)
    .bind(&m.image)
    .bind(&m.credential_mode)
    .bind(&m.verification)
    .bind(&m.features)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(if existed {
        PutOutcome::Updated {
            old_credentials: Vec::new(),
        }
    } else {
        PutOutcome::Created
    })
}

type ChannelRow = (String, String, String, String, serde_json::Value);

fn channel_from_row(row: ChannelRow) -> ChannelManifest {
    let (type_, image, credential_mode, verification, features) = row;
    ChannelManifest {
        type_,
        image,
        credential_mode,
        verification,
        features,
    }
}

const CHANNEL_COLUMNS: &str = "type, image, credential_mode, verification, features";

pub async fn get_channel(pool: &PgPool, type_: &str) -> anyhow::Result<Option<ChannelManifest>> {
    let row: Option<ChannelRow> = sqlx::query_as(&format!(
        "SELECT {CHANNEL_COLUMNS} FROM channel_manifest WHERE type = $1"
    ))
    .bind(type_)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(channel_from_row))
}

pub async fn list_channels(pool: &PgPool) -> anyhow::Result<Vec<ChannelManifest>> {
    let rows: Vec<ChannelRow> = sqlx::query_as(&format!(
        "SELECT {CHANNEL_COLUMNS} FROM channel_manifest ORDER BY type"
    ))
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(channel_from_row).collect())
}

/// R7: `channel_instance.type` is a foreign key to `channel_manifest.type`
/// with no cascade (0003_registry.sql). A still-referenced channel manifest
/// must not be deletable -- the FK violation (SQLSTATE 23503) is caught and
/// mapped to `InUse`, and the row survives (the failed statement's effects
/// are simply never applied; no explicit rollback needed for a single
/// auto-committed statement).
pub async fn delete_channel(pool: &PgPool, type_: &str) -> anyhow::Result<bool> {
    let result = sqlx::query("DELETE FROM channel_manifest WHERE type = $1")
        .bind(type_)
        .execute(pool)
        .await;
    match result {
        Ok(res) => Ok(res.rows_affected() == 1),
        Err(sqlx::Error::Database(db_err)) if db_err.code().as_deref() == Some("23503") => {
            Err(InUse(type_.to_string()).into())
        }
        Err(e) => Err(e.into()),
    }
}
