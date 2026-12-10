//! Usage accounting and budgets (docs/specs/2026-12-01-v2-usage-budgets.md sections 4, 6, 8): the per-call ledger `llm_usage`, the
//! daily rollup `llm_usage_daily`, the budget check, the reports and the `usage_budget` CRUD. The coordinator owns pricing and the
//! decision to fail open; this module owns the SQL.

use chrono::{DateTime, Datelike, NaiveDate, TimeZone, Utc};
use sqlx::{PgPool, Row as _};
use uuid::Uuid;

/// SQL expression: the budget `tokens` figure of a rollup row `d` (uncached input + cache creation + output; never cache reads).
const TOKENS_SQL: &str = "(d.input_tokens + d.cache_creation_tokens + d.output_tokens)";

/// Which model-call site produced a row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Turn,
    Agent,
    Compaction,
    Gateway,
}

impl Source {
    /// Every variant (a unit test ties it to an exhaustive `match`, so a new variant cannot be forgotten).
    pub const ALL: &'static [Self] = &[Self::Turn, Self::Agent, Self::Compaction, Self::Gateway];

    pub fn as_str(self) -> &'static str {
        match self {
            Source::Turn => "turn",
            Source::Agent => "agent",
            Source::Compaction => "compaction",
            Source::Gateway => "gateway",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "turn" => Source::Turn,
            "agent" => Source::Agent,
            "compaction" => Source::Compaction,
            "gateway" => Source::Gateway,
            _ => return None,
        })
    }
}

/// One model call to record. `input_tokens` is UNCACHED input. `cost_microusd` `None` = unpriced.
#[derive(Debug, Clone)]
pub struct Row {
    pub principal: Uuid,
    pub channel_instance_id: Option<String>,
    pub conversation_id: Option<Uuid>,
    pub turn_id: Option<Uuid>,
    pub agent_run_id: Option<Uuid>,
    pub source: Source,
    pub via: Option<String>,
    pub model: String,
    pub input_tokens: i64,
    pub cache_creation_tokens: i64,
    pub cache_read_tokens: i64,
    pub output_tokens: i64,
    pub cost_microusd: Option<i64>,
}

/// Records a call at the database clock: see [`record_at`].
pub async fn record(pool: &PgPool, row: &Row) -> anyhow::Result<()> {
    record_at(pool, row, None).await
}

