//! Usage accounting and budgets (docs/specs/2026-12-01-v2-usage-budgets.md section 8): `PUT|GET /admin/usage/budgets`,
//! `GET|DELETE /admin/usage/budgets/:subject_kind/:subject/:metric/:period`, `GET /admin/usage` (the daily rollup report) and
//! `GET /admin/usage/calls` (the ledger window). Grant `admin:usage`: `read` for the GETs, `admin` for `PUT` and `DELETE`.
//!
//! Order everywhere: credential and grant (the central access table), request shape (400), the cost-budget price guard (422), then
//! the store call (404 for an unknown subject). Like quota buckets, usage budgets bound consumption and grant no permission, so there
//! is no escalation guard.

// `AdminError` is the admin surface's one error type (as in the other route modules, which the clippy baseline counts).
#![allow(clippy::result_large_err)]

use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::Json;
use chrono::{DateTime, Datelike, NaiveDate, SecondsFormat, Utc};
use kubeclaw_store::usage::{
    self as store, BudgetSubject, BudgetWithSpend, GroupBy, Metric, Period, PutBudgetOutcome,
    ReportFilters, Source, SubjectKind,
};
use serde::{Deserialize, Serialize};

use super::access::Authed;
use super::error::AdminError;
use super::pagination::{encode_cursor, exactly, invalid_cursor, Page};
use super::strict::{
    strict_page, AdminPath, NoParams, PageParams, StrictJson, StrictPage, StrictQuery,
};
use super::timefmt;
use super::AdminState;

/// The longest `GET /admin/usage` date span, in days (the rollup default retention).
const MAX_REPORT_DAYS: i64 = 400;

fn bad(code: &str, message: impl Into<String>, field: &str) -> AdminError {
    AdminError::bad_request(code, message).with_field(field)
}

/// A subject on the wire: exactly one of `user` (a username or id), `group` (a name) or `channel_instance` (an id).
#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SubjectWire {
    #[serde(skip_serializing_if = "Option::is_none")]
    user: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    group: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    channel_instance: Option<String>,
}

impl SubjectWire {
    fn into_subject(self) -> Result<BudgetSubject, AdminError> {
        match (self.user, self.group, self.channel_instance) {
            (Some(u), None, None) => Ok(BudgetSubject::User(u)),
            (None, Some(g), None) => Ok(BudgetSubject::Group(g)),
            (None, None, Some(c)) => Ok(BudgetSubject::ChannelInstance(c)),
            _ => Err(bad(
                "invalid_subject",
                "`subject` must name exactly one of `user`, `group` or `channel_instance`",
                "subject",
            )),
        }
    }

    fn of(kind: SubjectKind, label: String) -> Self {
        let mut s = SubjectWire::default();
        match kind {
            SubjectKind::User => s.user = Some(label),
            SubjectKind::Group => s.group = Some(label),
            SubjectKind::ChannelInstance => s.channel_instance = Some(label),
        }
        s
    }
}

fn parse_metric(s: &str) -> Result<Metric, AdminError> {
    Metric::parse(s).ok_or_else(|| {
        bad(
            "invalid_metric",
            "`metric` must be tokens or cost_usd",
            "metric",
        )
    })
}

fn parse_period(s: &str) -> Result<Period, AdminError> {
    Period::parse(s).ok_or_else(|| bad("invalid_period", "`period` must be day or month", "period"))
}

fn path_subject(kind: &str, subject: String) -> Result<BudgetSubject, AdminError> {
    match SubjectKind::parse(kind) {
        Some(SubjectKind::User) => Ok(BudgetSubject::User(subject)),
        Some(SubjectKind::Group) => Ok(BudgetSubject::Group(subject)),
        Some(SubjectKind::ChannelInstance) => Ok(BudgetSubject::ChannelInstance(subject)),
        None => Err(bad(
            "invalid_subject_kind",
            "the subject kind must be user, group or channel_instance",
            "subject_kind",
        )),
    }
}

/// A micro-USD amount as a decimal string with at least two and at most six fraction digits (`25.50`, `0.000123`).
pub(crate) fn format_usd(micro: i64) -> String {
    let neg = micro < 0;
    let m = micro.unsigned_abs();
    let mut frac = format!("{:06}", m % 1_000_000);
    while frac.len() > 2 && frac.ends_with('0') {
        frac.pop();
    }
    format!("{}{}.{frac}", if neg { "-" } else { "" }, m / 1_000_000)
}

