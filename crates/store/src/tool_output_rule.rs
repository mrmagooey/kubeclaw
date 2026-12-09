//! Tool output rules (docs/specs/2026-11-29-v2-tool-output-rules.md 6): the stored rows the output filter compiles into its
//! snapshot. Validation lives in the coordinator; the CHECKs of migration 0088 are the second line for direct edits. Per-rule hit
//! counts are in-process only and are not stored here.

use chrono::{DateTime, Utc};
use sqlx::PgPool;

/// The most rules the table may hold (disabled ones included).
pub const MAX_RULES: i64 = 100;

/// Fixed key of the transaction-scoped advisory lock that serializes `put` (the limit check is a count, so writers must queue).
const PUT_LOCK_KEY: i64 = 0x6b63_746f_7275_6c65;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Matcher {
    /// `literal` or `regex`.
    pub kind: String,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewRule {
    pub name: String,
    pub matcher: Matcher,
    /// `redact` or `withhold`.
    pub action: String,
    /// Sorted and de-duplicated by the caller.
    pub tools: Vec<String>,
    pub label: Option<String>,
    /// `keep` or `drop`.
    pub rich: String,
    pub enabled: bool,
    /// Also applies to nested results (a forwarded `/mcp` result at the workload gateway).
    pub apply_to_nested: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolOutputRule {
    pub name: String,
    pub matcher: Matcher,
    pub action: String,
    pub tools: Vec<String>,
    pub label: Option<String>,
    pub rich: String,
    pub enabled: bool,
    pub apply_to_nested: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PutResult {
    Created(ToolOutputRule),
    /// `changed` names the [`NewRule`] fields whose stored value differs from before (`matcher`, `action`, `tools`, `label`,
    /// `rich`, `enabled`, `apply_to_nested`).
    Updated { rule: ToolOutputRule, changed: Vec<&'static str> },
    /// The table already holds [`MAX_RULES`] rules and `name` is not one of them.
    TooMany,
}

#[derive(sqlx::FromRow)]
struct Raw {
    name: String,
    matcher_kind: String,
    matcher_value: String,
    action: String,
    /// A direct INSERT can put a NULL element past the CHECK; it reads back as the empty string (an invalid tool name the
    /// coordinator's snapshot build treats as an invalid stored rule) instead of failing the whole list.
    tools: Vec<Option<String>>,
    label: Option<String>,
    rich: String,
    enabled: bool,
    apply_to_nested: bool,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

impl From<Raw> for ToolOutputRule {
    fn from(r: Raw) -> Self {
        ToolOutputRule {
            name: r.name,
            matcher: Matcher { kind: r.matcher_kind, value: r.matcher_value },
            action: r.action,
            tools: r.tools.into_iter().map(Option::unwrap_or_default).collect(),
            label: r.label,
            rich: r.rich,
            enabled: r.enabled,
            apply_to_nested: r.apply_to_nested,
            created_at: r.created_at,
            updated_at: r.updated_at,
        }
    }
}

const COLS: &str = "name, matcher_kind, matcher_value, action, tools, label, rich, enabled, apply_to_nested, created_at, updated_at";

/// Every rule, in name order.
pub async fn list(pool: &PgPool) -> anyhow::Result<Vec<ToolOutputRule>> {
    let raw: Vec<Raw> = sqlx::query_as(&format!("SELECT {COLS} FROM tool_output_rule ORDER BY name"))
        .fetch_all(pool)
        .await?;
    Ok(raw.into_iter().map(ToolOutputRule::from).collect())
}

pub async fn get(pool: &PgPool, name: &str) -> anyhow::Result<Option<ToolOutputRule>> {
    let raw: Option<Raw> = sqlx::query_as(&format!("SELECT {COLS} FROM tool_output_rule WHERE name = $1"))
        .bind(name)
        .fetch_optional(pool)
        .await?;
    Ok(raw.map(ToolOutputRule::from))
}

/// Creates or replaces the rule `rule.name`. One transaction: take the advisory lock, read the previous row, enforce the
/// 100-rule limit for a new name (disabled rules count), upsert with `updated_at = now()`.
pub async fn put(pool: &PgPool, rule: &NewRule) -> anyhow::Result<PutResult> {
    match put_checked(pool, rule, |_| Ok::<(), std::convert::Infallible>(())).await? {
        Ok(r) => Ok(r),
        Err(never) => match never {},
    }
}

/// Like [`put`], but `check` sees the whole candidate set (every stored rule with `rule` applied in place of its previous row) inside
/// the same locked transaction, so two concurrent writers cannot each pass a check that fails for both together. An `Err` from `check`
/// rolls back and is returned as the inner `Err`; the 100-rule limit is answered first.
pub async fn put_checked<E>(
    pool: &PgPool,
    rule: &NewRule,
    check: impl FnOnce(&[ToolOutputRule]) -> Result<(), E>,
) -> anyhow::Result<Result<PutResult, E>> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock($1)").bind(PUT_LOCK_KEY).execute(&mut *tx).await?;
    let previous: Option<Raw> =
        sqlx::query_as(&format!("SELECT {COLS} FROM tool_output_rule WHERE name = $1"))
            .bind(&rule.name)
            .fetch_optional(&mut *tx)
            .await?;
    if previous.is_none() {
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM tool_output_rule").fetch_one(&mut *tx).await?;
        if count >= MAX_RULES {
            return Ok(Ok(PutResult::TooMany));
        }
    }
    let rows: Vec<Raw> = sqlx::query_as(&format!("SELECT {COLS} FROM tool_output_rule ORDER BY name")).fetch_all(&mut *tx).await?;
    let now = Utc::now();
    let mut candidate: Vec<ToolOutputRule> =
        rows.into_iter().map(ToolOutputRule::from).filter(|r| r.name != rule.name).collect();
    candidate.push(ToolOutputRule {
        name: rule.name.clone(),
        matcher: rule.matcher.clone(),
        action: rule.action.clone(),
        tools: rule.tools.clone(),
        label: rule.label.clone(),
        rich: rule.rich.clone(),
        enabled: rule.enabled,
        apply_to_nested: rule.apply_to_nested,
        created_at: now,
        updated_at: now,
    });
    if let Err(e) = check(&candidate) {
        return Ok(Err(e));
    }
    let raw: Raw = sqlx::query_as(&format!(
        "INSERT INTO tool_output_rule (name, matcher_kind, matcher_value, action, tools, label, rich, enabled, apply_to_nested) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) \
         ON CONFLICT (name) DO UPDATE SET matcher_kind = EXCLUDED.matcher_kind, matcher_value = EXCLUDED.matcher_value, \
             action = EXCLUDED.action, tools = EXCLUDED.tools, label = EXCLUDED.label, rich = EXCLUDED.rich, \
             enabled = EXCLUDED.enabled, apply_to_nested = EXCLUDED.apply_to_nested, updated_at = now() \
         RETURNING {COLS}"
    ))
    .bind(&rule.name)
    .bind(&rule.matcher.kind)
    .bind(&rule.matcher.value)
    .bind(&rule.action)
    .bind(&rule.tools)
    .bind(&rule.label)
    .bind(&rule.rich)
    .bind(rule.enabled)
    .bind(rule.apply_to_nested)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    let stored = ToolOutputRule::from(raw);
    Ok(Ok(match previous.map(ToolOutputRule::from) {
        None => PutResult::Created(stored),
        Some(old) => {
            let mut changed = Vec::new();
            if old.matcher != stored.matcher {
                changed.push("matcher");
            }
            if old.action != stored.action {
                changed.push("action");
            }
            if old.tools != stored.tools {
                changed.push("tools");
            }
            if old.label != stored.label {
                changed.push("label");
            }
            if old.rich != stored.rich {
                changed.push("rich");
            }
            if old.enabled != stored.enabled {
                changed.push("enabled");
            }
            if old.apply_to_nested != stored.apply_to_nested {
                changed.push("apply_to_nested");
            }
            PutResult::Updated { rule: stored, changed }
        }
    }))
}

/// Deletes the rule; `false` when there was none.
pub async fn delete(pool: &PgPool, name: &str) -> anyhow::Result<bool> {
    let n = sqlx::query("DELETE FROM tool_output_rule WHERE name = $1").bind(name).execute(pool).await?.rows_affected();
    Ok(n == 1)
}

/// An md5 over every row's text in name order (`''` for no rows). Any change to any column, a direct edit included, changes it;
/// the snapshot refresh compares it to decide whether to rebuild. It includes `created_at` / `updated_at`, so an idempotent PUT
/// changes it (a harmless extra rebuild), and the text of a `timestamptz` depends on the session `TimeZone` (every connection of
/// the pool shares one configuration, so replicas of one deployment agree).
pub async fn fingerprint(pool: &PgPool) -> anyhow::Result<String> {
    let fp: Option<String> =
        sqlx::query_scalar("SELECT md5(string_agg(t::text, E'\\n' ORDER BY t.name)) FROM tool_output_rule t")
            .fetch_one(pool)
            .await?;
    Ok(fp.unwrap_or_default())
}
