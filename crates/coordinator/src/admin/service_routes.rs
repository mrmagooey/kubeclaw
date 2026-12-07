//! `/admin/services` (spec 5.5): operator services (a `shared` service using a named shared secret, or a `per_user` TEMPLATE whose
//! host the operator fixes and each user keys), plus approve / reject / disable and delete for every service including user-created
//! ones. Host, port, path prefix and position are immutable: there is deliberately no update route (spec section 3). Order on every
//! route: auth, grant, request shape, then the store. Mutations write an `authz_audit` row (`verb = 'admin'`) and a structured log.

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::Json;
use kubeclaw_store::service::{self, NewService, ServiceRow, ServiceScope, ServiceStatus};
use kubeclaw_store::service_notice::{self, NoticeOutcome};
use kubeclaw_store::{PrincipalId, StoreError};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

use crate::secrets::lifecycle::{self, LifecycleDeps, LifecycleError};
use crate::secrets::names::{self, NameRefusal};
use crate::secrets::service_spec::{
    parse_auth, parse_service_url, parse_status, scope_str, status_str,
};

use super::error::AdminError;
use super::timefmt;
use super::userref::UserRefs;
use super::strict::{NoBody, AdminPath, NoParams, StrictJson, StrictPage, StrictQuery, strict_page};
use super::pagination::{parse_ts_id, ts_id_key, Page};
use super::access::Authed;
use super::{AdminState};

const UNKNOWN_SECRET: &str = "unknown shared secret";

fn internal() -> AdminError {
    AdminError::internal()
}

/// The refusal of a service name: a malformed one is a 400, every collision a 409.
fn name_refusal_error(r: NameRefusal) -> AdminError {
    let (status, code) = match r {
        NameRefusal::Invalid => (StatusCode::BAD_REQUEST, "invalid_name"),
        _ => (StatusCode::CONFLICT, "service_name_taken"),
    };
    AdminError::new(status, code, r.message()).with_field("name")
}

fn unknown_secret() -> AdminError {
    AdminError::bad_request("unknown_secret", UNKNOWN_SECRET).with_field("secret")
}

#[derive(Serialize)]
pub(crate) struct ServiceView {
    id: Uuid,
    name: String,
    /// The owning user; `null` for an operator service.
    user: serde_json::Value,
    scope: &'static str,
    url: String,
    host: String,
    port: i32,
    path_prefix: String,
    position: serde_json::Value,
    shared_secret: Option<String>,
    status: &'static str,
    origin_channel_instance: Option<String>,
    origin_conversation: Option<String>,
    /// The user that created it (`admin:<uuid>`, `user:<uuid>` in the store); `null` when the creator is not a user.
    created_by: serde_json::Value,
    created_at: String,
    /// Number of user keys bound to this service (always 0 for a `shared` service).
    keys: i64,
}

fn render_url(host: &str, port: i32, path_prefix: &str) -> String {
    if port == 443 {
        format!("https://{host}{path_prefix}")
    } else {
        format!("https://{host}:{port}{path_prefix}")
    }
}

async fn views_of(pool: &PgPool, rows: Vec<ServiceRow>) -> Result<Vec<ServiceView>, AdminError> {
    let fail = |_| AdminError::internal();
    let mut ids: Vec<Uuid> = rows.iter().filter_map(|r| r.owner_user_id).collect();
    ids.extend(rows.iter().filter_map(|r| super::userref::actor_user(&r.created_by)));
    let users = UserRefs::load(pool, ids).await?;
    let service_ids: Vec<String> = rows.iter().map(|r| r.id.to_string()).collect();
    let keys: HashMap<String, i64> = kubeclaw_store::secret_meta::per_user_key_counts(pool, &service_ids)
        .await
        .map_err(fail)?
        .into_iter()
        .collect();
    Ok(rows
        .into_iter()
        .map(|r| ServiceView {
            user: users.opt(r.owner_user_id),
            scope: scope_str(r.scope),
            url: render_url(&r.host, r.port, &r.path_prefix),
            keys: keys.get(&r.id.to_string()).copied().unwrap_or(0),
            status: status_str(r.status),
            created_at: timefmt::rfc3339(r.created_at),
            id: r.id,
            name: r.name,
            host: r.host,
            port: r.port,
            path_prefix: r.path_prefix,
            position: r.position,
            shared_secret: r.shared_secret,
            origin_channel_instance: r.origin_instance,
            origin_conversation: r.origin_conversation,
            created_by: users.actor(Some(&r.created_by)),
        })
        .collect())
}