/// Parses a positive USD decimal (`25`, `25.5`, `0.000001`; at most 6 fraction digits, no sign or exponent) to micro-USD.
pub(crate) fn parse_usd_micro(s: &str) -> Result<i64, &'static str> {
    let (int, frac) = s.split_once('.').unwrap_or((s, ""));
    let digits = |p: &str| p.bytes().all(|b| b.is_ascii_digit());
    if int.is_empty() || !digits(int) || !digits(frac) || (s.contains('.') && frac.is_empty()) {
        return Err("a cost_usd limit must be a decimal string such as \"25.50\"");
    }
    if frac.len() > 6 {
        return Err("a cost_usd limit has at most 6 fraction digits");
    }
    let int: i64 = int.parse().map_err(|_| "the cost_usd limit is too large")?;
    let frac: i64 = format!("{frac:0<6}").parse().expect("six digits");
    let micro = int
        .checked_mul(1_000_000)
        .and_then(|v| v.checked_add(frac))
        .ok_or("the cost_usd limit is too large")?;
    if micro <= 0 {
        return Err("the limit must be greater than zero");
    }
    Ok(micro)
}

fn parse_limit(metric: Metric, v: &serde_json::Value) -> Result<i64, AdminError> {
    let err = |m: &str| bad("invalid_limit", m, "limit");
    match metric {
        Metric::Tokens => match v.as_i64() {
            Some(n) if n > 0 => Ok(n),
            _ => Err(err("a tokens limit must be a positive integer")),
        },
        Metric::CostUsd => match v.as_str() {
            Some(s) => parse_usd_micro(s).map_err(err),
            None => Err(err(
                "a cost_usd limit must be a decimal string such as \"25.50\"",
            )),
        },
    }
}

#[derive(Serialize)]
pub(crate) struct BudgetResponse {
    subject: SubjectWire,
    metric: &'static str,
    period: &'static str,
    /// An integer for `tokens`; a decimal USD string for `cost_usd`.
    limit: serde_json::Value,
    /// In the limit's unit, for the current period.
    spent: serde_json::Value,
    unpriced_calls: i64,
    resets_at: String,
}

