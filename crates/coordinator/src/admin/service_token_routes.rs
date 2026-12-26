//! `POST /admin/registry/capabilities/:name/service-token[/rotate]` (spec §4.10):
//! mint the long-lived service delegation token a capability uses for
//! background (turn-less) gateway calls. Gated by `admin:capabilities`.

use super::error::AdminError;
use super::strict::{AdminPath, NoParams, OptionalStrictJson, StrictQuery};
use super::service_principal::ensure_default_buckets;
use super::access::Authed;
use super::{AdminState};
use axum::extract::State;
use axum::http::StatusCode;
use axum::Json;
use kubeclaw_broker::{DelegationClaims, DelegationMode};
use kubeclaw_store::registry::WorkloadDecl;
use kubeclaw_store::{identity, registry};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Duration;

/// Spec §4.10: default 30 d, max 90 d.
const DEFAULT_TTL_SECS: u64 = 2_592_000;
const MAX_TTL_SECS: u64 = 7_776_000;

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub(crate) struct ServiceTokenRequest {
    #[serde(default)]
    ttl_secs: Option<u64>,
}
#[derive(Serialize)]
pub(crate) struct ServiceTokenResponse {
    token: String,
}

fn ttl(req: &ServiceTokenRequest) -> Result<Duration, AdminError> {
    let secs = req.ttl_secs.unwrap_or(DEFAULT_TTL_SECS);
    if secs == 0 || secs > MAX_TTL_SECS {
        return Err(AdminError::bad_request(
            "invalid_ttl",
            format!("ttl_secs must be between 1 and {MAX_TTL_SECS}, got {secs}"),
        )
        .with_field("ttl_secs"));
    }
    Ok(Duration::from_secs(secs))
}

fn mint(
    state: &AdminState,
    capability: &str,
    id: uuid::Uuid,
    epoch: i32,
    ttl: Duration,
) -> Result<Json<ServiceTokenResponse>, AdminError> {
    let token = state
        .keyring
        .mint_delegation(
            // A service-mode token never carries a tree (the shape rule refuses it).
            &DelegationClaims { tree: None, cid: None,
                agent_run: None,
                guard_hops: None,
                sub: id.to_string(),
                via: format!("capability:{capability}"),
                mode: DelegationMode::Service,
                turn_id: None,
                channel_instance: None,
                conversation_ref: None,
                depth: 1,
                epoch: Some(epoch),
                task_id: None,
                // unscoped: service mode
                scope: kubeclaw_broker::ScopeClaim::Unscoped,
            },
            ttl,
        )
        .map_err(|_| AdminError::internal())?;
    // (never log `token` -- a bearer credential.)
    Ok(Json(ServiceTokenResponse { token }))
}

/// G6a: a capability that declares `workload` obtains its service token by EXCHANGE, never by a copied secret; the
/// two credential paths never coexist (spec invariant 9).
fn workload_mint_refusal(workload: Option<&WorkloadDecl>) -> Option<String> {
    workload.map(|_| {
        "the capability declares workload identity; obtain the service token by exchange, or remove \"workload\" from the manifest to use manual tokens".to_string()
    })
}

/// The rotate body: a legacy capability gets its fresh token (byte-identical to the pre-G6a body), a workload
/// capability gets the new epoch and NO token (SD7: one credential path).
fn rotate_reply(token: Option<String>, epoch: i32) -> serde_json::Value {
    match token {
        Some(token) => serde_json::json!({ "token": token }),
        None => serde_json::json!({ "rotated": true, "epoch": epoch }),
    }
}

const DISABLED_MSG: &str =
    "service principal is disabled; enable it first (user enable svc:<capability>)";

/// A disabled principal (e.g. retired by a capability delete) must be
/// deliberately re-enabled before any token is minted or its epoch bumped.
async fn refuse_if_disabled(state: &AdminState, capability: &str) -> Result<(), AdminError> {
    match identity::service_principal_status(&state.pool, capability)
        .await
        .map_err(|_| AdminError::internal())?
    {
        Some(s) if s != "active" => Err(AdminError::conflict("service_principal_disabled", DISABLED_MSG)),
        _ => Ok(()),
    }
}