async fn audit(state: &AdminState, admin: PrincipalId, id: Uuid, reason: &str) {
    let resource = format!("service:{id}");
    if let Err(e) = kubeclaw_store::audit::insert_audit(
        &state.pool,
        admin.0,
        "admin",
        &resource,
        "allow",
        reason,
        Some("admin"),
    )
    .await
    {
        tracing::error!(error = %e, resource = %resource, "writing an admin service audit row failed");
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateServiceRequest {
    name: String,
    url: String,
    auth: String,
    #[serde(default)]
    secret: Option<String>,
    #[serde(default)]
    per_user: bool,
}

/// `POST /admin/services`: an OPERATOR service (owner NULL), `active` at once. Operator services are not subject to the boundary
/// policy's `host_patterns` (operator-trusted) but are https-only, DNS-name-only, and the broker still applies its deny-list.
pub async fn create_service_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
    StrictQuery(_): StrictQuery<NoParams>,
    StrictJson(body): StrictJson<CreateServiceRequest>,
) -> Result<(StatusCode, Json<ServiceView>), AdminError> {
    if body.secret.is_some() == body.per_user {
        return Err(AdminError::bad_request("invalid_secret_mode", "exactly one of secret or per_user is required")
            .with_field("secret"));
    }
    // Both shapes need a managed key (a template's per-user keys, a shared service's named secret); the file backend stores none.
    if state.secrets.backend == crate::secrets::BackendKind::File {
        return Err(AdminError::conflict(
            "backend_cannot_store_keys",
            format!(
                "{}: KUBECLAW_SECRET_BACKEND is `file` (the default); set it to kubernetes or vault",
                crate::secrets::user_services::CANNOT_STORE_KEYS
            ),
        ));
    }
    if let Some(refusal) = names::operator_name_refusal(&state.pool, &state.catalog, &body.name)
        .await
        .map_err(|_| internal())?
    {
        return Err(name_refusal_error(refusal));
    }
    let target = parse_service_url(&body.url)
        .map_err(|m| AdminError::bad_request("invalid_url", m.to_string()).with_field("url"))?;
    let position = parse_auth(&body.auth)
        .map_err(|m| AdminError::bad_request("invalid_auth", m.to_string()).with_field("auth"))?;
    // The DB does not enforce the key shape; a name that is not a legal secret key can never have a secret_meta row.
    if let Some(secret) = &body.secret {
        if !kubeclaw_broker::secrets::is_valid_secret_key(secret) {
            return Err(unknown_secret());
        }
    }
    let scope = if body.per_user {
        ServiceScope::PerUser
    } else {
        ServiceScope::Shared
    };
    let new = NewService {
        name: body.name.clone(),
        owner_user_id: None,
        scope,
        host: target.host,
        port: i32::from(target.port),
        path_prefix: target.path_prefix,
        position: serde_json::to_value(&position).map_err(|_| internal())?,
        shared_secret: body.secret.clone(),
        status: ServiceStatus::Active,
        origin_instance: None,
        origin_conversation: None,
        created_by: format!("admin:{}", principal.0),
    };
    let row = match service::insert_service_locking_secret(&state.pool, &new).await {
        Ok(row) => row,
        Err(StoreError::UnknownSecret) => return Err(unknown_secret()),
        Err(StoreError::Conflict) => return Err(name_refusal_error(NameRefusal::Taken)),
        Err(e) => {
            tracing::error!(error = %e, "inserting an operator service failed");
            return Err(internal());
        }
    };
    let id = row.id;
    let view = views_of(&state.pool, vec![row])
        .await?
        .pop()
        .ok_or_else(internal)?;
    tracing::info!(admin = %principal.0, kind = "service", service = %id, name = %body.name, scope = scope_str(scope), action = "create", "admin service create");
    audit(
        &state,
        principal,
        id,
        &format!("create name={} scope={}", body.name, scope_str(scope)),
    )
    .await;
    Ok((StatusCode::CREATED, Json(view)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ListServicesQuery {
    user: Option<String>,
    #[serde(default)]
    operator: bool,
    status: Option<String>,
    limit: Option<u32>,
    cursor: Option<String>,
}
strict_page!(ListServicesQuery);

/// `GET /admin/services[?user=<username>|operator=true][&status=...]`. 400 for an unknown status or both owner filters; 404 for an
/// unknown username.
pub async fn list_services_route(
    State(state): State<Arc<AdminState>>,
    _: Authed,
    StrictQuery(q): StrictQuery<ListServicesQuery>,
) -> Result<Json<Page<ServiceView>>, AdminError> {
    if q.operator && q.user.is_some() {
        return Err(AdminError::bad_request("conflicting_parameters", "user and operator are mutually exclusive")
            .with_field("operator"));
    }
    let status = match &q.status {
        None => None,
        Some(s) => Some(parse_status(s).ok_or_else(|| {
            AdminError::bad_request("invalid_status", "`status` is not a service status").with_field("status")
        })?),
    };
    let owner_filter: Option<Option<Uuid>> = if q.operator {
        Some(None)
    } else if let Some(username) = &q.user {
        let id: Option<Uuid> = kubeclaw_store::rbac::user_id_by_username(&state.pool, username)
            .await
            .map_err(|_| internal())?;
        Some(Some(id.ok_or_else(|| {
            AdminError::not_found("no such user").with_field("user")
        })?))
    } else {
        None
    };
    let page = q.page().resolve()?;
    let after = parse_ts_id(&page.after)?;
    let rows =
        service::list_services_page(&state.pool, owner_filter, status, page.limit + 1, after)
            .await
            .map_err(|_| internal())?;
    let page = Page::from_probe(rows, page.limit, |r| ts_id_key(r.created_at, r.id));
    let next_cursor = page.next_cursor;
    let items = views_of(&state.pool, page.items).await?;
    Ok(Json(Page { items, next_cursor }))
}

/// `GET /admin/services/:id`: one service (same view as the list rows). 404 unknown.
pub async fn get_service_route(
    State(state): State<Arc<AdminState>>,
    _: Authed,
    AdminPath(id): AdminPath<Uuid>,
    StrictQuery(_): StrictQuery<NoParams>,
) -> Result<Json<ServiceView>, AdminError> {
    let row = service::get_service(&state.pool, id)
        .await
        .map_err(|_| internal())?
        .ok_or_else(|| AdminError::not_found("no such service"))?;
    let view = views_of(&state.pool, vec![row])
        .await?
        .pop()
        .ok_or_else(internal)?;
    Ok(Json(view))
}

/// `DELETE /admin/services/:id`: backend keys first, then the row. 204 done, 404 unknown, 202 `{"status":"deleting"}` when a backend failure left the row
/// `deleting` (the reaper keeps retrying; calling again also retries).
pub async fn delete_service_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
    AdminPath(id): AdminPath<Uuid>,
    StrictQuery(_): StrictQuery<NoParams>,
) -> Result<axum::response::Response, AdminError> {
    let deps = LifecycleDeps {
        pool: state.pool.clone(),
        writer: state.secret_writer.clone(),
    };
    match lifecycle::delete_service(&deps, id).await {
        Ok(()) => {
            tracing::info!(admin = %principal.0, kind = "service", service = %id, action = "delete", "admin service delete");
            audit(&state, principal, id, "delete").await;
            Ok(StatusCode::NO_CONTENT.into_response())
        }
        // Repeating a delete (the row is gone) or deleting an id that never existed: `204`.
        Err(LifecycleError::NotFound) => {
            super::strict::log_absent_delete("DELETE /admin/services/:id", &id.to_string());
            Ok(StatusCode::NO_CONTENT.into_response())
        }
        Err(e @ LifecycleError::Backend(_)) | Err(e @ LifecycleError::Incomplete(_)) => {
            // The row is `deleting` (never minted); the reaper keeps retrying, and calling again retries too.
            tracing::warn!(admin = %principal.0, service = %id, error = %e, "admin service delete incomplete; the reaper will retry");
            let reason = if matches!(e, LifecycleError::Backend(_)) {
                "delete pending (backend unavailable)"
            } else {
                "delete pending (database error after marking deleting)"
            };
            audit(&state, principal, id, reason).await;
            Ok((
                StatusCode::ACCEPTED,
                Json(serde_json::json!({ "status": "deleting" })),
            )
                .into_response())
        }
        Err(e) => {
            // The store failed before the row was marked: nothing changed and nothing will retry, so do not claim `deleting`.
            tracing::error!(admin = %principal.0, service = %id, error = %e, "admin service delete failed; nothing was changed");
            Err(internal())
        }
    }
}

async fn transition(
    state: &Arc<AdminState>,
    principal: PrincipalId,
    id: Uuid,
    from: &[ServiceStatus],
    to: ServiceStatus,
    action: &'static str,
) -> Result<Json<ServiceView>, AdminError> {
    let Some(before) = service::get_service(&state.pool, id)
        .await
        .map_err(|_| internal())?
    else {
        return Err(AdminError::not_found("no such service"));
    };
    // Try `pending` on its own first, so "was this a decision on a pending request?" is answered by the conditional update itself and
    // not by the earlier read (another admin could move the row in between).
    let mut was_pending = false;
    let mut changed = false;
    if from.contains(&ServiceStatus::Pending) {
        changed = service::set_service_status(&state.pool, id, &[ServiceStatus::Pending], to)
            .await
            .map_err(|_| internal())?;
        was_pending = changed;
    }
    if !changed {
        let rest: Vec<ServiceStatus> = from
            .iter()
            .copied()
            .filter(|s| *s != ServiceStatus::Pending)
            .collect();
        if !rest.is_empty() {
            changed = service::set_service_status(&state.pool, id, &rest, to)
                .await
                .map_err(|_| internal())?;
        }
    }
    if !changed {
        return Err(AdminError::conflict(
            "invalid_service_state",
            format!("cannot {action}: the service is {}", status_str(before.status)),
        ));
    }
    let row = service::get_service(&state.pool, id)
        .await
        .map_err(|_| internal())?
        .ok_or_else(|| AdminError::not_found("no such service"))?;
    let view = views_of(&state.pool, vec![row])
        .await?
        .pop()
        .ok_or_else(internal)?;
    // Spec 5.6: a decision on a PENDING request (approve or reject) is told to the user, in the conversation they asked in. Re-enabling
    // a disabled service is not a decision on a request. The decision is already committed and audited below, so a queueing failure is
    // logged and never fails the admin call.
    let outcome = match (was_pending, to) {
        (true, ServiceStatus::Active) => Some(NoticeOutcome::Approved),
        (true, ServiceStatus::Rejected) => Some(NoticeOutcome::Rejected),
        _ => None,
    };
    if let Some(outcome) = outcome {
        if let Err(e) = service_notice::enqueue(&state.pool, id, outcome).await {
            tracing::error!(error = %e, service = %id, "queueing the service decision notice failed");
        }
    }
    tracing::info!(admin = %principal.0, kind = "service", service = %id, name = %before.name, action, "admin service transition");
    audit(
        state,
        principal,
        id,
        &format!(
            "{action} {} -> {}",
            status_str(before.status),
            status_str(to)
        ),
    )
    .await;
    Ok(Json(view))
}

/// `pending | disabled -> active`.
pub async fn approve_service_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
    AdminPath(id): AdminPath<Uuid>,
    StrictQuery(_): StrictQuery<NoParams>,
    _: NoBody,
) -> Result<Json<ServiceView>, AdminError> {
    transition(
        &state,
        principal,
        id,
        &[ServiceStatus::Pending, ServiceStatus::Disabled],
        ServiceStatus::Active,
        "approve",
    )
    .await
}

/// `pending -> rejected`.
pub async fn reject_service_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
    AdminPath(id): AdminPath<Uuid>,
    StrictQuery(_): StrictQuery<NoParams>,
    _: NoBody,
) -> Result<Json<ServiceView>, AdminError> {
    transition(
        &state,
        principal,
        id,
        &[ServiceStatus::Pending],
        ServiceStatus::Rejected,
        "reject",
    )
    .await
}

/// `pending | active -> disabled`.
pub async fn disable_service_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
    AdminPath(id): AdminPath<Uuid>,
    StrictQuery(_): StrictQuery<NoParams>,
    _: NoBody,
) -> Result<Json<ServiceView>, AdminError> {
    transition(
        &state,
        principal,
        id,
        &[ServiceStatus::Pending, ServiceStatus::Active],
        ServiceStatus::Disabled,
        "disable",
    )
    .await
}