impl From<BudgetWithSpend> for BudgetResponse {
    fn from(b: BudgetWithSpend) -> Self {
        let unit = |v: i64| match b.metric {
            Metric::Tokens => serde_json::json!(v),
            Metric::CostUsd => serde_json::json!(format_usd(v)),
        };
        BudgetResponse {
            limit: unit(b.limit),
            spent: unit(b.spent),
            subject: SubjectWire::of(b.subject_kind, b.subject_label),
            metric: b.metric.as_str(),
            period: b.period.as_str(),
            unpriced_calls: b.unpriced_calls,
            resets_at: timefmt::rfc3339(b.resets_at),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PutBudgetRequest {
    subject: SubjectWire,
    metric: String,
    period: String,
    limit: serde_json::Value,
}

/// `PUT /admin/usage/budgets`: create (`201`) or update (`200`) a budget; the body is the budget as `GET` shows it.
pub async fn put_budget_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
    StrictQuery(_): StrictQuery<NoParams>,
    StrictJson(body): StrictJson<PutBudgetRequest>,
) -> Result<(StatusCode, Json<BudgetResponse>), AdminError> {
    let subject = body.subject.into_subject()?;
    let metric = parse_metric(&body.metric)?;
    let period = parse_period(&body.period)?;
    let limit = parse_limit(metric, &body.limit)?;

    if metric == Metric::CostUsd {
        let unpriced = state
            .usage
            .unpriced_models(&state.pool)
            .await
            .map_err(|_| AdminError::internal())?;
        if !unpriced.is_empty() {
            return Err(AdminError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "unpriced_models",
                format!(
                    "cost budgets need a price for every model the deployment can call; no price for: {}",
                    unpriced.join(", ")
                ),
            ));
        }
    }

    let outcome = store::put_budget(&state.pool, &subject, metric, period, limit)
        .await
        .map_err(|_| AdminError::internal())?;
    let (status, outcome) = match outcome {
        PutBudgetOutcome::Created => (StatusCode::CREATED, "created"),
        PutBudgetOutcome::Updated => (StatusCode::OK, "updated"),
        PutBudgetOutcome::SubjectNotFound => return Err(subject_not_found(&subject)),
    };
    tracing::info!(
        admin = %principal.0, kind = "usage_budget", subject = ?subject, metric = metric.as_str(),
        period = period.as_str(), limit, action = "set", outcome, "admin usage budget set"
    );
    let budget = store::budget_with_spend(&state.pool, &subject, metric, period, Utc::now())
        .await
        .map_err(|_| AdminError::internal())?
        .ok_or_else(|| AdminError::not_found("no such usage budget"))?;
    Ok((status, Json(budget.into())))
}

fn subject_not_found(s: &BudgetSubject) -> AdminError {
    match s {
        BudgetSubject::User(_) => AdminError::not_found("no such user").with_field("user"),
        BudgetSubject::Group(_) => AdminError::not_found("no such group").with_field("group"),
        BudgetSubject::ChannelInstance(_) => {
            AdminError::not_found("no such channel instance").with_field("channel_instance")
        }
    }
}

/// `GET /admin/usage/budgets`: every budget with its spend in the current period.
pub async fn list_budgets_route(
    State(state): State<Arc<AdminState>>,
    _: Authed,
    StrictQuery(q): StrictQuery<PageParams>,
) -> Result<Json<Page<BudgetResponse>>, AdminError> {
    let page = q.page().resolve()?;
    let all = store::budgets_with_spend(&state.pool, Utc::now())
        .await
        .map_err(|_| AdminError::internal())?;
    // The store orders by subject kind, label, metric, period; the cursor holds that unique key's text.
    let key = |b: &BudgetResponse| {
        let (kind, label) = if let Some(u) = &b.subject.user {
            ("user", u)
        } else if let Some(g) = &b.subject.group {
            ("group", g)
        } else {
            (
                "channel_instance",
                b.subject.channel_instance.as_ref().expect("a subject"),
            )
        };
        vec![
            kind.to_string(),
            label.clone(),
            b.metric.into(),
            b.period.into(),
        ]
    };
    let items: Vec<BudgetResponse> = all.into_iter().map(BudgetResponse::from).collect();
    Ok(Json(Page::from_all(items, &page, key)))
}

/// `GET /admin/usage/budgets/:subject_kind/:subject/:metric/:period`: one budget; `400` for an unknown kind, metric or period.
pub async fn get_budget_route(
    State(state): State<Arc<AdminState>>,
    _: Authed,
    AdminPath((kind, subject, metric, period)): AdminPath<(String, String, String, String)>,
    StrictQuery(_): StrictQuery<NoParams>,
) -> Result<Json<BudgetResponse>, AdminError> {
    let subject = path_subject(&kind, subject)?;
    let metric = parse_metric(&metric)?;
    let period = parse_period(&period)?;
    store::budget_with_spend(&state.pool, &subject, metric, period, Utc::now())
        .await
        .map_err(|_| AdminError::internal())?
        .map(|b| Json(b.into()))
        .ok_or_else(|| AdminError::not_found("no such usage budget"))
}

/// `DELETE /admin/usage/budgets/:subject_kind/:subject/:metric/:period`: `204`; applies from the next model call.
pub async fn delete_budget_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
    AdminPath((kind, subject, metric, period)): AdminPath<(String, String, String, String)>,
    StrictQuery(_): StrictQuery<NoParams>,
) -> Result<StatusCode, AdminError> {
    let subject = path_subject(&kind, subject)?;
    let metric = parse_metric(&metric)?;
    let period = parse_period(&period)?;
    let removed = store::delete_budget(&state.pool, &subject, metric, period)
        .await
        .map_err(|_| AdminError::internal())?;
    if !removed {
        // Repeating a delete (or deleting a budget that never existed: the two cannot be told apart) is `204` too.
        return Ok(StatusCode::NO_CONTENT);
    }
    tracing::info!(
        admin = %principal.0, kind = "usage_budget", subject = ?subject, metric = metric.as_str(),
        period = period.as_str(), action = "removed", "admin usage budget removed"
    );
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReportQuery {
    from_date: Option<String>,
    to_date: Option<String>,
    group_by: Option<String>,
    user: Option<String>,
    group: Option<String>,
    channel_instance: Option<String>,
    model: Option<String>,
    source: Option<String>,
}

#[derive(Serialize)]
pub(crate) struct ReportRowResponse {
    key: String,
    tokens: i64,
    input_tokens: i64,
    cache_creation_tokens: i64,
    cache_read_tokens: i64,
    output_tokens: i64,
    cost_usd: String,
    calls: i64,
    unpriced_calls: i64,
}

#[derive(Serialize)]
pub(crate) struct ReportResponse {
    from_date: String,
    to_date: String,
    group_by: &'static str,
    rows: Vec<ReportRowResponse>,
}

fn parse_date(field: &str, s: &str) -> Result<NaiveDate, AdminError> {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").map_err(|_| {
        bad(
            "invalid_date",
            format!("`{field}` must be a UTC date YYYY-MM-DD"),
            field,
        )
    })
}

