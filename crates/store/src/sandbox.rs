//! `sandbox_manifest` (docs/specs/2026-11-26-v2-sandbox-exec.md S1): operator-registered sandboxes the model may run commands in.
//!
//! The store keeps what it is given. The admin route (`crates/coordinator/src/admin/sandbox_routes.rs`) validates, applies the
//! defaults and normalises `commands` and `limits` before calling `put`.

use serde::{Deserialize, Serialize};
use sqlx::PgPool;

use crate::registry::{run_as_from_db, RunAs};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SandboxManifest {
    pub name: String,
    pub image: String,
    pub description: String,
    /// `{"mode": "allowlist", "allow": [..]}` or `{"mode": "any"}`.
    pub commands: serde_json::Value,
    /// `none`, `broker` or `profile`.
    pub network: String,
    #[serde(default)]
    pub credentials: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_class: Option<String>,
    /// `{timeout_seconds, cpu, memory, output_max_bytes, work_mib}`.
    pub limits: serde_json::Value,
    /// `always`, `never` or `first_use` (`first_use` only with `warm`).
    pub approval: String,
    /// `{idle_seconds, max_seconds}` (docs/specs/2026-11-26-v2-warm-sandboxes.md W1), validated and defaulted by the admin route; `None` = per-call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warm: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_as: Option<RunAs>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxPutOutcome {
    Created,
    Updated,
}

#[derive(sqlx::FromRow)]
struct Row {
    name: String,
    image: String,
    description: String,
    commands: serde_json::Value,
    network: String,
    credentials: Vec<String>,
    runtime_class: Option<String>,
    limits: serde_json::Value,
    approval: String,
    warm: Option<serde_json::Value>,
    run_as: Option<serde_json::Value>,
}

const COLUMNS: &str = "name, image, description, commands, network, credentials, runtime_class, limits, approval, warm, run_as";

fn from_row(r: Row) -> SandboxManifest {
    let run_as = run_as_from_db(&r.name, r.run_as);
    SandboxManifest {
        name: r.name,
        image: r.image,
        description: r.description,
        commands: r.commands,
        network: r.network,
        credentials: r.credentials,
        runtime_class: r.runtime_class,
        limits: r.limits,
        approval: r.approval,
        warm: r.warm,
        run_as,
    }
}

/// Upsert by name. `created_at` is kept on update; `updated_at` moves.
pub async fn put(pool: &PgPool, m: &SandboxManifest) -> anyhow::Result<SandboxPutOutcome> {
    let created: bool = sqlx::query_scalar(
        "INSERT INTO sandbox_manifest
            (name, image, description, commands, network, credentials, runtime_class, limits, approval, warm, run_as)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)
         ON CONFLICT (name) DO UPDATE SET
            image = EXCLUDED.image, description = EXCLUDED.description, commands = EXCLUDED.commands,
            network = EXCLUDED.network, credentials = EXCLUDED.credentials, runtime_class = EXCLUDED.runtime_class,
            limits = EXCLUDED.limits, approval = EXCLUDED.approval, warm = EXCLUDED.warm, run_as = EXCLUDED.run_as, updated_at = now()
         RETURNING (xmax = 0)",
    )
    .bind(&m.name)
    .bind(&m.image)
    .bind(&m.description)
    .bind(&m.commands)
    .bind(&m.network)
    .bind(&m.credentials)
    .bind(&m.runtime_class)
    .bind(&m.limits)
    .bind(&m.approval)
    .bind(&m.warm)
    .bind(m.run_as.as_ref().map(serde_json::to_value).transpose()?)
    .fetch_one(pool)
    .await?;
    Ok(if created { SandboxPutOutcome::Created } else { SandboxPutOutcome::Updated })
}

/// How many sandboxes are registered.
pub async fn count(pool: &PgPool) -> anyhow::Result<usize> {
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM sandbox_manifest").fetch_one(pool).await?;
    Ok(usize::try_from(n)?)
}

pub async fn get(pool: &PgPool, name: &str) -> anyhow::Result<Option<SandboxManifest>> {
    let row: Option<Row> = sqlx::query_as(&format!("SELECT {COLUMNS} FROM sandbox_manifest WHERE name = $1"))
        .bind(name)
        .fetch_optional(pool)
        .await?;
    Ok(row.map(from_row))
}

/// Every sandbox, ordered by name.
pub async fn list(pool: &PgPool) -> anyhow::Result<Vec<SandboxManifest>> {
    let rows: Vec<Row> = sqlx::query_as(&format!("SELECT {COLUMNS} FROM sandbox_manifest ORDER BY name"))
        .fetch_all(pool)
        .await?;
    Ok(rows.into_iter().map(from_row).collect())
}

/// Sandboxes are referenced only by allow-only grant strings (`sandbox:<name>`), never by a foreign key, so a delete is always safe.
pub async fn delete(pool: &PgPool, name: &str) -> anyhow::Result<bool> {
    let res = sqlx::query("DELETE FROM sandbox_manifest WHERE name = $1")
        .bind(name)
        .execute(pool)
        .await?;
    Ok(res.rows_affected() == 1)
}