/// The declarations of these routes.
pub(crate) fn api() -> Vec<super::openapi::RouteDoc> {
    use super::openapi::doc;
    use super::openapi::schema::*;
    let create = obj_opt(
        vec![("name", string()), ("url", string()), ("auth", string())],
        vec![("secret", nullable(string())), ("per_user", boolean())],
    );
    vec![
        doc("GET", "/admin/services", "List services (operator and user-created), newest first.", "services")
            .paged()
            .query("user", string(), "Only services owned by this user (username); excludes `operator`.")
            .query("operator", boolean(), "Only operator services (no owner); excludes `user`.")
            .query("status", enum_of(&["pending", "active", "rejected", "disabled", "deleting"]), "Only services in this status.")
            .ok(200, page(r("Service")))
            .errors(&["conflicting_parameters"]),
        doc("POST", "/admin/services", "Create an operator service, active at once.", "services")
            .body(create)
            .ok(201, r("Service"))
            .errors(&["invalid_secret_mode", "backend_cannot_store_keys", "invalid_name", "service_name_taken", "invalid_url", "invalid_auth", "unknown_secret"]),
        doc("GET", "/admin/services/:id", "One service.", "services").ok(200, r("Service")),
        doc("DELETE", "/admin/services/:id", "Delete a service (repeatable; 202 when a backend failure left it for the reaper).", "services")
            .no_content(204)
            .ok(202, obj(vec![("status", constant("deleting"))])),
        doc("POST", "/admin/services/:id/approve", "Approve a pending or disabled service.", "services").ok(200, r("Service")).errors(&["invalid_service_state"]),
        doc("POST", "/admin/services/:id/reject", "Reject a pending service.", "services").ok(200, r("Service")).errors(&["invalid_service_state"]),
        doc("POST", "/admin/services/:id/disable", "Disable a pending or active service.", "services").ok(200, r("Service")).errors(&["invalid_service_state"]),
    ]
}