/// ONE transaction: the ledger INSERT, then the rollup upsert adding this call's columns (`day` = the ledger `created_at` as a UTC
/// date, `channel_key` = the channel instance or `''`). Concurrent recorders sum exactly: the upsert adds under the row lock.
/// `created_at` `None` = the database `now()`; `Some` is for tests and backfills.
pub async fn record_at(
    pool: &PgPool,
    row: &Row,
    created_at: Option<DateTime<Utc>>,
) -> anyhow::Result<()> {
    let mut tx = pool.begin().await?;
    let at: DateTime<Utc> = sqlx::query_scalar(
        "INSERT INTO llm_usage (created_at, principal, channel_instance_id, conversation_id, turn_id, agent_run_id, source, via, model, \
                                input_tokens, cache_creation_tokens, cache_read_tokens, output_tokens, cost_microusd) \
         VALUES (COALESCE($1, now()), $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14) RETURNING created_at",
    )
    .bind(created_at)
    .bind(row.principal)
    .bind(&row.channel_instance_id)
    .bind(row.conversation_id)
    .bind(row.turn_id)
    .bind(row.agent_run_id)
    .bind(row.source.as_str())
    .bind(&row.via)
    .bind(&row.model)
    .bind(row.input_tokens)
    .bind(row.cache_creation_tokens)
    .bind(row.cache_read_tokens)
    .bind(row.output_tokens)
    .bind(row.cost_microusd)
    .fetch_one(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO llm_usage_daily (day, principal, channel_key, model, source, calls, unpriced_calls, input_tokens, \
                                      cache_creation_tokens, cache_read_tokens, output_tokens, cost_microusd) \
         VALUES (($1 AT TIME ZONE 'UTC')::date, $2, COALESCE($3, ''), $4, $5, 1, $6, $7, $8, $9, $10, $11) \
         ON CONFLICT (day, principal, channel_key, model, source) DO UPDATE SET \
             calls = llm_usage_daily.calls + EXCLUDED.calls, \
             unpriced_calls = llm_usage_daily.unpriced_calls + EXCLUDED.unpriced_calls, \
             input_tokens = llm_usage_daily.input_tokens + EXCLUDED.input_tokens, \
             cache_creation_tokens = llm_usage_daily.cache_creation_tokens + EXCLUDED.cache_creation_tokens, \
             cache_read_tokens = llm_usage_daily.cache_read_tokens + EXCLUDED.cache_read_tokens, \
             output_tokens = llm_usage_daily.output_tokens + EXCLUDED.output_tokens, \
             cost_microusd = llm_usage_daily.cost_microusd + EXCLUDED.cost_microusd",
    )
    .bind(at)
    .bind(row.principal)
    .bind(&row.channel_instance_id)
    .bind(&row.model)
    .bind(row.source.as_str())
    .bind(i64::from(row.cost_microusd.is_none()))
    .bind(row.input_tokens)
    .bind(row.cache_creation_tokens)
    .bind(row.cache_read_tokens)
    .bind(row.output_tokens)
    .bind(row.cost_microusd.unwrap_or(0))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

// ---- budgets ----

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Metric {
    Tokens,
    CostUsd,
}

impl Metric {
    /// Every variant (a unit test ties it to an exhaustive `match`, so a new variant cannot be forgotten).
    pub const ALL: &'static [Self] = &[Self::Tokens, Self::CostUsd];

    pub fn as_str(self) -> &'static str {
        match self {
            Metric::Tokens => "tokens",
            Metric::CostUsd => "cost_usd",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "tokens" => Some(Metric::Tokens),
            "cost_usd" => Some(Metric::CostUsd),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Period {
    Day,
    Month,
}

impl Period {
    /// Every variant (a unit test ties it to an exhaustive `match`, so a new variant cannot be forgotten).
    pub const ALL: &'static [Self] = &[Self::Day, Self::Month];

    pub fn as_str(self) -> &'static str {
        match self {
            Period::Day => "day",
            Period::Month => "month",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "day" => Some(Period::Day),
            "month" => Some(Period::Month),
            _ => None,
        }
    }
    /// The first instant after the period that contains `now` (next UTC midnight, or the first of the next UTC month).
    pub fn resets_at(self, now: DateTime<Utc>) -> DateTime<Utc> {
        let d = now.date_naive();
        let next = match self {
            Period::Day => d.succ_opt().expect("date in range"),
            Period::Month => {
                let (y, m) = if d.month() == 12 {
                    (d.year() + 1, 1)
                } else {
                    (d.year(), d.month() + 1)
                };
                NaiveDate::from_ymd_opt(y, m, 1).expect("valid month start")
            }
        };
        Utc.from_utc_datetime(&next.and_hms_opt(0, 0, 0).expect("midnight"))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubjectKind {
    User,
    Group,
    ChannelInstance,
}

impl SubjectKind {
    /// Every variant (a unit test ties it to an exhaustive `match`, so a new variant cannot be forgotten).
    pub const ALL: &'static [Self] = &[Self::User, Self::Group, Self::ChannelInstance];

    pub fn as_str(self) -> &'static str {
        match self {
            SubjectKind::User => "user",
            SubjectKind::Group => "group",
            SubjectKind::ChannelInstance => "channel_instance",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "user" => Some(SubjectKind::User),
            "group" => Some(SubjectKind::Group),
            "channel_instance" => Some(SubjectKind::ChannelInstance),
            _ => None,
        }
    }
}

/// A budget subject as the admin API names it: a user (username or id), a group (name) or a channel instance (id).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BudgetSubject {
    User(String),
    Group(String),
    ChannelInstance(String),
}

/// A resolved subject (the row exists).
#[derive(Debug, Clone, PartialEq, Eq)]
enum Resolved {
    User(Uuid),
    Group(Uuid),
    Channel(String),
}

async fn resolve_subject(pool: &PgPool, s: &BudgetSubject) -> anyhow::Result<Option<Resolved>> {
    Ok(match s {
        BudgetSubject::User(v) => sqlx::query_scalar::<_, Uuid>(
            r#"SELECT id FROM "user" WHERE username = $1 OR id::text = $1 ORDER BY (username = $1) DESC LIMIT 1"#,
        )
        .bind(v)
        .fetch_optional(pool)
        .await?
        .map(Resolved::User),
        BudgetSubject::Group(v) => sqlx::query_scalar::<_, Uuid>(r#"SELECT id FROM "group" WHERE name = $1"#)
            .bind(v)
            .fetch_optional(pool)
            .await?
            .map(Resolved::Group),
        BudgetSubject::ChannelInstance(v) => sqlx::query_scalar::<_, String>("SELECT id FROM channel_instance WHERE id = $1")
            .bind(v)
            .fetch_optional(pool)
            .await?
            .map(Resolved::Channel),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PutBudgetOutcome {
    Created,
    Updated,
    /// The user, group or channel instance does not exist.
    SubjectNotFound,
}

/// Creates or updates the budget `(subject, metric, period)`. `limit` is tokens or micro-USD (`> 0`; the CHECK refuses otherwise).
pub async fn put_budget(
    pool: &PgPool,
    subject: &BudgetSubject,
    metric: Metric,
    period: Period,
    limit: i64,
) -> anyhow::Result<PutBudgetOutcome> {
    let Some(r) = resolve_subject(pool, subject).await? else {
        return Ok(PutBudgetOutcome::SubjectNotFound);
    };
    let sql = match &r {
        Resolved::User(_) => {
            "INSERT INTO usage_budget (subject_kind, user_id, metric, period, limit_value) VALUES ('user', $1, $2, $3, $4) \
             ON CONFLICT (user_id, metric, period) WHERE user_id IS NOT NULL \
             DO UPDATE SET limit_value = EXCLUDED.limit_value, updated_at = now() RETURNING (xmax = 0)"
        }
        Resolved::Group(_) => {
            "INSERT INTO usage_budget (subject_kind, group_id, metric, period, limit_value) VALUES ('group', $1, $2, $3, $4) \
             ON CONFLICT (group_id, metric, period) WHERE group_id IS NOT NULL \
             DO UPDATE SET limit_value = EXCLUDED.limit_value, updated_at = now() RETURNING (xmax = 0)"
        }
        Resolved::Channel(_) => {
            "INSERT INTO usage_budget (subject_kind, channel_instance_id, metric, period, limit_value) \
             VALUES ('channel_instance', $1, $2, $3, $4) \
             ON CONFLICT (channel_instance_id, metric, period) WHERE channel_instance_id IS NOT NULL \
             DO UPDATE SET limit_value = EXCLUDED.limit_value, updated_at = now() RETURNING (xmax = 0)"
        }
    };
    let q = sqlx::query_scalar::<_, bool>(sql);
    let q = match &r {
        Resolved::User(id) | Resolved::Group(id) => q.bind(*id),
        Resolved::Channel(id) => q.bind(id.clone()),
    };
    let inserted = q
        .bind(metric.as_str())
        .bind(period.as_str())
        .bind(limit)
        .fetch_one(pool)
        .await?;
    Ok(if inserted {
        PutBudgetOutcome::Created
    } else {
        PutBudgetOutcome::Updated
    })
}

/// Deletes one budget. `false` when the subject or the budget does not exist.
pub async fn delete_budget(
    pool: &PgPool,
    subject: &BudgetSubject,
    metric: Metric,
    period: Period,
) -> anyhow::Result<bool> {
    let Some(r) = resolve_subject(pool, subject).await? else {
        return Ok(false);
    };
    let sql = match &r {
        Resolved::User(_) => "DELETE FROM usage_budget WHERE user_id = $1 AND metric = $2 AND period = $3",
        Resolved::Group(_) => "DELETE FROM usage_budget WHERE group_id = $1 AND metric = $2 AND period = $3",
        Resolved::Channel(_) => "DELETE FROM usage_budget WHERE channel_instance_id = $1 AND metric = $2 AND period = $3",
    };
    let q = sqlx::query(sql);
    let q = match &r {
        Resolved::User(id) | Resolved::Group(id) => q.bind(*id),
        Resolved::Channel(id) => q.bind(id.clone()),
    };
    Ok(q.bind(metric.as_str())
        .bind(period.as_str())
        .execute(pool)
        .await?
        .rows_affected()
        > 0)
}

/// A budget with its current-period spend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BudgetWithSpend {
    pub id: Uuid,
    pub subject_kind: SubjectKind,
    /// Username, group name or channel instance id.
    pub subject_label: String,
    pub metric: Metric,
    pub period: Period,
    /// Tokens, or micro-USD for `cost_usd`.
    pub limit: i64,
    /// In the limit's unit, for the period containing `now` (up to `now`'s UTC day).
    pub spent: i64,
    /// Unpriced calls in the same period and scope.
    pub unpriced_calls: i64,
    pub resets_at: DateTime<Utc>,
}

/// The shared budget-with-spend query: one row per `usage_budget` row `b` (joined to its subject's label) with `s.spent` and
/// `s.unpriced`. `$1` is the clock's UTC date. Group spend is the summed spend of the group's CURRENT members.
const BUDGET_SPEND_SQL: &str = r#"
SELECT b.id, b.subject_kind, COALESCE(u.username, g.name, b.channel_instance_id) AS label, b.metric, b.period, b.limit_value,
       s.spent, s.unpriced, b.user_id, b.group_id
FROM usage_budget b
LEFT JOIN "user" u ON u.id = b.user_id
LEFT JOIN "group" g ON g.id = b.group_id
CROSS JOIN LATERAL (
    SELECT COALESCE(SUM(CASE b.metric WHEN 'tokens' THEN (d.input_tokens + d.cache_creation_tokens + d.output_tokens)
                                      ELSE d.cost_microusd END), 0)::bigint AS spent,
           COALESCE(SUM(d.unpriced_calls), 0)::bigint AS unpriced
    FROM (
        SELECT x.input_tokens, x.cache_creation_tokens, x.output_tokens, x.cost_microusd, x.unpriced_calls
        FROM llm_usage_daily x
        WHERE b.subject_kind = 'user' AND x.principal = b.user_id
          AND x.day >= (CASE b.period WHEN 'day' THEN $1::date ELSE $1::date - (extract(day FROM $1::date)::int - 1) END)
          AND x.day <= $1::date
        UNION ALL
        SELECT x.input_tokens, x.cache_creation_tokens, x.output_tokens, x.cost_microusd, x.unpriced_calls
        FROM llm_usage_daily x
        WHERE b.subject_kind = 'group'
          AND x.principal IN (SELECT gm.user_id FROM group_member gm WHERE gm.group_id = b.group_id)
          AND x.day >= (CASE b.period WHEN 'day' THEN $1::date ELSE $1::date - (extract(day FROM $1::date)::int - 1) END)
          AND x.day <= $1::date
        UNION ALL
        SELECT x.input_tokens, x.cache_creation_tokens, x.output_tokens, x.cost_microusd, x.unpriced_calls
        FROM llm_usage_daily x
        WHERE b.subject_kind = 'channel_instance' AND x.channel_key = b.channel_instance_id AND x.channel_key <> ''
          AND x.day >= (CASE b.period WHEN 'day' THEN $1::date ELSE $1::date - (extract(day FROM $1::date)::int - 1) END)
          AND x.day <= $1::date
    ) d
) s
"#;

fn budget_from_row(
    r: &sqlx::postgres::PgRow,
    now: DateTime<Utc>,
) -> anyhow::Result<BudgetWithSpend> {
    let kind: String = r.try_get("subject_kind")?;
    let metric: String = r.try_get("metric")?;
    let period: String = r.try_get("period")?;
    let period =
        Period::parse(&period).ok_or_else(|| anyhow::anyhow!("unknown period {period}"))?;
    Ok(BudgetWithSpend {
        id: r.try_get("id")?,
        subject_kind: SubjectKind::parse(&kind)
            .ok_or_else(|| anyhow::anyhow!("unknown subject kind {kind}"))?,
        subject_label: r.try_get("label")?,
        metric: Metric::parse(&metric).ok_or_else(|| anyhow::anyhow!("unknown metric {metric}"))?,
        period,
        limit: r.try_get("limit_value")?,
        spent: r.try_get("spent")?,
        unpriced_calls: r.try_get("unpriced")?,
        resets_at: period.resets_at(now),
    })
}

/// Every budget with its spend for the period containing `now`, ordered by subject kind, label, metric, period.
pub async fn budgets_with_spend(
    pool: &PgPool,
    now: DateTime<Utc>,
) -> anyhow::Result<Vec<BudgetWithSpend>> {
    let rows = sqlx::query(&format!(
        "{BUDGET_SPEND_SQL} ORDER BY CASE b.subject_kind WHEN 'user' THEN 0 WHEN 'group' THEN 1 ELSE 2 END, label, b.metric, b.period"
    ))
    .bind(now.date_naive())
    .fetch_all(pool)
    .await?;
    rows.iter().map(|r| budget_from_row(r, now)).collect()
}

/// One budget with its spend; `None` when the subject or the budget does not exist.
pub async fn budget_with_spend(
    pool: &PgPool,
    subject: &BudgetSubject,
    metric: Metric,
    period: Period,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<BudgetWithSpend>> {
    let Some(r) = resolve_subject(pool, subject).await? else {
        return Ok(None);
    };
    let (filter, bind_uuid, bind_text): (&str, Option<Uuid>, Option<String>) = match r {
        Resolved::User(id) => ("b.user_id = $2", Some(id), None),
        Resolved::Group(id) => ("b.group_id = $2", Some(id), None),
        Resolved::Channel(id) => ("b.channel_instance_id = $2", None, Some(id)),
    };
    let sql = format!("{BUDGET_SPEND_SQL} WHERE {filter} AND b.metric = $3 AND b.period = $4");
    let q = sqlx::query(&sql).bind(now.date_naive());
    let q = match (bind_uuid, bind_text) {
        (Some(id), _) => q.bind(id),
        (_, t) => q.bind(t),
    };
    let row = q
        .bind(metric.as_str())
        .bind(period.as_str())
        .fetch_optional(pool)
        .await?;
    row.as_ref().map(|r| budget_from_row(r, now)).transpose()
}

/// The first exhausted budget that applies to a call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Exhausted {
    pub subject_kind: SubjectKind,
    /// Username, group name or channel instance id.
    pub subject_label: String,
    pub metric: Metric,
    pub period: Period,
    pub limit: i64,
    pub spent: i64,
    pub resets_at: DateTime<Utc>,
}

/// The SQL of [`check_budgets`] (`$1` date, `$2` principal, `$3` channel instance); exposed for the plan test.
#[doc(hidden)]
pub fn check_budgets_sql() -> String {
    format!(
        "{BUDGET_SPEND_SQL} \
         WHERE (b.user_id = $2 \
                OR b.group_id IN (SELECT gm.group_id FROM group_member gm WHERE gm.user_id = $2) \
                OR ($3::text IS NOT NULL AND b.channel_instance_id = $3)) \
           AND s.spent >= b.limit_value \
         ORDER BY CASE b.subject_kind WHEN 'user' THEN 0 WHEN 'group' THEN 1 ELSE 2 END, \
                  CASE b.period WHEN 'day' THEN 0 ELSE 1 END, g.name, b.metric, b.id \
         LIMIT 1"
    )
}

/// Every budget that applies to a call (the user's, those of every group the principal currently belongs to and, when
/// `channel_instance` is set, that channel instance's) with its spend for the periods containing `now`, exhausted or not. The
/// gateway's reservation check sums in-flight reservations onto each `spent` itself, so it needs them all. Ordered like
/// [`check_budgets`]: user, group, channel; day before month; then group name, metric, id.
pub async fn applicable_budgets(
    pool: &PgPool,
    principal: Uuid,
    channel_instance: Option<&str>,
    now: DateTime<Utc>,
) -> anyhow::Result<Vec<BudgetWithSpend>> {
    let sql = format!(
        "{BUDGET_SPEND_SQL} \
         WHERE (b.user_id = $2 \
                OR b.group_id IN (SELECT gm.group_id FROM group_member gm WHERE gm.user_id = $2) \
                OR ($3::text IS NOT NULL AND b.channel_instance_id = $3)) \
         ORDER BY CASE b.subject_kind WHEN 'user' THEN 0 WHEN 'group' THEN 1 ELSE 2 END, \
                  CASE b.period WHEN 'day' THEN 0 ELSE 1 END, g.name, b.metric, b.id"
    );
    let rows = sqlx::query(&sql)
        .bind(now.date_naive())
        .bind(principal)
        .bind(channel_instance)
        .fetch_all(pool)
        .await?;
    rows.iter().map(|r| budget_from_row(r, now)).collect()
}

/// The budget check: ONE query over the user's budgets, the budgets of every group the principal currently belongs to and (when
/// `channel_instance` is set) that channel instance's budgets, against the rollup for the UTC day and month containing `now`.
/// Returns the first exhausted (`spent >= limit`) budget in the order user, group, channel; day before month; then group name,
/// metric, id (deterministic).
pub async fn check_budgets(
    pool: &PgPool,
    principal: Uuid,
    channel_instance: Option<&str>,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<Exhausted>> {
    let sql = check_budgets_sql();
    let row = sqlx::query(&sql)
        .bind(now.date_naive())
        .bind(principal)
        .bind(channel_instance)
        .fetch_optional(pool)
        .await?;
    row.as_ref()
        .map(|r| {
            let b = budget_from_row(r, now)?;
            Ok(Exhausted {
                subject_kind: b.subject_kind,
                subject_label: b.subject_label,
                metric: b.metric,
                period: b.period,
                limit: b.limit,
                spent: b.spent,
                resets_at: b.resets_at,
            })
        })
        .transpose()
}

// ---- reports ----

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupBy {
    User,
    Group,
    ChannelInstance,
    Model,
    Day,
    Source,
}

impl GroupBy {
    /// Every variant (a unit test ties it to an exhaustive `match`, so a new variant cannot be forgotten).
    pub const ALL: &'static [Self] = &[
        Self::User,
        Self::Group,
        Self::ChannelInstance,
        Self::Model,
        Self::Day,
        Self::Source,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            GroupBy::User => "user",
            GroupBy::Group => "group",
            GroupBy::ChannelInstance => "channel_instance",
            GroupBy::Model => "model",
            GroupBy::Day => "day",
            GroupBy::Source => "source",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "user" => GroupBy::User,
            "group" => GroupBy::Group,
            "channel_instance" => GroupBy::ChannelInstance,
            "model" => GroupBy::Model,
            "day" => GroupBy::Day,
            "source" => GroupBy::Source,
            _ => return None,
        })
    }
}

/// Report filters; each `Some` narrows. `user` is a username or id, `group` a group name.
#[derive(Debug, Clone, Default)]
pub struct ReportFilters {
    pub user: Option<String>,
    pub group: Option<String>,
    pub channel_instance: Option<String>,
    pub model: Option<String>,
    pub source: Option<String>,
    /// Exactly this principal id (never a username match): the own-usage and delegated-usage reports.
    pub principal: Option<uuid::Uuid>,
}

/// One report row. `key` is a username (the principal id as text when the user row is gone, e.g. an erased account; the anonymous
/// principal is a user row named `anonymous`), a group name, a channel
/// instance id (`""` for calls without one), a model, a `YYYY-MM-DD` day or a source. Costs are micro-USD over priced calls only.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct ReportRow {
    pub key: String,
    /// `input_tokens + cache_creation_tokens + output_tokens`.
    pub tokens: i64,
    pub input_tokens: i64,
    pub cache_creation_tokens: i64,
    pub cache_read_tokens: i64,
    pub output_tokens: i64,
    pub cost_microusd: i64,
    pub calls: i64,
    pub unpriced_calls: i64,
}

/// Aggregates the rollup over the inclusive UTC date range. Ordered by key ascending for `Day`, else by tokens descending then key.
/// `GroupBy::Group` attributes a user's spend to every group the user currently belongs to (rows overlap) and omits users in no group.
pub async fn report(
    pool: &PgPool,
    from: NaiveDate,
    to: NaiveDate,
    group_by: GroupBy,
    filters: &ReportFilters,
) -> anyhow::Result<Vec<ReportRow>> {
    let (key, join) = match group_by {
        GroupBy::User => ("COALESCE(u.username, d.principal::text)", ""),
        GroupBy::Group => (
            "gr.name",
            r#"JOIN group_member gm ON gm.user_id = d.principal JOIN "group" gr ON gr.id = gm.group_id"#,
        ),
        GroupBy::ChannelInstance => ("d.channel_key", ""),
        GroupBy::Model => ("d.model", ""),
        GroupBy::Day => ("d.day::text", ""),
        GroupBy::Source => ("d.source", ""),
    };
    let order = if group_by == GroupBy::Day {
        "key"
    } else {
        "tokens DESC, key"
    };
    let sql = format!(
        r#"SELECT {key} AS key,
                  COALESCE(SUM({TOKENS_SQL}), 0)::bigint AS tokens,
                  COALESCE(SUM(d.input_tokens), 0)::bigint AS input_tokens,
                  COALESCE(SUM(d.cache_creation_tokens), 0)::bigint AS cache_creation_tokens,
                  COALESCE(SUM(d.cache_read_tokens), 0)::bigint AS cache_read_tokens,
                  COALESCE(SUM(d.output_tokens), 0)::bigint AS output_tokens,
                  COALESCE(SUM(d.cost_microusd), 0)::bigint AS cost_microusd,
                  COALESCE(SUM(d.calls), 0)::bigint AS calls,
                  COALESCE(SUM(d.unpriced_calls), 0)::bigint AS unpriced_calls
           FROM llm_usage_daily d
           LEFT JOIN "user" u ON u.id = d.principal
           {join}
           WHERE d.day >= $1 AND d.day <= $2
             AND ($3::text IS NULL OR u.username = $3 OR d.principal::text = $3)
             AND ($4::text IS NULL OR EXISTS (SELECT 1 FROM group_member fgm JOIN "group" fg ON fg.id = fgm.group_id
                                              WHERE fgm.user_id = d.principal AND fg.name = $4))
             AND ($5::text IS NULL OR d.channel_key = $5)
             AND ($6::text IS NULL OR d.model = $6)
             AND ($7::text IS NULL OR d.source = $7)
             AND ($8::uuid IS NULL OR d.principal = $8)
           GROUP BY 1 ORDER BY {order}"#
    );
    Ok(sqlx::query_as(&sql)
        .bind(from)
        .bind(to)
        .bind(&filters.user)
        .bind(&filters.group)
        .bind(&filters.channel_instance)
        .bind(&filters.model)
        .bind(&filters.source)
        .bind(filters.principal)
        .fetch_all(pool)
        .await?)
}

/// Ledger filters for [`calls`]: `from` inclusive, `to` exclusive.
#[derive(Debug, Clone, Default)]
pub struct CallsFilters {
    pub from: Option<DateTime<Utc>>,
    pub to: Option<DateTime<Utc>>,
    /// A username or id.
    pub user: Option<String>,
    pub channel_instance: Option<String>,
    pub model: Option<String>,
    pub source: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct CallRow {
    pub id: i64,
    pub created_at: DateTime<Utc>,
    pub principal: Uuid,
    /// `None` when the principal has no user row any more (an erased account); the anonymous principal is a user row.
    pub username: Option<String>,
    pub channel_instance_id: Option<String>,
    pub conversation_id: Option<Uuid>,
    pub turn_id: Option<Uuid>,
    pub agent_run_id: Option<Uuid>,
    pub source: String,
    pub via: Option<String>,
    pub model: String,
    pub input_tokens: i64,
    pub cache_creation_tokens: i64,
    pub cache_read_tokens: i64,
    pub output_tokens: i64,
    pub cost_microusd: Option<i64>,
}

/// A keyset position `(created_at, id)`.
pub type CallsCursor = (DateTime<Utc>, i64);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallsPage {
    pub rows: Vec<CallRow>,
    /// The position to pass as `cursor` for the next page; `None` on the last page.
    pub next: Option<CallsCursor>,
}

/// Ledger rows newest first, strictly after `cursor` in that order. `limit` is clamped to `1..=500`.
pub async fn calls(
    pool: &PgPool,
    filters: &CallsFilters,
    cursor: Option<CallsCursor>,
    limit: i64,
) -> anyhow::Result<CallsPage> {
    let limit = limit.clamp(1, 500);
    let (cur_at, cur_id) = match cursor {
        Some((t, i)) => (Some(t), Some(i)),
        None => (None, None),
    };
    let mut rows: Vec<CallRow> = sqlx::query_as(
        r#"SELECT l.id, l.created_at, l.principal, u.username, l.channel_instance_id, l.conversation_id, l.turn_id, l.agent_run_id,
                  l.source, l.via, l.model, l.input_tokens, l.cache_creation_tokens, l.cache_read_tokens, l.output_tokens,
                  l.cost_microusd
           FROM llm_usage l LEFT JOIN "user" u ON u.id = l.principal
           WHERE ($1::timestamptz IS NULL OR l.created_at >= $1)
             AND ($2::timestamptz IS NULL OR l.created_at < $2)
             AND ($3::text IS NULL OR u.username = $3 OR l.principal::text = $3)
             AND ($4::text IS NULL OR l.channel_instance_id = $4)
             AND ($5::text IS NULL OR l.model = $5)
             AND ($6::text IS NULL OR l.source = $6)
             AND ($7::timestamptz IS NULL OR (l.created_at, l.id) < ($7, $8))
           ORDER BY l.created_at DESC, l.id DESC LIMIT $9"#,
    )
    .bind(filters.from)
    .bind(filters.to)
    .bind(&filters.user)
    .bind(&filters.channel_instance)
    .bind(&filters.model)
    .bind(&filters.source)
    .bind(cur_at)
    .bind(cur_id)
    .bind(limit + 1)
    .fetch_all(pool)
    .await?;
    let next = if rows.len() as i64 > limit {
        rows.truncate(limit as usize);
        rows.last().map(|r| (r.created_at, r.id))
    } else {
        None
    };
    Ok(CallsPage { rows, next })
}

// ---- retention (called from crate::retention) ----

/// Deletes up to `limit` ledger rows with `created_at` older than `older_than`, oldest first (index `llm_usage_created`).
pub(crate) async fn delete_ledger_batch(
    tx: &mut sqlx::PgConnection,
    older_than: std::time::Duration,
    limit: i64,
) -> anyhow::Result<u64> {
    let r = sqlx::query(
        "WITH picked AS MATERIALIZED (SELECT id FROM llm_usage WHERE created_at < now() - $1 ORDER BY created_at, id LIMIT $2 \
                                      FOR UPDATE SKIP LOCKED) \
         DELETE FROM llm_usage l USING picked p WHERE l.id = p.id",
    )
    .bind(older_than)
    .bind(limit)
    .execute(tx)
    .await?;
    Ok(r.rows_affected())
}

/// Deletes up to `limit` rollup rows whose UTC `day` is before the UTC date of `now() - older_than`, oldest day first.
pub(crate) async fn delete_daily_batch(
    tx: &mut sqlx::PgConnection,
    older_than: std::time::Duration,
    limit: i64,
) -> anyhow::Result<u64> {
    let r = sqlx::query(
        "WITH picked AS MATERIALIZED (SELECT ctid AS c FROM llm_usage_daily WHERE day < ((now() - $1) AT TIME ZONE 'UTC')::date \
                                      ORDER BY day LIMIT $2 FOR UPDATE SKIP LOCKED) \
         DELETE FROM llm_usage_daily d USING picked p WHERE d.ctid = p.c",
    )
    .bind(older_than)
    .bind(limit)
    .execute(tx)
    .await?;
    Ok(r.rows_affected())
}

// ---- erase (called from crate::principal_erase) ----

/// Deletes the principal's ledger and rollup rows and its user budgets; returns ledger + rollup rows removed.
pub(crate) async fn erase_principal(
    tx: &mut sqlx::PgConnection,
    principal: Uuid,
) -> anyhow::Result<u64> {
    let ledger = sqlx::query("DELETE FROM llm_usage WHERE principal = $1")
        .bind(principal)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    let daily = sqlx::query("DELETE FROM llm_usage_daily WHERE principal = $1")
        .bind(principal)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    sqlx::query("DELETE FROM usage_budget WHERE user_id = $1")
        .bind(principal)
        .execute(&mut *tx)
        .await?;
    Ok(ledger + daily)
}

#[cfg(test)]
mod all_lists_source {
    use super::*;

    /// Exhaustive on purpose: a new variant stops this compiling until `Source::ALL` (and so the OpenAPI enum) is updated.
    fn index(v: Source) -> usize {
        match v {
            Source::Turn => 0,
            Source::Agent => 1,
            Source::Compaction => 2,
            Source::Gateway => 3,
        }
    }

    #[test]
    fn all_lists_every_variant_once_in_order() {
        let indexes: Vec<usize> = Source::ALL.iter().map(|v| index(*v)).collect();
        assert_eq!(indexes, (0..4).collect::<Vec<_>>());
    }
}

#[cfg(test)]
mod all_lists_metric {
    use super::*;

    /// Exhaustive on purpose: a new variant stops this compiling until `Metric::ALL` (and so the OpenAPI enum) is updated.
    fn index(v: Metric) -> usize {
        match v {
            Metric::Tokens => 0,
            Metric::CostUsd => 1,
        }
    }

    #[test]
    fn all_lists_every_variant_once_in_order() {
        let indexes: Vec<usize> = Metric::ALL.iter().map(|v| index(*v)).collect();
        assert_eq!(indexes, (0..2).collect::<Vec<_>>());
    }
}

#[cfg(test)]
mod all_lists_period {
    use super::*;

    /// Exhaustive on purpose: a new variant stops this compiling until `Period::ALL` (and so the OpenAPI enum) is updated.
    fn index(v: Period) -> usize {
        match v {
            Period::Day => 0,
            Period::Month => 1,
        }
    }

    #[test]
    fn all_lists_every_variant_once_in_order() {
        let indexes: Vec<usize> = Period::ALL.iter().map(|v| index(*v)).collect();
        assert_eq!(indexes, (0..2).collect::<Vec<_>>());
    }
}

#[cfg(test)]
mod all_lists_subjectkind {
    use super::*;

    /// Exhaustive on purpose: a new variant stops this compiling until `SubjectKind::ALL` (and so the OpenAPI enum) is updated.
    fn index(v: SubjectKind) -> usize {
        match v {
            SubjectKind::User => 0,
            SubjectKind::Group => 1,
            SubjectKind::ChannelInstance => 2,
        }
    }

    #[test]
    fn all_lists_every_variant_once_in_order() {
        let indexes: Vec<usize> = SubjectKind::ALL.iter().map(|v| index(*v)).collect();
        assert_eq!(indexes, (0..3).collect::<Vec<_>>());
    }
}

#[cfg(test)]
mod all_lists_groupby {
    use super::*;

    /// Exhaustive on purpose: a new variant stops this compiling until `GroupBy::ALL` (and so the OpenAPI enum) is updated.
    fn index(v: GroupBy) -> usize {
        match v {
            GroupBy::User => 0,
            GroupBy::Group => 1,
            GroupBy::ChannelInstance => 2,
            GroupBy::Model => 3,
            GroupBy::Day => 4,
            GroupBy::Source => 5,
        }
    }

    #[test]
    fn all_lists_every_variant_once_in_order() {
        let indexes: Vec<usize> = GroupBy::ALL.iter().map(|v| index(*v)).collect();
        assert_eq!(indexes, (0..6).collect::<Vec<_>>());
    }
}
