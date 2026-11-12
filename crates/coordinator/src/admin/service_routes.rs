//! `/admin/services` (spec 5.5): operator services (a `shared` service using a named shared secret, or a `per_user` TEMPLATE whose
//! host the operator fixes and each user keys), plus approve / reject / disable and delete for every service including user-created
//! ones. Host, port, path prefix and position are immutable: there is deliberately no update route (spec section 3). Order on every
//! route: auth, grant, request shape, then the store. Mutations write an `authz_audit` row (`verb = 'admin'`) and a structured log.

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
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
use super::pagination::{parse_ts_id, ts_id_key, AdminQuery, Page, PageQuery};
use super::{authenticated_principal, require_admin_grant, AdminJson, AdminState};
use kubeclaw_policy::Verb;

const GRANT: &str = "admin:services";
const UNKNOWN_SECRET: &str = "unknown shared secret";

fn no_body(status: StatusCode) -> AdminError {
    AdminError::from(status)
}

fn internal() -> AdminError {
    no_body(StatusCode::INTERNAL_SERVER_ERROR)
}

#[derive(Serialize)]
pub(crate) struct ServiceView {
    id: Uuid,
    name: String,
    /// Username of the owner; `null` for an operator service (or an owner whose user no longer exists).
    username: Option<String>,
    /// UUID of the owning user; `null` for an operator service.
    user_id: Option<Uuid>,
    scope: &'static str,
    url: String,
    host: String,
    port: i32,
    path_prefix: String,
    position: serde_json::Value,
    shared_secret: Option<String>,
    status: &'static str,
    origin_instance: Option<String>,
    origin_conversation: Option<String>,
    created_by: String,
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
    let fail = |_| StatusCode::INTERNAL_SERVER_ERROR;
    let owners: Vec<Uuid> = rows.iter().filter_map(|r| r.owner_user_id).collect();
    let names: HashMap<Uuid, String> = sqlx::query_as::<_, (Uuid, String)>(
        r#"SELECT id, username FROM "user" WHERE id = ANY($1)"#,
    )
    .bind(&owners)
    .fetch_all(pool)
    .await
    .map_err(fail)?
    .into_iter()
    .collect();
    let service_ids: Vec<String> = rows.iter().map(|r| r.id.to_string()).collect();
    let keys: HashMap<String, i64> = sqlx::query_as::<_, (String, i64)>(
        "SELECT key, count(*) FROM secret_meta WHERE owner_user_id IS NOT NULL AND key = ANY($1) GROUP BY key",
    )
    .bind(&service_ids)
    .fetch_all(pool)
    .await
    .map_err(fail)?
    .into_iter()
    .collect();
    Ok(rows
        .into_iter()
        .map(|r| ServiceView {
            username: r.owner_user_id.and_then(|o| names.get(&o).cloned()),
            user_id: r.owner_user_id,
            scope: scope_str(r.scope),
            url: render_url(&r.host, r.port, &r.path_prefix),
            keys: keys.get(&r.id.to_string()).copied().unwrap_or(0),
            status: status_str(r.status),
            created_at: r.created_at.to_rfc3339(),
            id: r.id,
            name: r.name,
            host: r.host,
            port: r.port,
            path_prefix: r.path_prefix,
            position: r.position,
            shared_secret: r.shared_secret,
            origin_instance: r.origin_instance,
            origin_conversation: r.origin_conversation,
            created_by: r.created_by,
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
    headers: HeaderMap,
    AdminJson(body): AdminJson<CreateServiceRequest>,
) -> Result<(StatusCode, Json<ServiceView>), AdminError> {
    let principal = authenticated_principal(&state, &headers).await?;
    require_admin_grant(state.policy.as_ref(), principal, GRANT, Verb::Admin).await?;
    if body.secret.is_some() == body.per_user {
        return Err((
            StatusCode::BAD_REQUEST,
            "exactly one of secret or per_user is required".to_string(),
        )
            .into());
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
        return Err((refusal.status(), refusal.message().to_string()).into());
    }
    let target =
        parse_service_url(&body.url).map_err(|m| (StatusCode::BAD_REQUEST, m.to_string()))?;
    let position = parse_auth(&body.auth).map_err(|m| (StatusCode::BAD_REQUEST, m.to_string()))?;
    // The DB does not enforce the key shape; a name that is not a legal secret key can never have a secret_meta row.
    if let Some(secret) = &body.secret {
        if !kubeclaw_broker::secrets::is_valid_secret_key(secret) {
            return Err((StatusCode::BAD_REQUEST, UNKNOWN_SECRET.to_string()).into());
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
        Err(StoreError::UnknownSecret) => {
            return Err((StatusCode::BAD_REQUEST, UNKNOWN_SECRET.to_string()).into())
        }
        Err(StoreError::Conflict) => {
            return Err((
                StatusCode::CONFLICT,
                NameRefusal::Taken.message().to_string(),
            )
                .into())
        }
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
pub(crate) struct ListServicesQuery {
    user: Option<String>,
    #[serde(default)]
    operator: bool,
    status: Option<String>,
}

/// `GET /admin/services[?user=<username>|operator=true][&status=...]`. 400 for an unknown status or both owner filters; 404 for an
/// unknown username.
pub async fn list_services_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    AdminQuery(q): AdminQuery<ListServicesQuery>,
    AdminQuery(page): AdminQuery<PageQuery>,
) -> Result<Json<Page<ServiceView>>, AdminError> {
    let principal = authenticated_principal(&state, &headers).await?;
    require_admin_grant(state.policy.as_ref(), principal, GRANT, Verb::Read).await?;
    if q.operator && q.user.is_some() {
        return Err((
            StatusCode::BAD_REQUEST,
            "user and operator are mutually exclusive".to_string(),
        )
            .into());
    }
    let status = match &q.status {
        None => None,
        Some(s) => Some(parse_status(s).ok_or_else(|| {
            (
                StatusCode::BAD_REQUEST,
                format!("{s:?} is not a service status"),
            )
        })?),
    };
    let owner_filter: Option<Option<Uuid>> = if q.operator {
        Some(None)
    } else if let Some(username) = &q.user {
        let id: Option<Uuid> = sqlx::query_scalar(r#"SELECT id FROM "user" WHERE username = $1"#)
            .bind(username)
            .fetch_optional(&state.pool)
            .await
            .map_err(|_| internal())?;
        Some(Some(id.ok_or_else(|| {
            AdminError::not_found(format!("no user named `{username}`")).with_field("user")
        })?))
    } else {
        None
    };
    let page = page.resolve()?;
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
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<ServiceView>, AdminError> {
    let principal = authenticated_principal(&state, &headers).await?;
    require_admin_grant(state.policy.as_ref(), principal, GRANT, Verb::Read).await?;
    let row = service::get_service(&state.pool, id)
        .await
        .map_err(|_| internal())?
        .ok_or_else(|| AdminError::not_found(format!("no service with id `{id}`")))?;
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
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<axum::response::Response, AdminError> {
    let principal = authenticated_principal(&state, &headers).await?;
    require_admin_grant(state.policy.as_ref(), principal, GRANT, Verb::Admin).await?;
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
        Err(LifecycleError::NotFound) => {
            Err(AdminError::not_found(format!("no service with id `{id}`")))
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
    headers: &HeaderMap,
    id: Uuid,
    from: &[ServiceStatus],
    to: ServiceStatus,
    action: &'static str,
) -> Result<Json<ServiceView>, AdminError> {
    let principal = authenticated_principal(state, headers).await?;
    require_admin_grant(state.policy.as_ref(), principal, GRANT, Verb::Admin).await?;
    let Some(before) = service::get_service(&state.pool, id)
        .await
        .map_err(|_| internal())?
    else {
        return Err(AdminError::not_found(format!("no service with id `{id}`")));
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
        return Err((
            StatusCode::CONFLICT,
            format!(
                "cannot {action}: the service is {}",
                status_str(before.status)
            ),
        )
            .into());
    }
    let row = service::get_service(&state.pool, id)
        .await
        .map_err(|_| internal())?
        .ok_or_else(|| AdminError::not_found(format!("no service with id `{id}`")))?;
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
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<ServiceView>, AdminError> {
    transition(
        &state,
        &headers,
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
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<ServiceView>, AdminError> {
    transition(
        &state,
        &headers,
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
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<ServiceView>, AdminError> {
    transition(
        &state,
        &headers,
        id,
        &[ServiceStatus::Pending, ServiceStatus::Active],
        ServiceStatus::Disabled,
        "disable",
    )
    .await
}
