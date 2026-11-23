//! `POST /v1/agent-runs` (docs/specs/2026-11-23-v2-gateway-agent-runs.md G1, G4, G7): a capability called with a Turn-mode delegation
//! starts one synchronous subagent run inside the live turn the delegation belongs to.
//!
//! Order (G4, binding): agent-run permit -> `authenticate` -> per-capability sub-cap -> `admit_session` (depth, liveness; audited
//! refusals) -> mode Turn and `via = capability:` (`WrongKind`) -> nesting (a token minted inside a run) -> body -> live `uses.agents`
//! (and `uses.attachments`) -> one nested-call budget unit -> launcher (authorizations, slot, quota, run). Everything the launcher is
//! given comes from the verified claims, never from the body.
//!
//! Mapping notes: a window too short for a run (`Expired`) is refused as `BadToken` (401 `invalid_token`): the token is no longer usable
//! for this request, and no new reason is needed. The sub-cap needs a verified `via`, so it is taken right after `authenticate`
//! (the pool-wide permit still comes first; an unauthenticated request never touches a per-capability counter).
use super::error::Reason;
use super::wire::{has_duplicate_top_level_key, read_capped_body_with};
use super::{admit_session, authenticate, extract_token, internal, live_uses, refuse, run_of, GatewayState};
use crate::turn::agent::launcher::{AgentRunOutcome, AgentRunRequest};
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use kubeclaw_broker::DelegationMode;
use kubeclaw_store::audit;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Run requests in flight, gateway-wide (G7). Separate from the 64 general permits.
pub const MAX_AGENT_RUN_REQUESTS: usize = 8;
/// Run requests in flight for one capability (`via`).
pub const MAX_AGENT_RUN_REQUESTS_PER_CAPABILITY: usize = 4;
/// The request body cap.
pub const BODY_CAP_BYTES: usize = 64 * 1024;
/// The audit resource of refusals that precede the profile being known to be usable.
const RESOURCE: &str = "agent-runs";
/// The fixed refusal of a nested start (G4).
pub const NESTED_RUN_TEXT: &str = "subagent runs cannot start subagent runs";

/// The permit pool of this endpoint: a total count and a per-capability counter map. Try-acquire only.
pub(crate) struct AgentRunPermits {
    total: Arc<Semaphore>,
    per_capability: Arc<Mutex<HashMap<String, usize>>>,
    sub_cap: usize,
}

/// Releases one per-capability count on drop.
pub(crate) struct CapabilityPermit {
    map: Arc<Mutex<HashMap<String, usize>>>,
    key: String,
}

impl Drop for CapabilityPermit {
    fn drop(&mut self) {
        let mut map = self.map.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(n) = map.get_mut(&self.key) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                map.remove(&self.key);
            }
        }
    }
}

impl AgentRunPermits {
    pub(crate) fn new(total: usize, sub_cap: usize) -> Self {
        AgentRunPermits { total: Arc::new(Semaphore::new(total)), per_capability: Default::default(), sub_cap }
    }

    fn take_total(&self) -> Result<OwnedSemaphorePermit, Reason> {
        self.total.clone().try_acquire_owned().map_err(|_| Reason::ConcurrencyCap)
    }

    fn take_capability(&self, via: &str) -> Result<CapabilityPermit, Reason> {
        let mut map = self.per_capability.lock().unwrap_or_else(|e| e.into_inner());
        let n = map.entry(via.to_string()).or_insert(0);
        if *n >= self.sub_cap {
            return Err(Reason::ConcurrencyCap);
        }
        *n += 1;
        Ok(CapabilityPermit { map: self.per_capability.clone(), key: via.to_string() })
    }
}

impl GatewayState {
    /// Test hook (the production values are `MAX_AGENT_RUN_REQUESTS` and `MAX_AGENT_RUN_REQUESTS_PER_CAPABILITY`).
    #[doc(hidden)]
    pub fn with_agent_run_permits(mut self, total: usize, per_capability: usize) -> Self {
        self.agent_run_permits = AgentRunPermits::new(total, per_capability);
        self
    }
}

pub(crate) async fn handler(State(state): State<Arc<GatewayState>>, headers: HeaderMap, body: Body) -> Response {
    match run(&state, headers, body).await {
        Ok(resp) => resp,
        Err(reason) => reason.into_response(),
    }
}

/// An error in the gateway's Anthropic shape with a caller-chosen text (the refusals whose text is fixed elsewhere).
fn custom(status: StatusCode, error_type: &str, message: &str) -> Response {
    (status, Json(json!({"type": "error", "error": {"type": error_type, "message": message}}))).into_response()
}

/// The 403 of a refusal whose text is the model path's fixed text (or the nesting text), after its deny row was written.
async fn permission_denied(
    state: &GatewayState,
    principal: kubeclaw_store::PrincipalId,
    via: &str,
    resource: &str,
    reason: Reason,
    agent_run: Option<uuid::Uuid>,
    text: &str,
) -> Result<Response, Reason> {
    match refuse(state, principal, via, resource, reason, agent_run).await {
        Reason::Internal => Err(Reason::Internal),
        _ => Ok(custom(StatusCode::FORBIDDEN, "permission_error", text)),
    }
}

/// The `exp` of the token `authenticate` just verified. The claims do not carry it, and the launcher bounds the run by the token's life
/// (G5): read from the payload of the SAME token, whose signature and expiry have already been checked.
fn verified_token_exp(headers: &HeaderMap) -> Result<i64, Reason> {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
    let token = extract_token(headers)?;
    let payload = token.split('.').nth(1).and_then(|p| URL_SAFE_NO_PAD.decode(p).ok()).ok_or(Reason::BadToken)?;
    serde_json::from_slice::<Value>(&payload).ok().and_then(|v| v["exp"].as_i64()).ok_or(Reason::BadToken)
}