/// The inclusive UTC date range of a report: `from` defaults to the first of this month, `to` to today; at most `MAX_REPORT_DAYS`.
pub(crate) fn report_range(
    from: Option<&str>,
    to: Option<&str>,
) -> Result<(NaiveDate, NaiveDate), AdminError> {
    report_range_named(from, to, ("from_date", "to_date"))
}

/// [`report_range`] with the parameter names the route uses in its errors (`from_date`/`to_date` on the routes converted to the API
/// conventions).
pub(crate) fn report_range_named(
    from: Option<&str>,
    to: Option<&str>,
    names: (&str, &str),
) -> Result<(NaiveDate, NaiveDate), AdminError> {
    let today = Utc::now().date_naive();
    let from_day = match from {
        Some(s) => parse_date(names.0, s)?,
        None => today.with_day(1).expect("first of the month"),
    };
    let to_day = match to {
        Some(s) => parse_date(names.1, s)?,
        None => today,
    };
    if from_day > to_day {
        return Err(bad(
            "invalid_range",
            format!("`{}` is after `{}`", names.0, names.1),
            names.0,
        ));
    }
    if (to_day - from_day).num_days() + 1 > MAX_REPORT_DAYS {
        return Err(bad(
            "range_too_long",
            format!("the date range spans more than {MAX_REPORT_DAYS} days"),
            names.1,
        ));
    }
    Ok((from_day, to_day))
}

/// The wire rows of a report (costs as decimal strings).
pub(crate) fn rows_response(rows: Vec<store::ReportRow>) -> Vec<ReportRowResponse> {
    rows.into_iter()
        .map(|r| ReportRowResponse {
            key: r.key,
            tokens: r.tokens,
            input_tokens: r.input_tokens,
            cache_creation_tokens: r.cache_creation_tokens,
            cache_read_tokens: r.cache_read_tokens,
            output_tokens: r.output_tokens,
            cost_usd: format_usd(r.cost_microusd),
            calls: r.calls,
            unpriced_calls: r.unpriced_calls,
        })
        .collect()
}

fn parse_source_filter(s: Option<&str>) -> Result<(), AdminError> {
    match s {
        Some(v) if Source::parse(v).is_none() => Err(bad(
            "invalid_source",
            "`source` must be turn, agent, compaction or gateway",
            "source",
        )),
        _ => Ok(()),
    }
}

