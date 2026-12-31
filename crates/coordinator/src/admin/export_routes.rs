//! The user and operator routes of the run file exports (docs/specs/2026-12-30-v2-run-file-export.md 8.7, 8.8).
//!
//! * User (`Authenticated`, session or API key; the owner of the export only): `GET /v1/exports` (newest first, `ready` and within
//!   retention), `GET /v1/exports/:id`, `GET /v1/exports/:id/content`. Another user's id, an unknown id, an id that is not a UUID and a
//!   row that is not readable are the one `404`. Users have no delete, and delegated access grants never reach exports.
//! * Operator (`admin:exports`): `GET /admin/exports` (every status by default), `GET /admin/exports/:id`,
//!   `GET /admin/exports/:id/content` (`ready` only) with `read`, and `DELETE /admin/exports/:id` with `admin` (the row goes to
//!   `erasing`; a repeated or unknown id is `204` too).
//!
//! The two content routes are merged outside the request timeout and stream through `export::serve::response`, the one streaming path
//! the gateway uses too: resolve, read permit (`429` + `Retry-After: 1`), the audit allow row (fail closed: no row, no bytes), then
//! GetObject and the verified stream (`502 bad_gateway` before the first byte).

use std::sync::Arc;

use axum::extract::State;
use axum::http::{Method, StatusCode};
use axum::response::Response;
use axum::Json;
use chrono::Utc;
use kubeclaw_store::audit::{self, AuditInsert};
use kubeclaw_store::run_export::{self, Anchor, ExportRow, ListFilter, Order, States, READABLE};
use kubeclaw_store::PrincipalId;
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use super::access::{Access, AdminRoutes, Authed};
use super::error::AdminError;
use super::pagination::{parse_ts_id, ts_id_key, Page, PageQuery};
use super::strict::{strict_page, AdminPath, NoParams, StrictPage, StrictQuery};
use super::userref::UserRefs;
use super::{audit_routes, AdminState};
use crate::export::{serve, Exports};

/// Session or API key; the caller's own exports only (the handlers enforce both).
const USER: Access = Access::Authenticated {
    handler_enforced: Some("session or API key; own exports only"),
};
/// The operator resource: `read` lists and reads, `admin` deletes.
const RESOURCE: &str = "admin:exports";
const UNKNOWN: &str = "no such export";

/// The list, item and delete routes (inside the request timeout).
pub(crate) fn routes() -> AdminRoutes {
    AdminRoutes::new()
        .get("/v1/exports", user_list_route, USER)
        .get("/v1/exports/:id", user_item_route, USER)
        .get("/admin/exports", admin_list_route, Access::read(RESOURCE))
        .get(
            "/admin/exports/:id",
            admin_item_route,
            Access::read(RESOURCE),
        )
        .delete(
            "/admin/exports/:id",
            admin_delete_route,
            Access::admin(RESOURCE),
        )
}

/// The two content routes, merged outside the request timeout.
pub(crate) fn stream_routes() -> AdminRoutes {
    AdminRoutes::new()
        .get("/v1/exports/:id/content", user_content_route, USER)
        .get(
            "/admin/exports/:id/content",
            admin_content_route,
            Access::read(RESOURCE),
        )
}

fn internal(what: &'static str) -> impl FnOnce(anyhow::Error) -> AdminError {
    move |e| {
        tracing::error!(error = ?e, "{what}");
        AdminError::internal()
    }
}

fn unknown() -> AdminError {
    AdminError::not_found(UNKNOWN)
}

/// The caller of a user route: the anonymous principal owns no exports and is refused outright.
#[allow(clippy::result_large_err)]
fn owner(authed: &Authed) -> Result<PrincipalId, AdminError> {
    if authed.principal.0 == kubeclaw_store::ANONYMOUS_PRINCIPAL {
        return Err(AdminError::unauthorized());
    }
    Ok(authed.principal)
}

// ---------------------------------------------------------------------------------------------------------------------------------
// Items