async fn run(state: &Arc<GatewayState>, headers: HeaderMap, body: Body) -> Result<Response, Reason> {
    // 1. The pool dedicated to run requests (NOT the general 64).
    let _permit = state.agent_run_permits.take_total().inspect_err(|r| {
        tracing::warn!(reason = r.code(), "gateway agent-run request refused");
    })?;
    // 2. Authentication.
    let claims = authenticate(state, &headers).inspect_err(|r| {
        tracing::warn!(reason = r.code(), "gateway agent-run request refused before a verified principal");
    })?;
    let token_exp = verified_token_exp(&headers)?;
    let _capability_permit = state.agent_run_permits.take_capability(&claims.via).inspect_err(|r| {
        tracing::warn!(reason = r.code(), "gateway agent-run request refused");
    })?;
    // 3. Session admission: sub, depth (the run's inner calls mint a child token), liveness. Refusals are audited.
    let (principal, _channel) = admit_session(state, &claims, RESOURCE, true).await?;
    let via = claims.via.clone();
    let agent_run = run_of(&claims);
    // 4. Only Turn-mode tokens of a capability start runs.
    if claims.mode != DelegationMode::Turn || !via.starts_with("capability:") {
        return Err(refuse(state, principal, &via, RESOURCE, Reason::WrongKind, agent_run).await);
    }
    // 5. Nesting: a token minted inside a run carries `agent_run`.
    if claims.agent_run.is_some() {
        return permission_denied(state, principal, &via, RESOURCE, Reason::NotPermitted, agent_run, NESTED_RUN_TEXT).await;
    }
    let (Some(channel_instance), Some(conversation_ref), Some(turn_id)) =
        (claims.channel_instance.clone(), claims.conversation_ref.clone(), claims.turn_id.clone())
    else {
        return Err(refuse(state, principal, &via, RESOURCE, Reason::NoConversation, agent_run).await);
    };
    // 6. Body: capped, strict.
    let bytes = read_capped_body_with(state, &headers, body, BODY_CAP_BYTES).await?;
    if has_duplicate_top_level_key(&bytes) {
        return Ok(custom(StatusCode::BAD_REQUEST, "invalid_request_error", "invalid_request_error: the request body is not a JSON object without repeated keys"));
    }
    let Ok(arguments) = serde_json::from_slice::<Value>(&bytes) else {
        return Ok(custom(StatusCode::BAD_REQUEST, "invalid_request_error", "invalid_request_error: the request body is not valid JSON"));
    };
    let (profile, task, attachments) = match crate::turn::agent::validate_run_arguments(&arguments) {
        Ok(parsed) => parsed,
        Err(text) => return Ok(custom(StatusCode::BAD_REQUEST, "invalid_request_error", &format!("invalid_request_error: {text}"))),
    };
    let resource = format!("agent:{}", audit::scrub_audit_text(&profile, 64));
    // 7. The LIVE manifest declares the profile (and attachments, when passed).
    let Some(uses) = live_uses(state, &via).await.map_err(internal("gateway manifest read failed"))? else {
        return Err(refuse(state, principal, &via, &resource, Reason::ViaUnknown, agent_run).await);
    };
    if !uses.agents.iter().any(|a| *a == profile) || (!attachments.is_empty() && !uses.attachments) {
        return Err(refuse(state, principal, &via, &resource, Reason::NotDeclared, agent_run).await);
    }
    // 8. One nested-call budget unit, as an admitted `/mcp` call takes.
    match state.live_turns.consume_budget(&turn_id, state.config.max_nested_calls_per_turn) {
        crate::turn::live::BudgetOutcome::Allowed { .. } => {}
        crate::turn::live::BudgetOutcome::Exceeded => {
            return Err(refuse(state, principal, &via, &resource, Reason::BudgetExceeded, agent_run).await)
        }
        crate::turn::live::BudgetOutcome::NotLive => {
            return Err(refuse(state, principal, &via, &resource, Reason::TurnEnded, agent_run).await)
        }
    }
    // 9. The launcher: identity and conversation come from the verified claims only.
    let Some(launcher) = state.agent_launcher() else {
        return Ok(custom(StatusCode::SERVICE_UNAVAILABLE, "api_error", "agent_runs_unavailable: the agent launcher is not available"));
    };
    let outcome = launcher
        .start(AgentRunRequest {
            principal,
            channel_instance,
            conversation_ref,
            turn_id,
            via: via.clone(),
            token_exp,
            profile,
            task,
            attachments,
        })
        .await;
    match outcome {
        AgentRunOutcome::Ok(r) => Ok(Json(json!({
            "run_id": r.run_id,
            "status": r.status.as_str(),
            "isError": r.is_error,
            "content": r.content,
        }))
        .into_response()),
        AgentRunOutcome::Refused(text) => {
            permission_denied(state, principal, &via, &resource, Reason::NotPermitted, agent_run, &text).await
        }
        AgentRunOutcome::TurnEnded => Err(refuse(state, principal, &via, &resource, Reason::TurnEnded, agent_run).await),
        AgentRunOutcome::Expired => Err(refuse(state, principal, &via, &resource, Reason::BadToken, agent_run).await),
        AgentRunOutcome::BadRequest => Ok(custom(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "invalid_request_error: the delegation's via is not a valid capability",
        )),
        AgentRunOutcome::Unavailable => {
            Ok(custom(StatusCode::SERVICE_UNAVAILABLE, "api_error", "agent_runs_unavailable: the agent launcher is not available"))
        }
        AgentRunOutcome::Internal => Err(Reason::Internal),
    }
}