/// `GET /admin/usage[?from_date=&to_date=&group_by=&user=&group=&channel_instance=&model=&source=]`: the report from the daily rollup.
pub async fn report_route(
    State(state): State<Arc<AdminState>>,
    _: Authed,
    StrictQuery(q): StrictQuery<ReportQuery>,
) -> Result<Json<ReportResponse>, AdminError> {
    let (from, to) = report_range(q.from_date.as_deref(), q.to_date.as_deref())?;
    let group_by = match q.group_by.as_deref() {
        None => GroupBy::User,
        Some(s) => GroupBy::parse(s).ok_or_else(|| {
            bad(
                "invalid_group_by",
                "`group_by` must be user, group, channel_instance, model, day or source",
                "group_by",
            )
        })?,
    };
    parse_source_filter(q.source.as_deref())?;
    let principal = super::audit_routes::resolve_user(&state, q.user.as_deref()).await?;
    let filters = ReportFilters {
        user: None,
        group: q.group,
        channel_instance: q.channel_instance,
        model: q.model,
        source: q.source,
        principal,
    };
    let rows = store::report(&state.pool, from, to, group_by, &filters)
        .await
        .map_err(|_| AdminError::internal())?;
    Ok(Json(ReportResponse {
        from_date: from.to_string(),
        to_date: to.to_string(),
        group_by: match group_by {
            GroupBy::User => "user",
            GroupBy::Group => "group",
            GroupBy::ChannelInstance => "channel_instance",
            GroupBy::Model => "model",
            GroupBy::Day => "day",
            GroupBy::Source => "source",
        },
        rows: rows_response(rows),
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CallsQuery {
    since: Option<String>,
    until: Option<String>,
    user: Option<String>,
    channel_instance: Option<String>,
    model: Option<String>,
    source: Option<String>,
    limit: Option<u32>,
    cursor: Option<String>,
}
strict_page!(CallsQuery);

#[derive(Serialize)]
pub(crate) struct CallResponse {
    id: i64,
    created_at: String,
    /// The caller of the model as a user reference.
    user: serde_json::Value,
    channel_instance: Option<String>,
    conversation_id: Option<String>,
    turn_id: Option<String>,
    agent_run_id: Option<String>,
    source: String,
    via: Option<String>,
    model: String,
    input_tokens: i64,
    cache_creation_tokens: i64,
    cache_read_tokens: i64,
    output_tokens: i64,
    cost_usd: Option<String>,
}

/// `GET /admin/usage/calls[?since=&until=&user=&channel_instance=&model=&source=&limit=&cursor=]`: ledger rows, newest first.
pub async fn calls_route(
    State(state): State<Arc<AdminState>>,
    _: Authed,
    StrictQuery(q): StrictQuery<CallsQuery>,
) -> Result<Json<Page<CallResponse>>, AdminError> {
    let page = q.page().resolve()?;
    let cursor = exactly::<2>(&page.after)?
        .map(|[at, id]| {
            let at = DateTime::parse_from_rfc3339(at).map_err(|_| invalid_cursor())?;
            let id = id.parse::<i64>().map_err(|_| invalid_cursor())?;
            Ok::<_, AdminError>((at.with_timezone(&Utc), id))
        })
        .transpose()?;
    let from = timefmt::instant_param("since", q.since.as_deref())?;
    let to = timefmt::instant_param("until", q.until.as_deref())?;
    if let (Some(f), Some(t)) = (from, to) {
        if f > t {
            return Err(bad("invalid_range", "`since` is after `until`", "since"));
        }
    }
    parse_source_filter(q.source.as_deref())?;
    let user = super::audit_routes::resolve_user(&state, q.user.as_deref()).await?;
    let filters = store::CallsFilters {
        from,
        to,
        user: user.map(|u| u.to_string()),
        channel_instance: q.channel_instance,
        model: q.model,
        source: q.source,
    };
    let result = store::calls(&state.pool, &filters, cursor, page.limit)
        .await
        .map_err(|_| AdminError::internal())?;
    let next_cursor = result.next.map(|(at, id)| {
        encode_cursor(&[
            at.to_rfc3339_opts(SecondsFormat::Micros, true),
            id.to_string(),
        ])
    });
    let users = super::userref::UserRefs::load(
        &state.pool,
        result.rows.iter().map(|r| r.principal).collect(),
    )
    .await?;
    Ok(Json(Page {
        items: result
            .rows
            .into_iter()
            .map(|r| CallResponse {
                id: r.id,
                created_at: timefmt::rfc3339(r.created_at),
                user: users.get(r.principal),
                channel_instance: r.channel_instance_id,
                conversation_id: r.conversation_id.map(|v| v.to_string()),
                turn_id: r.turn_id.map(|v| v.to_string()),
                agent_run_id: r.agent_run_id.map(|v| v.to_string()),
                source: r.source,
                via: r.via,
                model: r.model,
                input_tokens: r.input_tokens,
                cache_creation_tokens: r.cache_creation_tokens,
                cache_read_tokens: r.cache_read_tokens,
                output_tokens: r.output_tokens,
                cost_usd: r.cost_microusd.map(format_usd),
            })
            .collect(),
        next_cursor,
    }))
}

/// The declarations of the budget, usage report and call routes.
pub(crate) fn api() -> Vec<super::openapi::RouteDoc> {
    use super::openapi::doc;
    use super::openapi::schema::*;
    let subject = || {
        one_of(vec![
            obj(vec![("user", string())]),
            obj(vec![("group", string())]),
            obj(vec![("channel_instance", string())]),
        ])
    };
    let put = obj(vec![
        ("subject", subject()),
        ("metric", enum_of(&["tokens", "cost_usd"])),
        ("period", enum_of(&["day", "month"])),
        ("limit", one_of(vec![integer(), string()])),
    ]);
    let source = enum_of(&["turn", "agent", "compaction", "gateway"]);
    vec![
        doc(
            "PUT",
            "/admin/usage/budgets",
            "Set a budget (201 created, 200 replaced).",
            "usage",
        )
        .body(put)
        .ok(201, r("Budget"))
        .ok(200, r("Budget"))
        .errors(&[
            "invalid_subject",
            "invalid_metric",
            "invalid_period",
            "invalid_limit",
            "unpriced_models",
        ]),
        doc(
            "GET",
            "/admin/usage/budgets",
            "List budgets with their spend now.",
            "usage",
        )
        .paged()
        .ok(200, page(r("Budget"))),
        doc(
            "GET",
            "/admin/usage/budgets/:subject_kind/:subject/:metric/:period",
            "One budget with its spend now.",
            "usage",
        )
        .ok(200, r("Budget"))
        .errors(&["invalid_subject_kind", "invalid_metric", "invalid_period"]),
        doc(
            "DELETE",
            "/admin/usage/budgets/:subject_kind/:subject/:metric/:period",
            "Remove a budget (repeatable).",
            "usage",
        )
        .no_content(204)
        .errors(&["invalid_subject_kind", "invalid_metric", "invalid_period"]),
        doc(
            "GET",
            "/admin/usage",
            "The usage report of a UTC date range, grouped.",
            "usage",
        )
        .query(
            "from_date",
            super::openapi::components::date(),
            "First day, YYYY-MM-DD (default: the first of this month).",
        )
        .query(
            "to_date",
            super::openapi::components::date(),
            "Last day, YYYY-MM-DD (default: today).",
        )
        .query(
            "group_by",
            enum_of(&[
                "user",
                "group",
                "channel_instance",
                "model",
                "day",
                "source",
            ]),
            "Grouping key (default `user`).",
        )
        .query("user", string(), "Only this user (username).")
        .query("group", string(), "Only this group.")
        .query("channel_instance", string(), "Only this channel instance.")
        .query("model", string(), "Only this model.")
        .query("source", source.clone(), "Only this source of the call.")
        .ok(200, r("UsageAdminReport"))
        .errors(&[
            "invalid_date",
            "invalid_range",
            "range_too_long",
            "invalid_group_by",
            "invalid_source",
        ]),
        doc(
            "GET",
            "/admin/usage/calls",
            "The individual model calls, newest first.",
            "usage",
        )
        .paged()
        .query(
            "since",
            r("Timestamp"),
            "At or after this instant (RFC 3339).",
        )
        .query("until", r("Timestamp"), "Before this instant (RFC 3339).")
        .query("user", string(), "Only this user (username).")
        .query("channel_instance", string(), "Only this channel instance.")
        .query("model", string(), "Only this model.")
        .query("source", source, "Only this source of the call.")
        .ok(200, page(r("UsageCall")))
        .errors(&["invalid_range", "invalid_source"]),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usd_round_trips_exactly() {
        for (s, micro) in [
            ("25.50", 25_500_000),
            ("25", 25_000_000),
            ("0.000001", 1),
            ("0.5", 500_000),
            ("1234.567891", 1_234_567_891),
        ] {
            assert_eq!(parse_usd_micro(s), Ok(micro), "{s}");
        }
        assert_eq!(format_usd(25_500_000), "25.50");
        assert_eq!(format_usd(1), "0.000001");
        assert_eq!(format_usd(0), "0.00");
        assert_eq!(format_usd(1_234_567_891), "1234.567891");
        assert_eq!(format_usd(500_000), "0.50");
    }

    #[test]
    fn usd_rejects_bad_input() {
        for s in [
            "",
            ".",
            "1.",
            ".5",
            "-1",
            "+1",
            "0",
            "0.0",
            "1e3",
            "1.0000001",
            " 1",
            "1,5",
            "x",
            "99999999999999999999",
        ] {
            assert!(parse_usd_micro(s).is_err(), "{s:?}");
        }
    }

    #[test]
    fn path_subject_maps_the_three_kinds() {
        assert_eq!(
            path_subject("group", "eng".into()).unwrap(),
            BudgetSubject::Group("eng".into())
        );
        for bad in ["", "User", "channel-instance", "principal"] {
            assert!(path_subject(bad, "x".into()).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn subject_wire_needs_exactly_one() {
        let one = |u: Option<&str>, g: Option<&str>, c: Option<&str>| {
            SubjectWire {
                user: u.map(Into::into),
                group: g.map(Into::into),
                channel_instance: c.map(Into::into),
            }
            .into_subject()
        };
        assert!(one(Some("a"), None, None).is_ok());
        assert!(one(None, None, None).is_err());
        assert!(one(Some("a"), Some("b"), None).is_err());
    }

    // ---- docs/ADMIN-API.md field tables vs the serialized responses (the fields are private, so this lives in the crate) ----

    const ADMIN_API: &str = include_str!("../../../../docs/ADMIN-API.md");

    /// The backticked tokens in the first column of the table that follows `heading` (a `### ` line), up to the next `###`.
    fn doc_fields(
        heading: &str,
        table_header: &str,
        nth: usize,
    ) -> std::collections::BTreeSet<String> {
        let at = ADMIN_API
            .find(heading)
            .unwrap_or_else(|| panic!("no heading {heading:?}"));
        let rest = &ADMIN_API[at + heading.len()..];
        let rest = &rest[..rest.find("\n### ").unwrap_or(rest.len())];
        let mut tables = rest.split(table_header).skip(1);
        let table = tables
            .nth(nth)
            .unwrap_or_else(|| panic!("no table {nth} under {heading:?}"));
        let mut out = std::collections::BTreeSet::new();
        for line in table.lines().skip(2).take_while(|l| l.starts_with("| ")) {
            let cell = line[2..].split(" | ").next().unwrap_or("");
            let mut parts = cell.split('`');
            parts.next();
            while let (Some(tok), Some(_)) = (parts.next(), parts.next()) {
                out.insert(tok.to_string());
            }
        }
        out
    }

    fn keys_of<T: Serialize>(v: &T) -> std::collections::BTreeSet<String> {
        serde_json::to_value(v)
            .unwrap()
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect()
    }

    #[test]
    fn the_budget_report_row_and_call_tables_document_the_serialized_keys() {
        let budget = BudgetResponse {
            subject: SubjectWire::of(SubjectKind::User, "u".into()),
            metric: "tokens",
            period: "day",
            limit: serde_json::json!(1),
            spent: serde_json::json!(0),
            unpriced_calls: 0,
            resets_at: String::new(),
        };
        let b = keys_of(&budget);
        assert!(b.len() == 7 && b.contains("resets_at"), "{b:?}");
        assert_eq!(
            doc_fields(
                "### GET /admin/usage/budgets\n",
                "| Field | Type | Meaning |",
                0
            ),
            b,
            "budget table"
        );

        let row = ReportRowResponse {
            key: String::new(),
            tokens: 0,
            input_tokens: 0,
            cache_creation_tokens: 0,
            cache_read_tokens: 0,
            output_tokens: 0,
            cost_usd: String::new(),
            calls: 0,
            unpriced_calls: 0,
        };
        let r = keys_of(&row);
        assert!(r.len() == 9 && r.contains("cost_usd"), "{r:?}");
        assert_eq!(
            doc_fields("### GET /admin/usage\n", "| Field | Type | Meaning |", 0),
            r,
            "usage row table"
        );

        let call = CallResponse {
            id: 0,
            created_at: String::new(),
            user: serde_json::Value::Null,
            channel_instance: None,
            conversation_id: None,
            turn_id: None,
            agent_run_id: None,
            source: String::new(),
            via: None,
            model: String::new(),
            input_tokens: 0,
            cache_creation_tokens: 0,
            cache_read_tokens: 0,
            output_tokens: 0,
            cost_usd: None,
        };
        let c = keys_of(&call);
        assert!(c.len() == 15 && c.contains("agent_run_id"), "{c:?}");
        assert_eq!(
            doc_fields(
                "### GET /admin/usage/calls\n",
                "| Field | Type | Meaning |",
                0
            ),
            c,
            "call table"
        );
    }
}