fn anchor_json(row: &ExportRow) -> Value {
    serde_json::to_value(&row.anchor).unwrap_or(Value::Null)
}

/// The item of the user routes: the gateway's item plus `anchor` and `capability`.
fn user_item(row: &ExportRow) -> Value {
    let mut v = serve::item_json(row);
    v["anchor"] = anchor_json(row);
    v["capability"] = json!(row.capability);
    v
}

/// The item of the operator routes: the user item plus `status` and the owning `user`.
fn admin_item(row: &ExportRow, users: &UserRefs) -> Value {
    let mut v = user_item(row);
    v["status"] = json!(row.state);
    v["user"] = users.get(row.principal);
    v
}

async fn admin_items(state: &AdminState, rows: Vec<ExportRow>) -> Result<Vec<Value>, AdminError> {
    let users = UserRefs::load(&state.pool, rows.iter().map(|r| r.principal).collect()).await?;
    Ok(rows.iter().map(|r| admin_item(r, &users)).collect())
}

// ---------------------------------------------------------------------------------------------------------------------------------
// Lists

/// The filters the user and operator lists share, validated: `task` and `run` are UUIDs (`400 invalid_task` / `invalid_run`).
struct Filters {
    anchor: Option<Anchor>,
    run: Option<Uuid>,
    /// `task` and `turn` together name two anchors: nothing matches.
    empty: bool,
}

#[allow(clippy::result_large_err)]
fn uuid_filter(
    code: &'static str,
    field: &'static str,
    raw: Option<&str>,
) -> Result<Option<Uuid>, AdminError> {
    raw.map(|s| {
        Uuid::parse_str(s).map_err(|_| {
            AdminError::bad_request(code, format!("`{field}` is not an id")).with_field(field)
        })
    })
    .transpose()
}

#[allow(clippy::result_large_err)]
fn filters(
    task: Option<&str>,
    run: Option<&str>,
    turn: Option<&str>,
) -> Result<Filters, AdminError> {
    let task = uuid_filter("invalid_task", "task", task)?;
    let run = uuid_filter("invalid_run", "run", run)?;
    let anchor = match (task, turn) {
        (Some(t), None) => Some(Anchor::Task(t)),
        (None, Some(t)) => Some(Anchor::Turn(t.to_string())),
        _ => None,
    };
    Ok(Filters {
        anchor,
        run,
        empty: task.is_some() && turn.is_some(),
    })
}

/// One page of `filter`, newest first, with the keyset cursor.
async fn page_of(
    state: &AdminState,
    exports: &Exports,
    filter: &ListFilter,
    query: &PageQuery,
) -> Result<Page<ExportRow>, AdminError> {
    let page = query.resolve()?;
    let after = parse_ts_id(&page.after)?;
    let rows = run_export::list(
        &state.pool,
        filter,
        Order::NewestFirst,
        after,
        page.limit + 1,
        exports.config.retain,
    )
    .await
    .map_err(internal("listing exports failed"))?;
    Ok(Page::from_probe(rows, page.limit, |r| {
        ts_id_key(r.created_at, r.id)
    }))
}

