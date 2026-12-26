//! `GET /admin/egress-events` (docs/specs/2026-12-09-v2-egress-visibility.md V7): the denied or failed outbound attempts the broker
//! reported, aggregated per (source, scope, entry, dest, reason). Grant kind `admin:audit` (read), the same as the authorization audit:
//! the rows say what a user's tools tried to reach. Rows with no user (`scope` `unattributed` or `workload:<id>`, events that arrived
//! before their job was registered or that named no user) are returned too; the route is admin-only, so no other caller can see them.
//!
//! Newest id first, keyset-paginated on `id`; filters `user` (a user id or a username), `turn`, `tool`, `reason`, `source`, `since`
//! (RFC 3339, compared with `last_seen`).

use std::sync::Arc;

use axum::extract::State;
use axum::Json;
use kubeclaw_broker::egress_report::Reason as EgressReason;
use kubeclaw_store::egress;
use serde::{Deserialize, Serialize};

use super::access::Authed;
use super::error::AdminError;
use super::pagination::{exactly, invalid_cursor, Page};
use super::strict::{strict_page, StrictPage, StrictQuery};
use super::AdminState;

/// The reasons the broker reports (spec V1) plus `other` (the fold row's reason); `reason` outside this set is refused.
fn reasons() -> Vec<&'static str> {
    EgressReason::ALL
        .iter()
        .map(|r| r.as_str())
        .chain(["other"])
        .collect()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ListEgressQuery {
    user: Option<String>,
    turn: Option<String>,
    tool: Option<String>,
    reason: Option<String>,
    source: Option<String>,
    since: Option<String>,
    limit: Option<u32>,
    cursor: Option<String>,
}
strict_page!(ListEgressQuery);

#[derive(Serialize)]
pub(crate) struct EgressEventResponse {
    id: i64,
    source: String,
    scope: String,
    entry: String,
    dest: String,
    reason: String,
    workload: Option<String>,
    /// The user as a user reference (`principal` is a removed key name, API convention 8); `null` for an unattributed row.
    user: serde_json::Value,
    job_id: Option<String>,
    turn_id: Option<String>,
    call_id: Option<String>,
    tool: Option<String>,
    task_id: Option<String>,
    agent_run_id: Option<String>,
    count: i64,
    first_seen: String,
    last_seen: String,
}

impl From<egress::EventRow> for EgressEventResponse {
    fn from(r: egress::EventRow) -> Self {
        EgressEventResponse {
            id: r.id,
            source: r.source,
            scope: r.scope,
            entry: r.entry,
            dest: r.dest,
            reason: r.reason,
            workload: r.workload,
            user: super::userref::joined(
                r.principal,
                r.principal_username.as_deref(),
                r.principal_integration,
            ),
            job_id: r.job_id.map(|v| v.to_string()),
            turn_id: r.turn_id,
            call_id: r.call_id,
            tool: r.tool,
            task_id: r.task_id.map(|v| v.to_string()),
            agent_run_id: r.agent_run_id.map(|v| v.to_string()),
            count: r.count,
            first_seen: super::timefmt::rfc3339(r.first_seen),
            last_seen: super::timefmt::rfc3339(r.last_seen),
        }
    }
}

/// `GET /admin/egress-events[?user=&turn=&tool=&reason=&source=&since=&limit=&cursor=]`. Order: auth and grant (the access layer),
/// request shape (`reason`, `source`, `limit`, `cursor`, `since`), `user` resolution (404 when a username is unknown), the query.
pub async fn list_egress_events_route(
    State(state): State<Arc<AdminState>>,
    _: Authed,
    StrictQuery(q): StrictQuery<ListEgressQuery>,
) -> Result<Json<Page<EgressEventResponse>>, AdminError> {
    if let Some(r) = q.reason.as_deref() {
        if !reasons().contains(&r) {
            return Err(AdminError::bad_request(
                "invalid_reason",
                "reason is not one of the broker's egress reasons",
            )
            .with_field("reason"));
        }
    }
    if let Some(s) = q.source.as_deref() {
        if !matches!(s, "broker" | "cni") {
            return Err(AdminError::bad_request(
                "invalid_source",
                "source must be \"broker\" or \"cni\"",
            )
            .with_field("source"));
        }
    }
    let page = q.page().resolve()?;
    let before_id = exactly::<1>(&page.after)?
        .map(|[id]| id.parse::<i64>().map_err(|_| invalid_cursor()))
        .transpose()?;
    let since = super::audit_routes::parse_ts("since", q.since.as_deref())?;
    let principal = match q.user.as_deref() {
        Some(u) => match uuid::Uuid::parse_str(u) {
            Ok(id) => Some(id),
            Err(_) => super::audit_routes::resolve_user(&state, Some(u)).await?,
        },
        None => None,
    };
    let filters = egress::ListFilters {
        principal,
        turn: q.turn,
        tool: q.tool,
        reason: q.reason,
        source: q.source,
        since,
    };
    let rows = egress::list(&state.pool, &filters, before_id, page.limit + 1)
        .await
        .map_err(|_| AdminError::internal())?;
    let rows: Vec<EgressEventResponse> = rows.into_iter().map(EgressEventResponse::from).collect();
    Ok(Json(Page::from_probe(rows, page.limit, |r| {
        vec![r.id.to_string()]
    })))
}

/// The declaration of the egress event list route.
pub(crate) fn api() -> Vec<super::openapi::RouteDoc> {
    use super::openapi::doc;
    use super::openapi::schema::*;
    vec![doc(
        "GET",
        "/admin/egress-events",
        "List the outbound attempts the broker refused or that failed, newest first.",
        "audit",
    )
    .paged()
    .query(
        "user",
        string(),
        "Only rows of this user (a user id or a username).",
    )
    .query("turn", string(), "Only rows of this turn.")
    .query("tool", string(), "Only rows of this tool.")
    .query("reason", enum_of(&reasons()), "Only rows with this reason.")
    .query(
        "source",
        enum_of(&["broker", "cni"]),
        "Only rows from this source.",
    )
    .query(
        "since",
        r("Timestamp"),
        "Only rows last seen at or after this instant (RFC 3339).",
    )
    .ok(200, page(r("EgressEvent")))
    .errors(&["invalid_reason", "invalid_source"])]
}

#[cfg(test)]
mod reason_filter_tests {
    #[test]
    fn the_reason_filter_accepts_the_scope_reasons() {
        let all = super::reasons();
        for r in ["out_of_scope", "path_not_allowed", "other"] {
            assert!(all.contains(&r), "{r}: {all:?}");
        }
        // Every reason the coordinator stores, then `other`; a new reason is added to the list, not to this count.
        assert_eq!(all.len(), super::EgressReason::ALL.len() + 1);
        for r in ["job_ended", "job_unknown", "peer_mismatch"] {
            assert!(all.contains(&r), "{r}: {all:?}");
        }
    }
}