pub async fn mint_service_token_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal: admin, .. }: Authed,
    AdminPath(capability): AdminPath<String>,
    StrictQuery(_): StrictQuery<NoParams>,
    OptionalStrictJson(body): OptionalStrictJson<ServiceTokenRequest>,
) -> Result<(StatusCode, Json<ServiceTokenResponse>), AdminError> {
    let ttl = ttl(&body)?;
    let Some(manifest) = registry::get_capability(&state.pool, &capability)
        .await
        .map_err(|_| AdminError::internal())?
    else {
        return Err(AdminError::not_found("no such capability").with_field("name"));
    };
    if let Some(msg) = workload_mint_refusal(manifest.workload.as_ref()) {
        return Err(AdminError::conflict("capability_has_workload", msg));
    }
    let svc = identity::create_service_principal(&state.pool, &capability)
        .await
        .map_err(|_| AdminError::internal())?;
    if !svc.created {
        refuse_if_disabled(&state, &capability).await?;
    }
    // Mint/delete race: the capability may have been deleted (and its
    // principal retired) since the check above. Retire again and 404.
    // Mint/put-workload race (spec invariant 9): this re-read happens AFTER the epoch was read, so a put that added
    // `workload` before the epoch read is seen here (409), and one committing later bumps the epoch, revoking the
    // token minted below. Not deterministically testable without a hook between the reads.
    let Some(current) = registry::get_capability(&state.pool, &capability)
        .await
        .map_err(|_| AdminError::internal())?
    else {
        let _ = identity::retire_service_principal(&state.pool, &capability).await;
        return Err(AdminError::not_found("no such capability").with_field("name"));
    };
    if let Some(msg) = workload_mint_refusal(current.workload.as_ref()) {
        return Err(AdminError::conflict("capability_has_workload", msg));
    }
    ensure_default_buckets(&state, svc.id).await?;
    tracing::info!(admin = %admin.0, capability = ?capability, created = svc.created, "admin service-token minted");
    // A POST that creates a credential answers `201` (it is minted again on every call).
    mint(&state, &capability, svc.id, svc.token_epoch, ttl).map(|j| (StatusCode::CREATED, j))
}

pub async fn rotate_service_token_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal: admin, .. }: Authed,
    AdminPath(capability): AdminPath<String>,
    StrictQuery(_): StrictQuery<NoParams>,
    OptionalStrictJson(body): OptionalStrictJson<ServiceTokenRequest>,
) -> Result<Json<serde_json::Value>, AdminError> {
    refuse_if_disabled(&state, &capability).await?;
    // ponytail: a pre-rotate read is only a hint for whether `ttl_secs` is validated up front (a workload rotate
    // ignores it); the response shape below is decided from the POST-rotate manifest.
    let hinted_workload = registry::get_capability(&state.pool, &capability)
        .await
        .map_err(|_| AdminError::internal())?
        .is_some_and(|m| m.workload.is_some());
    let early_ttl = if hinted_workload {
        None
    } else {
        Some(ttl(&body)?)
    };
    let Some(svc) = identity::rotate_service_token_epoch(&state.pool, &capability)
        .await
        .map_err(|e| {
            if e.downcast_ref::<kubeclaw_store::rbac::InvalidUserInput>()
                .is_some()
            {
                AdminError::bad_request("invalid_name", e.to_string()).with_field("name")
            } else {
                AdminError::internal()
            }
        })?
    else {
        return Err(AdminError::not_found("the capability has no service principal").with_field("name"));
    };
    ensure_default_buckets(&state, svc.id).await?;
    tracing::info!(admin = %admin.0, capability = ?capability, epoch = svc.token_epoch, "admin service-token rotated");
    // Read AFTER the rotate (spec invariant 9): a put adding `workload` before this read is seen and no token is
    // returned; one committing later bumps the epoch again, revoking the token. Not deterministically testable
    // without a hook between the rotate and this read.
    let workload = registry::get_capability(&state.pool, &capability)
        .await
        .map_err(|_| AdminError::internal())?
        .is_some_and(|m| m.workload.is_some());
    let token = if workload {
        None
    } else {
        let ttl = match early_ttl {
            Some(t) => t,
            None => ttl(&body)?,
        };
        let Json(minted) = mint(&state, &capability, svc.id, svc.token_epoch, ttl)?;
        Some(minted.token)
    };
    Ok(Json(rotate_reply(token, svc.token_epoch)))
}

