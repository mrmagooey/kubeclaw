//! `POST /admin/registry/capabilities/:name/service-token[/rotate]` (spec §4.10):
//! mint the long-lived service delegation token a capability uses for
//! background (turn-less) gateway calls. Gated by `admin:capabilities`.

use super::{authenticated_principal, require_admin_grant, AdminJson, AdminState};
use crate::quota::{self, QuotaKind};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use kubeclaw_broker::{DelegationClaims, DelegationMode};
use kubeclaw_store::{identity, registry};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Duration;

const GRANT: &str = "admin:capabilities";
/// Spec §4.10: default 30 d, max 90 d.
const DEFAULT_TTL_SECS: u64 = 2_592_000;
const MAX_TTL_SECS: u64 = 7_776_000;
/// Default buckets for a NEW service principal: 60 calls, refilling 60/hour.
const DEFAULT_BUCKET_CAPACITY: f64 = 60.0;
const DEFAULT_BUCKET_REFILL_PER_SECOND: f64 = 60.0 / 3600.0;

#[derive(Deserialize, Default)]
pub(crate) struct ServiceTokenRequest {
    #[serde(default)]
    ttl_secs: Option<u64>,
}
#[derive(Serialize)]
pub(crate) struct ServiceTokenResponse {
    token: String,
}

fn no_body(s: StatusCode) -> (StatusCode, String) {
    (s, String::new())
}

fn ttl(req: &ServiceTokenRequest) -> Result<Duration, (StatusCode, String)> {
    let secs = req.ttl_secs.unwrap_or(DEFAULT_TTL_SECS);
    if secs == 0 || secs > MAX_TTL_SECS {
        return Err((
            StatusCode::BAD_REQUEST,
            format!("ttl_secs must be between 1 and {MAX_TTL_SECS}, got {secs}"),
        ));
    }
    Ok(Duration::from_secs(secs))
}

fn mint(
    state: &AdminState,
    capability: &str,
    id: uuid::Uuid,
    epoch: i32,
    ttl: Duration,
) -> Result<Json<ServiceTokenResponse>, (StatusCode, String)> {
    let token = state
        .keyring
        .mint_delegation(
            &DelegationClaims {
                sub: id.to_string(),
                via: format!("capability:{capability}"),
                mode: DelegationMode::Service,
                turn_id: None,
                channel_instance: None,
                conversation_ref: None,
                depth: 1,
                epoch: Some(epoch),
                task_id: None,
            },
            ttl,
        )
        .map_err(|_| no_body(StatusCode::INTERNAL_SERVER_ERROR))?;
    // (never log `token` -- a bearer credential.)
    Ok(Json(ServiceTokenResponse { token }))
}

const DISABLED_MSG: &str =
    "service principal is disabled; enable it first (user enable svc:<capability>)";

/// A disabled principal (e.g. retired by a capability delete) must be
/// deliberately re-enabled before any token is minted or its epoch bumped.
async fn refuse_if_disabled(
    state: &AdminState,
    capability: &str,
) -> Result<(), (StatusCode, String)> {
    match identity::service_principal_status(&state.pool, capability)
        .await
        .map_err(|_| no_body(StatusCode::INTERNAL_SERVER_ERROR))?
    {
        Some(s) if s != "active" => Err((StatusCode::CONFLICT, DISABLED_MSG.to_string())),
        _ => Ok(()),
    }
}

/// Insert-if-absent on EVERY mint/rotate, so a bucket lost to a partial
/// failure is repaired (no bucket = unmetered) and operator-tuned values are
/// never overwritten.
async fn ensure_default_buckets(
    state: &AdminState,
    id: uuid::Uuid,
) -> Result<(), (StatusCode, String)> {
    for kind in [
        QuotaKind::LlmCall,
        QuotaKind::ToolInvocation,
        QuotaKind::EmbeddingCall,
    ] {
        quota::ensure_principal_bucket(
            &state.pool,
            id,
            kind,
            DEFAULT_BUCKET_CAPACITY,
            DEFAULT_BUCKET_REFILL_PER_SECOND,
        )
        .await
        .map_err(|_| no_body(StatusCode::INTERNAL_SERVER_ERROR))?;
    }
    Ok(())
}

pub async fn mint_service_token_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    Path(capability): Path<String>,
    AdminJson(body): AdminJson<ServiceTokenRequest>,
) -> Result<Json<ServiceTokenResponse>, (StatusCode, String)> {
    let admin = authenticated_principal(&state, &headers)
        .await
        .map_err(no_body)?;
    require_admin_grant(state.policy.as_ref(), admin, GRANT)
        .await
        .map_err(no_body)?;
    let ttl = ttl(&body)?;
    if registry::get_capability(&state.pool, &capability)
        .await
        .map_err(|_| no_body(StatusCode::INTERNAL_SERVER_ERROR))?
        .is_none()
    {
        return Err((
            StatusCode::NOT_FOUND,
            format!("capability {capability:?} is not registered"),
        ));
    }
    let svc = identity::create_service_principal(&state.pool, &capability)
        .await
        .map_err(|_| no_body(StatusCode::INTERNAL_SERVER_ERROR))?;
    if !svc.created {
        refuse_if_disabled(&state, &capability).await?;
    }
    // Mint/delete race: the capability may have been deleted (and its
    // principal retired) since the check above. Retire again and 404.
    if registry::get_capability(&state.pool, &capability)
        .await
        .map_err(|_| no_body(StatusCode::INTERNAL_SERVER_ERROR))?
        .is_none()
    {
        let _ = identity::retire_service_principal(&state.pool, &capability).await;
        return Err((
            StatusCode::NOT_FOUND,
            format!("capability {capability:?} is not registered"),
        ));
    }
    ensure_default_buckets(&state, svc.id).await?;
    tracing::info!(admin = %admin.0, capability = ?capability, created = svc.created, "admin service-token minted");
    mint(&state, &capability, svc.id, svc.token_epoch, ttl)
}

pub async fn rotate_service_token_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    Path(capability): Path<String>,
    AdminJson(body): AdminJson<ServiceTokenRequest>,
) -> Result<Json<ServiceTokenResponse>, (StatusCode, String)> {
    let admin = authenticated_principal(&state, &headers)
        .await
        .map_err(no_body)?;
    require_admin_grant(state.policy.as_ref(), admin, GRANT)
        .await
        .map_err(no_body)?;
    let ttl = ttl(&body)?;
    refuse_if_disabled(&state, &capability).await?;
    let Some(svc) = identity::rotate_service_token_epoch(&state.pool, &capability)
        .await
        .map_err(|e| {
            if e.downcast_ref::<kubeclaw_store::rbac::InvalidUserInput>()
                .is_some()
            {
                (StatusCode::BAD_REQUEST, e.to_string())
            } else {
                no_body(StatusCode::INTERNAL_SERVER_ERROR)
            }
        })?
    else {
        return Err((
            StatusCode::NOT_FOUND,
            format!("no service principal for capability {capability:?}"),
        ));
    };
    ensure_default_buckets(&state, svc.id).await?;
    tracing::info!(admin = %admin.0, capability = ?capability, epoch = svc.token_epoch, "admin service-token rotated");
    mint(&state, &capability, svc.id, svc.token_epoch, ttl)
}
