//! Subagent profiles (docs/specs/2026-11-21-v2-subagents.md section 4.2): named, admin-managed presets a model can run
//! as a subagent. The table's CHECKs are the last line of defence; the admin route validates first for good messages.
//! At most [`MAX_PROFILES`] rows exist (Q21).

use chrono::{DateTime, Utc};
use sqlx::PgPool;

/// The most profiles that may exist (Q21).
pub const MAX_PROFILES: usize = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentMode {
    Foreground,
    Background,
    Both,
}

impl AgentMode {
    /// Every variant (a unit test ties it to an exhaustive `match`, so a new variant cannot be forgotten).
    pub const ALL: &'static [Self] = &[Self::Foreground, Self::Background, Self::Both];

    pub fn as_str(self) -> &'static str {
        match self {
            AgentMode::Foreground => "foreground",
            AgentMode::Background => "background",
            AgentMode::Both => "both",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "foreground" => AgentMode::Foreground,
            "background" => AgentMode::Background,
            "both" => AgentMode::Both,
            _ => return None,
        })
    }
    pub fn allows_foreground(self) -> bool {
        matches!(self, AgentMode::Foreground | AgentMode::Both)
    }
    pub fn allows_background(self) -> bool {
        matches!(self, AgentMode::Background | AgentMode::Both)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentProfile {
    pub name: String,
    pub description: String,
    pub system_prompt: String,
    /// `None` = the coordinator model.
    pub model: Option<String>,
    /// Exact visible tool names, `"*"`, or `"<cap>__*"`.
    pub tools: Vec<String>,
    pub max_iterations: i32,
    /// `None` = the coordinator's configured output-token limit.
    pub max_output_tokens: Option<i32>,
    pub timeout_seconds: i32,
    pub default_deadline_seconds: i32,
    pub modes: AgentMode,
    /// Model thinking budget of the profile's runs: `None` = inherit the deployment budget
    /// (`KUBECLAW_THINKING_BUDGET_TOKENS`), `Some(0)` = off, `Some(n)` = this budget (n >= 1024).
    pub thinking_budget_tokens: Option<i32>,
    /// Set by the database on every `put`; ignored on input.
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PutOutcome {
    Created,
    Updated,
    /// Creating this profile would exceed [`MAX_PROFILES`]; nothing was written.
    LimitReached,
}

type Row = (
    String,
    String,
    String,
    Option<String>,
    serde_json::Value,
    i32,
    Option<i32>,
    i32,
    i32,
    String,
    DateTime<Utc>,
    Option<i32>,
);

const COLUMNS: &str = "name, description, system_prompt, model, tools, max_iterations, max_output_tokens, \
     timeout_seconds, default_deadline_seconds, modes, updated_at, thinking_budget_tokens";

fn from_row(r: Row) -> anyhow::Result<AgentProfile> {
    let tools: Vec<String> = serde_json::from_value(r.4)?;
    let modes = AgentMode::parse(&r.9).ok_or_else(|| anyhow::anyhow!("unknown agent mode {:?}", r.9))?;
    Ok(AgentProfile {
        name: r.0,
        description: r.1,
        system_prompt: r.2,
        model: r.3,
        tools,
        max_iterations: r.5,
        max_output_tokens: r.6,
        timeout_seconds: r.7,
        default_deadline_seconds: r.8,
        modes,
        thinking_budget_tokens: r.11,
        updated_at: r.10,
    })
}

/// Creates or replaces the profile `p.name`. A CHECK violation (out-of-range value, bad name) is an `Err`; creating
/// a 21st profile is `Ok(LimitReached)` and writes nothing.
pub async fn put(pool: &PgPool, p: &AgentProfile) -> anyhow::Result<PutOutcome> {
    let mut tx = pool.begin().await?;
    // Serialises writers so the count check below cannot race another create.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('agent_profile', 0))")
        .execute(&mut *tx)
        .await?;
    let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM agent_profile WHERE name = $1)")
        .bind(&p.name)
        .fetch_one(&mut *tx)
        .await?;
    if !exists {
        let n: i64 = sqlx::query_scalar("SELECT count(*) FROM agent_profile").fetch_one(&mut *tx).await?;
        if n as usize >= MAX_PROFILES {
            return Ok(PutOutcome::LimitReached);
        }
    }
    sqlx::query(
        "INSERT INTO agent_profile (name, description, system_prompt, model, tools, max_iterations, max_output_tokens, \
            timeout_seconds, default_deadline_seconds, modes, thinking_budget_tokens, updated_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, now()) \
         ON CONFLICT (name) DO UPDATE SET description = EXCLUDED.description, system_prompt = EXCLUDED.system_prompt, \
            model = EXCLUDED.model, tools = EXCLUDED.tools, max_iterations = EXCLUDED.max_iterations, \
            max_output_tokens = EXCLUDED.max_output_tokens, timeout_seconds = EXCLUDED.timeout_seconds, \
            default_deadline_seconds = EXCLUDED.default_deadline_seconds, modes = EXCLUDED.modes, \
            thinking_budget_tokens = EXCLUDED.thinking_budget_tokens, updated_at = now()",
    )
    .bind(&p.name)
    .bind(&p.description)
    .bind(&p.system_prompt)
    .bind(&p.model)
    .bind(serde_json::to_value(&p.tools)?)
    .bind(p.max_iterations)
    .bind(p.max_output_tokens)
    .bind(p.timeout_seconds)
    .bind(p.default_deadline_seconds)
    .bind(p.modes.as_str())
    .bind(p.thinking_budget_tokens)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(if exists { PutOutcome::Updated } else { PutOutcome::Created })
}

pub async fn get(pool: &PgPool, name: &str) -> anyhow::Result<Option<AgentProfile>> {
    let row: Option<Row> = sqlx::query_as(&format!("SELECT {COLUMNS} FROM agent_profile WHERE name = $1"))
        .bind(name)
        .fetch_optional(pool)
        .await?;
    Ok(row.and_then(readable))
}

/// A stored row that cannot be read back (a `tools` element that is not a string, an unknown mode: only direct SQL can write one)
/// is logged by name and treated as absent, so one bad row cannot fail every turn that lists profiles; the caller sees it as
/// "no such profile".
fn readable(r: Row) -> Option<AgentProfile> {
    let name = r.0.clone();
    match from_row(r) {
        Ok(p) => Some(p),
        Err(e) => {
            tracing::warn!(profile = %name, error = %e, "stored agent_profile row is malformed; skipped");
            None
        }
    }
}

/// Every readable profile, name order (a malformed row is skipped with a warning, see [`readable`]).
pub async fn list(pool: &PgPool) -> anyhow::Result<Vec<AgentProfile>> {
    let rows: Vec<Row> = sqlx::query_as(&format!("SELECT {COLUMNS} FROM agent_profile ORDER BY name"))
        .fetch_all(pool)
        .await?;
    Ok(rows.into_iter().filter_map(readable).collect())
}

/// `true` iff a profile was removed. Runs keep their own snapshot, so deleting never affects them.
pub async fn delete(pool: &PgPool, name: &str) -> anyhow::Result<bool> {
    Ok(sqlx::query("DELETE FROM agent_profile WHERE name = $1")
        .bind(name)
        .execute(pool)
        .await?
        .rows_affected()
        > 0)
}

#[cfg(test)]
mod all_lists_agentmode {
    use super::*;

    /// Exhaustive on purpose: a new variant stops this compiling until `AgentMode::ALL` (and so the OpenAPI enum) is updated.
    fn index(v: AgentMode) -> usize {
        match v {
            AgentMode::Foreground => 0,
            AgentMode::Background => 1,
            AgentMode::Both => 2,
        }
    }

    #[test]
    fn all_lists_every_variant_once_in_order() {
        let indexes: Vec<usize> = AgentMode::ALL.iter().map(|v| index(*v)).collect();
        assert_eq!(indexes, (0..3).collect::<Vec<_>>());
    }
}