fn empty_page() -> Page<Value> {
    Page {
        items: Vec::new(),
        next_cursor: None,
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct UserListQuery {
    limit: Option<u32>,
    cursor: Option<String>,
    task: Option<String>,
    run: Option<String>,
    turn: Option<String>,
}
strict_page!(UserListQuery);

/// `GET /v1/exports[?task=&run=&turn=&limit=&cursor=]`: the caller's own readable exports, newest first.
async fn user_list_route(
    State(state): State<Arc<AdminState>>,
    authed: Authed,
    StrictQuery(q): StrictQuery<UserListQuery>,
) -> Result<Json<Page<Value>>, AdminError> {
    let principal = owner(&authed)?;
    let f = filters(q.task.as_deref(), q.run.as_deref(), q.turn.as_deref())?;
    let query = q.page();
    query.resolve()?;
    let Some(exports) = state.exports.as_ref().filter(|_| !f.empty) else {
        return Ok(Json(empty_page()));
    };
    let filter = ListFilter {
        principal: Some(principal.0),
        anchor: f.anchor,
        capability: None,
        run: f.run,
        states: READABLE,
    };
    let page = page_of(&state, exports, &filter, &query).await?;
    Ok(Json(page.map(|r| user_item(&r))))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AdminListQuery {
    limit: Option<u32>,
    cursor: Option<String>,
    user: Option<String>,
    task: Option<String>,
    run: Option<String>,
    turn: Option<String>,
    capability: Option<String>,
    status: Option<String>,
}
strict_page!(AdminListQuery);

#[allow(clippy::result_large_err)]
fn status_filter(raw: Option<&str>) -> Result<States, AdminError> {
    Ok(match raw {
        None => States::All,
        Some("uploading") => States::Only(&["uploading"]),
        Some("ready") => States::Only(&["ready"]),
        Some("erasing") => States::Only(&["erasing"]),
        Some(_) => {
            return Err(AdminError::bad_request(
                "invalid_status",
                "`status` must be one of uploading, ready, erasing",
            )
            .with_field("status"))
        }
    })
}

/// `GET /admin/exports[?user=&task=&run=&turn=&capability=&status=&limit=&cursor=]`: every export, newest first; every status unless
/// `status` narrows it.
async fn admin_list_route(
    State(state): State<Arc<AdminState>>,
    _: Authed,
    StrictQuery(q): StrictQuery<AdminListQuery>,
) -> Result<Json<Page<Value>>, AdminError> {
    let f = filters(q.task.as_deref(), q.run.as_deref(), q.turn.as_deref())?;
    let states = status_filter(q.status.as_deref())?;
    let query = q.page();
    query.resolve()?;
    let user = audit_routes::resolve_user(&state, q.user.as_deref()).await?;
    let Some(exports) = state.exports.as_ref().filter(|_| !f.empty) else {
        return Ok(Json(empty_page()));
    };
    let filter = ListFilter {
        principal: user,
        anchor: f.anchor,
        capability: q.capability,
        run: f.run,
        states,
    };
    let page = page_of(&state, exports, &filter, &query).await?;
    let items = admin_items(&state, page.items).await?;
    Ok(Json(Page {
        items,
        next_cursor: page.next_cursor,
    }))
}

// ---------------------------------------------------------------------------------------------------------------------------------
// Items and content

/// The row of `id` as stored, with the retention computed; `None` for anything else.
async fn row_of(
    state: &AdminState,
    id: Uuid,
) -> Result<Option<(ExportRow, Arc<Exports>)>, AdminError> {
    let Some(exports) = state.exports.clone() else {
        return Ok(None);
    };
    let row = run_export::get(&state.pool, id, exports.config.retain)
        .await
        .map_err(internal("reading an export failed"))?;
    Ok(row.map(|r| (r, exports)))
}

/// Whether a row can be read: `ready` and within its retention (the sweep has not reached it yet).
fn readable(row: &ExportRow) -> bool {
    row.state == "ready" && !row.expires_at.is_some_and(|t| t <= Utc::now())
}

/// The caller's own readable row, or the one `404`.
async fn own_readable(
    state: &AdminState,
    owner: PrincipalId,
    id: Uuid,
) -> Result<(ExportRow, Arc<Exports>), AdminError> {
    match row_of(state, id).await? {
        Some((row, exports)) if row.principal == owner.0 && readable(&row) => Ok((row, exports)),
        _ => Err(unknown()),
    }
}

async fn user_item_route(
    State(state): State<Arc<AdminState>>,
    authed: Authed,
    AdminPath(id): AdminPath<Uuid>,
    _: StrictQuery<NoParams>,
) -> Result<Json<Value>, AdminError> {
    let principal = owner(&authed)?;
    let (row, _) = own_readable(&state, principal, id).await?;
    Ok(Json(user_item(&row)))
}

async fn admin_item_route(
    State(state): State<Arc<AdminState>>,
    _: Authed,
    AdminPath(id): AdminPath<Uuid>,
    _q: StrictQuery<NoParams>,
) -> Result<Json<Value>, AdminError> {
    let (row, _) = row_of(&state, id).await?.ok_or_else(unknown)?;
    let mut items = admin_items(&state, vec![row]).await?;
    Ok(Json(items.remove(0)))
}

/// One export audit row (`read` or `delete`), detail `{anchor, owner}`; paths never reach the audit.
async fn audit_row(
    state: &AdminState,
    principal: PrincipalId,
    via: &str,
    verb: &str,
    row: &ExportRow,
) -> Result<(), AdminError> {
    let detail = json!({"anchor": row.anchor, "owner": row.principal}).to_string();
    audit::insert_audit_full(
        &state.pool,
        &AuditInsert {
            principal: principal.0,
            verb,
            resource: &format!("export:{}", row.id),
            verdict: "allow",
            reason: &detail,
            via: Some(via),
            rationale: None,
            agent_run: None,
        },
    )
    .await
    .map_err(internal(
        "writing an export audit row failed; failing closed",
    ))
}

/// The bytes of `row` for `principal` through `via` (`user` or `admin`): the read permit, the audit allow row, the verified stream.
async fn content(
    state: &AdminState,
    principal: PrincipalId,
    via: &'static str,
    (row, exports): (ExportRow, Arc<Exports>),
) -> Result<Response, AdminError> {
    let Some(expected) = serve::Expected::of(&row, via) else {
        tracing::error!(export = %row.id, "a ready export has no digest");
        return Err(AdminError::internal());
    };
    // Keyed by the person, not the route: reading as a user and as an operator shares the two slots of spec 8.8.
    let Some(permit) = exports.try_read(&format!("principal:{}", principal.0)) else {
        return Err(AdminError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
            "too many export reads are open",
        )
        .with_retry_after(1));
    };
    audit_row(state, principal, via, "read", &row).await?;
    serve::response(&exports, &row, expected, permit)
        .await
        .ok_or_else(|| {
            AdminError::new(
                StatusCode::BAD_GATEWAY,
                "bad_gateway",
                "the export storage did not answer",
            )
        })
}

/// `GET` only: axum routes `HEAD` to a `get` handler, and a `HEAD` must neither take a read permit nor write a read audit row.
#[allow(clippy::result_large_err)]
fn refuse_head(method: &Method) -> Result<(), AdminError> {
    if method == Method::HEAD {
        return Err(AdminError::new(
            StatusCode::METHOD_NOT_ALLOWED,
            "method_not_allowed",
            "an export is read with GET",
        ));
    }
    Ok(())
}

async fn user_content_route(
    State(state): State<Arc<AdminState>>,
    method: Method,
    authed: Authed,
    AdminPath(id): AdminPath<Uuid>,
    _: StrictQuery<NoParams>,
) -> Result<Response, AdminError> {
    refuse_head(&method)?;
    let principal = owner(&authed)?;
    let found = own_readable(&state, principal, id).await?;
    content(&state, principal, "user", found).await
}

async fn admin_content_route(
    State(state): State<Arc<AdminState>>,
    method: Method,
    Authed { principal, .. }: Authed,
    AdminPath(id): AdminPath<Uuid>,
    _: StrictQuery<NoParams>,
) -> Result<Response, AdminError> {
    refuse_head(&method)?;
    let found = row_of(&state, id)
        .await?
        .filter(|(row, _)| readable(row))
        .ok_or_else(unknown)?;
    content(&state, principal, "admin", found).await
}

/// `DELETE /admin/exports/:id`: `204`. A row that is not yet `erasing` is audited (fail closed) and marked; one already `erasing`, one
/// that is gone and an id that never existed are `204` without a mark (the row is deleted after the sweep, so they cannot be told apart).
async fn admin_delete_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
    AdminPath(id): AdminPath<Uuid>,
    _: StrictQuery<NoParams>,
) -> Result<StatusCode, AdminError> {
    let retain = state
        .exports
        .as_ref()
        .map_or(std::time::Duration::ZERO, |e| e.config.retain);
    let row = run_export::get(&state.pool, id, retain)
        .await
        .map_err(internal("reading an export failed"))?;
    if let Some(row) = row.filter(|r| r.state != "erasing") {
        audit_row(&state, principal, "admin", "delete", &row).await?;
        run_export::mark_erasing(&state.pool, row.id)
            .await
            .map_err(internal("marking an export failed"))?;
    }
    Ok(StatusCode::NO_CONTENT)
}

// ---------------------------------------------------------------------------------------------------------------------------------
// OpenAPI

/// The declarations of the user and operator export routes.
pub(crate) fn api() -> Vec<super::openapi::RouteDoc> {
    use super::openapi::doc;
    use super::openapi::schema::*;
    let user_list = |d: super::openapi::RouteDoc| {
        d.query("task", uuid(), "Only exports of this task.")
            .query(
                "run",
                uuid(),
                "Only exports whose call was made by this run.",
            )
            .query("turn", string(), "Only exports of this chat turn.")
    };
    vec![
        user_list(doc("GET", "/v1/exports", "The caller's own readable exports, newest first.", "exports"))
            .paged()
            .ok(200, page(r("ExportItem"))),
        doc("GET", "/v1/exports/:id", "One of the caller's own readable exports (metadata).", "exports")
            .ok(200, r("ExportItem")),
        doc("GET", "/v1/exports/:id/content", "The bytes of one of the caller's own exports, verified as they stream.", "exports")
            .ok_binary(200)
            .errors(&["rate_limited", "bad_gateway"]),
        user_list(doc("GET", "/admin/exports", "Every export, newest first (every status unless `status` narrows it).", "exports"))
            .query("user", string(), "Only exports of this user (username).")
            .query("capability", string(), "Only exports owned by this capability.")
            .query("status", enum_of(&["uploading", "ready", "erasing"]), "Only exports in this status.")
            .paged()
            .ok(200, page(r("AdminExport")))
            .errors(&["invalid_task", "invalid_run", "invalid_status"]),
        doc("GET", "/admin/exports/:id", "One export, any status (metadata).", "exports")
            .ok(200, r("AdminExport")),
        doc("GET", "/admin/exports/:id/content", "The bytes of one `ready` export, verified as they stream.", "exports")
            .ok_binary(200)
            .errors(&["rate_limited", "bad_gateway"]),
        doc("DELETE", "/admin/exports/:id", "Delete an export: it goes to `erasing` and the sweep deletes its object (204, also for a repeated or unknown id).", "exports")
            .no_content(204),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_parse_ids_and_exclude_two_anchors() {
        let id = Uuid::new_v4().to_string();
        let f = filters(Some(&id), None, None).unwrap();
        assert!(matches!(f.anchor, Some(Anchor::Task(_))) && !f.empty);
        let f = filters(None, Some(&id), Some("t1")).unwrap();
        assert!(f.run.is_some() && matches!(f.anchor, Some(Anchor::Turn(_))));
        assert!(filters(Some(&id), None, Some("t1")).unwrap().empty);
        assert_eq!(
            filters(Some("x"), None, None).err().unwrap().code,
            "invalid_task"
        );
        assert_eq!(
            filters(None, Some("x"), None).err().unwrap().code,
            "invalid_run"
        );
    }

    #[test]
    fn status_filter_table() {
        assert_eq!(status_filter(None).unwrap(), States::All);
        assert_eq!(
            status_filter(Some("ready")).unwrap(),
            States::Only(&["ready"])
        );
        assert_eq!(
            status_filter(Some("state")).err().unwrap().code,
            "invalid_status"
        );
    }
}