/// The declarations of these routes.
pub(crate) fn api() -> Vec<super::openapi::RouteDoc> {
    use super::openapi::doc;
    use super::openapi::schema::*;
    const CODES: &[&str] = &["capability_has_workload", "service_principal_disabled", "invalid_ttl", "invalid_name"];
    let body = obj_opt(vec![], vec![("ttl_secs", integer())]);
    vec![
        doc("POST", "/admin/registry/capabilities/:name/service-token", "Mint a service token for a capability (shown once).", "registry")
            .body(body.clone())
            .ok(201, r("ServiceToken"))
            .errors(CODES),
        doc("POST", "/admin/registry/capabilities/:name/service-token/rotate", "Rotate a capability's token epoch (a legacy capability gets a new token, a workload capability the new epoch).", "registry")
            .body(body)
            .ok(200, r("ServiceTokenRotation"))
            .errors(CODES),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_workload_capability_refuses_mint_with_the_documented_text_and_a_legacy_one_does_not() {
        let w = WorkloadDecl {
            namespace: "ns".into(),
            service_account: "sa".into(),
        };
        assert_eq!(
            workload_mint_refusal(Some(&w)).as_deref(),
            Some("the capability declares workload identity; obtain the service token by exchange, or remove \"workload\" from the manifest to use manual tokens")
        );
        assert_eq!(
            workload_mint_refusal(None),
            None,
            "legacy capabilities keep manual mint"
        );
    }

    #[test]
    fn the_rotate_reply_carries_a_token_or_the_epoch_never_both() {
        assert_eq!(
            rotate_reply(Some("T".into()), 3),
            serde_json::json!({"token": "T"}),
            "legacy body is byte-identical to today's"
        );
        assert_eq!(
            rotate_reply(None, 3),
            serde_json::json!({"rotated": true, "epoch": 3})
        );
        assert!(rotate_reply(None, 3).get("token").is_none());
    }

    async fn extract(
        body: &'static str,
        content_type: Option<&str>,
    ) -> Result<Option<u64>, AdminError> {
        use axum::extract::FromRequest;
        let mut b = axum::http::Request::post("/x");
        if let Some(ct) = content_type {
            b = b.header("content-type", ct);
        }
        let req = b.body(axum::body::Body::from(body)).unwrap();
        OptionalStrictJson::<ServiceTokenRequest>::from_request(req, &())
            .await
            .map(|OptionalStrictJson(r)| r.ttl_secs)
    }

    #[tokio::test]
    async fn an_absent_or_empty_body_is_the_default_request() {
        assert_eq!(extract("", None).await.unwrap(), None);
        assert_eq!(extract("", Some("application/json")).await.unwrap(), None);
        assert_eq!(extract("{}", Some("application/json")).await.unwrap(), None);
        assert_eq!(
            extract("{\"ttl_secs\":60}", Some("application/json"))
                .await
                .unwrap(),
            Some(60)
        );
    }

    #[tokio::test]
    async fn a_present_but_malformed_body_is_still_a_400() {
        for (body, ct) in [
            ("{not json", Some("application/json")),
            ("{\"ttl_secs\":\"x\"}", Some("application/json")),
            ("{\"ttl_secs\":60}", None),
        ] {
            let e = extract(body, ct).await.err().expect(body);
            assert_eq!(e.status, axum::http::StatusCode::BAD_REQUEST, "{body}");
        }
    }
}
