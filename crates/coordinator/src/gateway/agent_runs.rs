//! `POST /v1/agent-runs` (docs/specs/2026-11-23-v2-gateway-agent-runs.md G1, G4, G7): a capability called with a Turn-mode delegation
//! starts one synchronous subagent run inside the live turn the delegation belongs to.
//!
//! Order (G4, binding): agent-run permit -> `authenticate` -> per-capability sub-cap -> `admit_session` (depth, liveness; audited
//! refusals) -> mode Turn and `via = capability:` (`WrongKind`) -> nesting (a token minted inside a run) -> body -> live `uses.agents`
//! (and `uses.attachments`) -> the checks that doom a request before it costs anything (a launcher is wired; the token's window is long
//! enough) -> one nested-call budget unit -> launcher (authorizations, slot, quota, run). The unit is given back when the launcher refuses
//! the request at admission (`Refused`, `Denied`, `BadRequest`, `Expired`, `Unavailable`); a run that started (`Ok`), a turn that ended
//! (`TurnEnded`) and an internal failure (`Internal`) keep it, as a `/mcp` call keeps its unit. Everything the launcher is given comes
//! from the verified claims, never from the body.
//!
//! Audit: every refusal after the principal is known writes a deny row through `refuse()` (or, for an authorization the launcher's
//! admission denied, the row the policy check already wrote), and an audit write that fails is a 500 (fail closed). The one deliberate
//! exception is the 429 of the concurrency caps (the pool and the per-capability sub-cap): like every other gateway permit, including the
//! task completion permit that is taken after the principal is known, it is not audited (a flood must not become an audit flood; the
//! response and a warn log are the record). Refusals before a principal is known (token, `sub`) are not audited either, as everywhere.
//!
//! Mapping notes: a window too short for a run (`Expired`) is a 403 `permission_error` with a fixed text, audited as `not_permitted`.
//! The sub-cap needs a verified `via`, so it is taken right after `authenticate` (the pool-wide permit still comes first; an
//! unauthenticated request never touches a per-capability counter). Every response carries `Cache-Control: no-store`.
use super::error::Reason;
use super::wire::{has_duplicate_top_level_key, read_capped_body_with};
use super::{admit_session, authenticate_with_exp, internal, live_uses, refuse, run_of, GatewayState};
use crate::turn::agent::launcher::{token_window, AgentRunOutcome, AgentRunRequest};
use axum::body::Body;
use axum::extract::State;
use axum::http::{header::CACHE_CONTROL, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use kubeclaw_broker::DelegationMode;
use kubeclaw_store::audit;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Run requests in flight, gateway-wide (G7). Separate from the 64 general permits.
///
/// Fairness (accepted residual risk): with 8 in total and 4 per capability, TWO capabilities can fill the whole pool and starve every
/// other capability's run requests until theirs finish. The sub-cap bounds one capability, not a pair; it is documented in PROJECT-STATE.
pub const MAX_AGENT_RUN_REQUESTS: usize = 8;
/// Run requests in flight for one capability (`via`).
pub const MAX_AGENT_RUN_REQUESTS_PER_CAPABILITY: usize = 4;
/// The request body cap.
pub const BODY_CAP_BYTES: usize = 64 * 1024;
/// The audit resource of refusals that precede the profile being known to be usable.
const RESOURCE: &str = "agent-runs";
/// The fixed refusal of a nested start (G4).
pub const NESTED_RUN_TEXT: &str = "subagent runs cannot start subagent runs";
/// The fixed refusal of a token whose remaining life is too short for a run (G5).
pub const EXPIRES_TOO_SOON_TEXT: &str = "the delegation expires too soon to start a subagent run";
const UNAVAILABLE_TEXT: &str = "agent_runs_unavailable: the agent launcher is not available";
const BAD_VIA_TEXT: &str = "invalid_request_error: the delegation's via is not a valid capability";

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
    let mut resp = match run(&state, headers, body).await {
        Ok(resp) => resp,
        Err(reason) => reason.into_response(),
    };
    // The result block can carry a run's report: nothing here is cacheable, success or refusal.
    resp.headers_mut().insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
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

/// A 400 for a body that parsed no further, after its deny row (`invalid_request_error`) was written. The text is dynamic (the shared
/// argument validation's), so the row carries the reason code only.
async fn invalid_body(
    state: &GatewayState,
    principal: kubeclaw_store::PrincipalId,
    via: &str,
    resource: &str,
    agent_run: Option<uuid::Uuid>,
    text: &str,
) -> Result<Response, Reason> {
    match refuse(state, principal, via, resource, Reason::InvalidRequest("invalid_request_error"), agent_run).await {
        Reason::Internal => Err(Reason::Internal),
        _ => Ok(custom(StatusCode::BAD_REQUEST, "invalid_request_error", &format!("invalid_request_error: {text}"))),
    }
}

/// The 503 of a launcher that is not wired (or was dropped), after its deny row was written.
async fn unavailable(
    state: &GatewayState,
    principal: kubeclaw_store::PrincipalId,
    via: &str,
    resource: &str,
    agent_run: Option<uuid::Uuid>,
) -> Result<Response, Reason> {
    match refuse(state, principal, via, resource, Reason::OperationNotConfigured, agent_run).await {
        Reason::Internal => Err(Reason::Internal),
        _ => Ok(custom(StatusCode::SERVICE_UNAVAILABLE, "api_error", UNAVAILABLE_TEXT)),
    }
}

async fn run(state: &Arc<GatewayState>, headers: HeaderMap, body: Body) -> Result<Response, Reason> {
    // 1. The pool dedicated to run requests (NOT the general 64).
    let _permit = state.agent_run_permits.take_total().inspect_err(|r| {
        tracing::warn!(reason = r.code(), "gateway agent-run request refused");
    })?;
    // 2. Authentication; `exp` is the one of the token that was just verified.
    let (claims, token_exp) = authenticate_with_exp(state, &headers).inspect_err(|r| {
        tracing::warn!(reason = r.code(), "gateway agent-run request refused before a verified principal");
    })?;
    // 3. The per-capability sub-cap. Not audited, by the gateway-wide convention for concurrency 429s (see the module doc).
    let _capability_permit = state.agent_run_permits.take_capability(&claims.via).inspect_err(|r| {
        tracing::warn!(reason = r.code(), "gateway agent-run request refused");
    })?;
    // 4. Session admission: sub, depth (the run's inner calls mint a child token), liveness. Refusals are audited.
    let (principal, _channel) = admit_session(state, &claims, RESOURCE, true).await?;
    let via = claims.via.clone();
    let agent_run = run_of(&claims);
    // 5. Only Turn-mode tokens of a capability start runs.
    if claims.mode != DelegationMode::Turn || !via.starts_with("capability:") {
        return Err(refuse(state, principal, &via, RESOURCE, Reason::WrongKind, agent_run).await);
    }
    // 6. Nesting: a token minted inside a run carries `agent_run`.
    if claims.agent_run.is_some() {
        return permission_denied(state, principal, &via, RESOURCE, Reason::NotPermitted, agent_run, NESTED_RUN_TEXT).await;
    }
    let (Some(channel_instance), Some(conversation_ref), Some(turn_id)) =
        (claims.channel_instance.clone(), claims.conversation_ref.clone(), claims.turn_id.clone())
    else {
        return Err(refuse(state, principal, &via, RESOURCE, Reason::NoConversation, agent_run).await);
    };
    // 7. Body: capped, strict. The principal is known, so every body refusal is audited (`/mcp` reads its body before authenticating and so
    // has no principal to audit against).
    let bytes = match read_capped_body_with(state, &headers, body, BODY_CAP_BYTES).await {
        Ok(b) => b,
        Err(reason) => return Err(refuse(state, principal, &via, RESOURCE, reason, agent_run).await),
    };
    if has_duplicate_top_level_key(&bytes) {
        return invalid_body(state, principal, &via, RESOURCE, agent_run, "the request body is not a JSON object without repeated keys").await;
    }
    let Ok(arguments) = serde_json::from_slice::<Value>(&bytes) else {
        return invalid_body(state, principal, &via, RESOURCE, agent_run, "the request body is not valid JSON").await;
    };
    let (profile, task, attachments) = match crate::turn::agent::validate_run_arguments(&arguments) {
        Ok(parsed) => parsed,
        Err(text) => return invalid_body(state, principal, &via, RESOURCE, agent_run, &text).await,
    };
    let resource = format!("agent:{}", audit::scrub_audit_text(&profile, 64));
    // 8. The LIVE manifest declares the profile (and attachments, when passed).
    let Some(uses) = live_uses(state, &via).await.map_err(internal("gateway manifest read failed"))? else {
        return Err(refuse(state, principal, &via, &resource, Reason::ViaUnknown, agent_run).await);
    };
    if !uses.agents.iter().any(|a| *a == profile) || (!attachments.is_empty() && !uses.attachments) {
        return Err(refuse(state, principal, &via, &resource, Reason::NotDeclared, agent_run).await);
    }
    // 9. What dooms a request is checked BEFORE the budget unit is taken, so a doomed request spends nothing: a launcher is wired, and the
    // token's window leaves a run at least `MIN_WINDOW` (the same pure function the launcher applies).
    let Some(launcher) = state.agent_launcher() else {
        return unavailable(state, principal, &via, &resource, agent_run).await;
    };
    if token_window(token_exp, chrono::Utc::now().timestamp()).is_none() {
        return permission_denied(state, principal, &via, &resource, Reason::NotPermitted, agent_run, EXPIRES_TOO_SOON_TEXT).await;
    }
    // 10. One nested-call budget unit, as an admitted `/mcp` call takes.
    match state.live_turns.consume_budget(&turn_id, state.config.max_nested_calls_per_turn) {
        crate::turn::live::BudgetOutcome::Allowed { .. } => {}
        crate::turn::live::BudgetOutcome::Exceeded => {
            return Err(refuse(state, principal, &via, &resource, Reason::BudgetExceeded, agent_run).await)
        }
        crate::turn::live::BudgetOutcome::NotLive => {
            return Err(refuse(state, principal, &via, &resource, Reason::TurnEnded, agent_run).await)
        }
    }
    // 11. The launcher: identity and conversation come from the verified claims only.
    let refund = || state.live_turns.refund_budget(&turn_id);
    let outcome = launcher
        .start(AgentRunRequest {
            principal,
            channel_instance,
            conversation_ref,
            turn_id: turn_id.clone(),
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
        // A refusal at admission started nothing: the budget unit goes back. Its deny row was written by the policy check (`Denied`) or
        // is written here (`Refused`: the per-turn limit, the quota, a profile or attachment the run cannot use).
        AgentRunOutcome::Denied(text) => {
            refund();
            Ok(custom(StatusCode::FORBIDDEN, "permission_error", &text))
        }
        AgentRunOutcome::Refused(text) => {
            refund();
            permission_denied(state, principal, &via, &resource, Reason::NotPermitted, agent_run, &text).await
        }
        // The turn ended or the run failed internally: what was spent stays spent.
        AgentRunOutcome::TurnEnded => Err(refuse(state, principal, &via, &resource, Reason::TurnEnded, agent_run).await),
        AgentRunOutcome::Expired => {
            refund();
            permission_denied(state, principal, &via, &resource, Reason::NotPermitted, agent_run, EXPIRES_TOO_SOON_TEXT).await
        }
        AgentRunOutcome::BadRequest => {
            refund();
            Err(refuse(state, principal, &via, &resource, Reason::InvalidRequest(BAD_VIA_TEXT), agent_run).await)
        }
        AgentRunOutcome::Unavailable => {
            refund();
            unavailable(state, principal, &via, &resource, agent_run).await
        }
        AgentRunOutcome::Internal => Err(Reason::Internal),
    }
}
