//! `POST /v1/agent-runs` (docs/specs/2026-11-23-v2-gateway-agent-runs.md G1, G4, G7): a capability called with a Turn-mode delegation
//! starts one synchronous subagent run inside the live turn the delegation belongs to.
//!
//! Order (binding): the unauthenticated-stage permit (pre-auth, else the agent-run total) -> `authenticate` -> the route permit chosen by the token's mode (Turn: the agent-run total and the
//! per-capability sub-cap; Task and Service: the gateway's `Other` pool) -> `admit_session` (depth for Turn, liveness; audited
//! refusals) -> body (capped, strict, `validate_run_body`) -> mode and `via` (`WrongKind`: a Turn token needs `background` false, a Task
//! token true) -> nesting (a token minted inside a run) -> live `uses.agents` (and `uses.attachments`) -> a launcher is wired.
//! A Task token then goes to `agent_runs_bg::start` (docs/specs/2026-12-22-v2-capability-background-runs.md 5.1); it takes no budget
//! charge here, the unit is spent inside the store transaction. A Turn token continues: the token's window is long enough -> one
//! nested-call budget unit -> launcher (authorizations, slot, quota, run). The unit is given back when the launcher refuses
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
//! The permits follow authentication (the pre-auth permit bounds the unauthenticated stage), so an unauthenticated request never
//! touches a per-capability counter or a pool. Every response carries `Cache-Control: no-store`.
use super::error::Reason;
use super::permits::{CapabilityPermit, ViaCounter};
use super::wire::{has_duplicate_top_level_key, read_capped_body_with};
use super::permits::Pool;
use super::{admit_session, authenticate_with_exp, internal, live_uses, refuse, run_of, GatewayState};
use crate::turn::agent::launcher::{token_window, AgentLauncher, AgentRunOutcome, AgentRunRequest};
use crate::turn::agent::RunBody;
use axum::body::Body;
use axum::extract::State;
use axum::http::{header::CACHE_CONTROL, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use kubeclaw_broker::{DelegationClaims, DelegationMode};
use kubeclaw_store::audit;
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Run requests in flight, gateway-wide (G7). Separate from the gateway's pre-auth and route pools (`permits.rs`).
///
/// Fairness (accepted residual risk): with 8 in total and 4 per capability, TWO capabilities can fill the whole pool and starve every
/// other capability's run requests until theirs finish. The sub-cap bounds one capability, not a pair; it is documented in PROJECT-STATE.
pub const MAX_AGENT_RUN_REQUESTS: usize = 8;
/// Run requests in flight for one capability (`via`).
pub const MAX_AGENT_RUN_REQUESTS_PER_CAPABILITY: usize = 4;
/// The request body cap.
pub const BODY_CAP_BYTES: usize = 64 * 1024;
/// The audit resource of refusals that precede the profile being known to be usable.
pub(super) const RESOURCE: &str = "agent-runs";
/// The fixed refusal of a nested start (G4).
pub const NESTED_RUN_TEXT: &str = "subagent runs cannot start subagent runs";
/// The fixed refusal of a token whose remaining life is too short for a run (G5).
pub const EXPIRES_TOO_SOON_TEXT: &str = "the delegation expires too soon to start a subagent run";
const UNAVAILABLE_TEXT: &str = "agent_runs_unavailable: the agent launcher is not available";
/// The fixed text of a Turn token that asks for a background run.
const TURN_BACKGROUND_TEXT: &str = "wrong_kind: background runs need a task delegation";
const BAD_VIA_TEXT: &str = "invalid_request_error: the delegation's via is not a valid capability";

/// The permit pool of this endpoint: a total count and a per-capability counter (the same `ViaCounter` the gateway's route pools use).
pub(crate) struct AgentRunPermits {
    total: Arc<Semaphore>,
    per_capability: ViaCounter,
}

impl AgentRunPermits {
    pub(crate) fn new(total: usize, sub_cap: usize) -> Self {
        AgentRunPermits { total: Arc::new(Semaphore::new(total)), per_capability: ViaCounter::new(sub_cap) }
    }

    pub(crate) fn take_total(&self) -> Result<OwnedSemaphorePermit, Reason> {
        self.total.clone().try_acquire_owned().map_err(|_| Reason::ConcurrencyCap)
    }

    pub(crate) fn take_capability(&self, via: &str) -> Result<CapabilityPermit, Reason> {
        self.per_capability.take(via)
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
pub(super) fn custom(status: StatusCode, error_type: &str, message: &str) -> Response {
    (status, Json(json!({"type": "error", "error": {"type": error_type, "message": message}}))).into_response()
}

/// The 403 of a refusal whose text is the model path's fixed text (or the nesting text), after its deny row was written.
pub(super) async fn permission_denied(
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

/// The deny row's reason of a refused `max_iterations` (its audit code is `invalid_max_iterations`, the part before `:`).
const INVALID_MAX_ITERATIONS_TEXT: &str = "invalid_max_iterations: max_iterations is not valid";

/// A start's `max_iterations` that is malformed or above the profile's limit: its deny row, then the 400
/// `invalid_max_iterations: <why>`.
pub(super) async fn invalid_max_iterations(
    state: &GatewayState,
    principal: kubeclaw_store::PrincipalId,
    via: &str,
    resource: &str,
    agent_run: Option<uuid::Uuid>,
    why: &str,
) -> Result<Response, Reason> {
    match refuse(state, principal, via, resource, Reason::InvalidRequest(INVALID_MAX_ITERATIONS_TEXT), agent_run).await {
        Reason::Internal => Err(Reason::Internal),
        _ => Ok(custom(StatusCode::BAD_REQUEST, "invalid_request_error", &format!("invalid_max_iterations: {why}"))),
    }
}

/// The 503 of a launcher that is not wired (or was dropped), after its deny row was written.
pub(super) async fn unavailable(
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

/// The permits of a request, chosen by the verified token's mode and held until the response is built.
type Held = Box<dyn std::any::Any + Send>;

/// What bounds the unauthenticated stage (the token's mode, hence its route permit, is not known before `authenticate`).
enum Stage {
    /// Held for its drop (it releases the pre-auth pool).
    PreAuth(#[allow(dead_code)] super::permits::PreAuthPermit),
    /// The agent-run total, taken when the shared pre-auth pool is full: run requests never depended on that pool (G7: they have their
    /// own), so a flood of other routes must not stop them. A Turn request keeps this permit as its route permit.
    AgentTotal(OwnedSemaphorePermit),
}

fn take_stage(state: &GatewayState) -> Result<Stage, Reason> {
    match state.take_pre_auth() {
        Ok(p) => Ok(Stage::PreAuth(p)),
        Err(_) => state.agent_run_permits.take_total().map(Stage::AgentTotal),
    }
    .inspect_err(|r| tracing::warn!(reason = r.code(), "gateway agent-run request refused"))
}

/// Step 1: the unauthenticated-stage permit, authentication, then the route permit of the token's mode (Turn: the agent-run total and
/// the per-capability sub-cap; Task and Service: the `Other` pool). The stage permit is released once the route permit is held. A
/// refusal here is not audited (a concurrency 429, or no verified principal yet).
fn enter(state: &GatewayState, headers: &HeaderMap) -> Result<(DelegationClaims, i64, Held), Reason> {
    let stage = take_stage(state)?;
    let (claims, token_exp) = authenticate_with_exp(state, headers).inspect_err(|r| {
        tracing::warn!(reason = r.code(), "gateway agent-run request refused before a verified principal");
    })?;
    let held: Held = match claims.mode {
        DelegationMode::Turn => {
            let total = match stage {
                Stage::AgentTotal(total) => total,
                Stage::PreAuth(_) => state.agent_run_permits.take_total()?,
            };
            let capability = state.agent_run_permits.take_capability(&claims.via)?;
            Box::new((total, capability))
        }
        DelegationMode::Task | DelegationMode::Service => Box::new(state.take_route(Pool::Other, &claims)?),
    };
    Ok((claims, token_exp, held))
}

/// An audited refusal's answer: the response, or a 500 when the deny row could not be written.
fn flatten(answer: Result<Response, Reason>) -> Response {
    answer.unwrap_or_else(IntoResponse::into_response)
}

/// Step 3: the body, capped and strict. The principal is known, so every body refusal is audited (`/mcp` reads its body before
/// authenticating and so has no principal to audit against).
async fn read_run_body(
    state: &GatewayState,
    headers: &HeaderMap,
    body: Body,
    principal: kubeclaw_store::PrincipalId,
    via: &str,
    agent_run: Option<uuid::Uuid>,
) -> Result<RunBody, Box<Response>> {
    let bytes = match read_capped_body_with(state, headers, body, BODY_CAP_BYTES).await {
        Ok(b) => b,
        Err(reason) => return Err(Box::new(refuse(state, principal, via, RESOURCE, reason, agent_run).await.into_response())),
    };
    let refused = |text: String| async move {
        Box::new(flatten(invalid_body(state, principal, via, RESOURCE, agent_run, &text).await))
    };
    if has_duplicate_top_level_key(&bytes) {
        return Err(refused("the request body is not a JSON object without repeated keys".to_string()).await);
    }
    let Ok(arguments) = serde_json::from_slice::<Value>(&bytes) else {
        return Err(refused("the request body is not valid JSON".to_string()).await);
    };
    match crate::turn::agent::validate_run_body(&arguments) {
        Ok(body) => Ok(body),
        Err(text) => {
            if let Some(why) = text.strip_prefix(crate::turn::agent::TARGET_SCOPE_INVALID_PREFIX) {
                return Err(Box::new(invalid_scope(state, principal, via, agent_run, why).await));
            }
            if let Some(why) = text.strip_prefix(crate::turn::agent::MAX_ITERATIONS_INVALID_PREFIX) {
                return Err(Box::new(flatten(invalid_max_iterations(state, principal, via, RESOURCE, agent_run, why).await)));
            }
            Err(refused(text).await)
        }
    }
}

/// The 400 text for a `cidr` target inside a deny range; `{}` is the target.
const TARGET_DENIED_TEXT: &str = "cidr target {} lies inside a range the operator keeps out of task scopes";
/// The 400 text for a `cidr` target outside the operator's allow-list; `{}` is the target.
const TARGET_NOT_ALLOWED_TEXT: &str = "cidr target {} is not inside a range the operator allows for task scopes";

/// With the per-task network policy gate on, the text refusing a body scope that has a `cidr` target equal to or inside a deny range, or
/// outside the allow-list (the deny check comes first). `None` with the gate off, without a scope, or when no turn control is wired. The
/// comparison is the runner's own (`scope_policy::check_ranges`), so a start never accepts what the call would refuse. The text names the
/// target, not a position: the check walks the canonical (sorted) order, which is not the order of the request.
fn scope_outside_ranges(state: &GatewayState, body: &RunBody) -> Option<String> {
    use crate::jobs::k8s::scope_policy::{check_ranges, TargetRefused};
    let control = state.turn_control().filter(|c| c.task_network_policies())?;
    let scope = body.target_scope.as_ref()?;
    check_ranges(scope, control.task_network_policy_deny(), control.task_network_policy_allow())
        .err()
        .map(|refused| match refused {
            TargetRefused::Denied(d) => TARGET_DENIED_TEXT.replacen("{}", &d.target.to_string(), 1),
            TargetRefused::NotAllowed(n) => TARGET_NOT_ALLOWED_TEXT.replacen("{}", &n.target.to_string(), 1),
        })
}

/// A `target_scope` that does not validate: its deny row, then the 400 `target_scope_invalid: <why>` (the validator's text, used verbatim).
async fn invalid_scope(
    state: &GatewayState,
    principal: kubeclaw_store::PrincipalId,
    via: &str,
    agent_run: Option<uuid::Uuid>,
    why: &str,
) -> Response {
    crate::target_scope_metrics::record_start(crate::target_scope_metrics::StartOutcome::Invalid);
    let reason = refuse(state, principal, via, RESOURCE, Reason::TargetScopeInvalid, agent_run).await;
    match reason {
        Reason::TargetScopeInvalid => reason.render_with_message(
            super::error::ErrorShape::Anthropic,
            &format!("target_scope_invalid: {why}"),
        ),
        other => other.into_response(),
    }
}

/// Step 4: a Turn token starts a foreground run (`background` false), a Task token a background one (`background` true), both with a
/// `capability:` via; a Service token never. A Turn token that asks for a background run gets the fixed extra text.
async fn check_kind(
    state: &GatewayState,
    claims: &DelegationClaims,
    principal: kubeclaw_store::PrincipalId,
    background: bool,
) -> Result<(), Box<Response>> {
    let capability = claims.via.starts_with("capability:");
    let allowed = match claims.mode {
        DelegationMode::Turn => capability && !background,
        DelegationMode::Task => {
            // A background start is the capability's own depth-1 Task token only; a nested child token is `wrong_kind`.
            capability && background && {
                match super::agent_runs_bg::is_own_task_token(state, claims).await {
                    Ok(own) => own,
                    Err(reason) => return Err(Box::new(reason.into_response())),
                }
            }
        }
        DelegationMode::Service => false,
    };
    if allowed {
        return Ok(());
    }
    let reason = refuse(state, principal, &claims.via, RESOURCE, Reason::WrongKind, run_of(claims)).await;
    if reason == Reason::WrongKind && claims.mode == DelegationMode::Turn && background {
        return Err(Box::new(custom(StatusCode::FORBIDDEN, "permission_error", TURN_BACKGROUND_TEXT)));
    }
    Err(Box::new(reason.into_response()))
}

async fn run(state: &Arc<GatewayState>, headers: HeaderMap, body: Body) -> Result<Response, Reason> {
    // 1. Permits and authentication; `exp` is the one of the token that was just verified.
    let (claims, token_exp, _held) = enter(state, &headers)?;
    // 2. Session admission: sub, depth (a Turn run's inner calls mint a child token), liveness. Refusals are audited.
    let (principal, _channel) = admit_session(state, &claims, RESOURCE, claims.mode == DelegationMode::Turn).await?;
    let via = claims.via.clone();
    let agent_run = run_of(&claims);
    // 3. Body.
    let body = match read_run_body(state, &headers, body, principal, &via, agent_run).await {
        Ok(b) => b,
        Err(resp) => return Ok(*resp),
    };
    if let Some(why) = scope_outside_ranges(state, &body) {
        return Ok(invalid_scope(state, principal, &via, agent_run, &why).await);
    }
    // 4. Mode, then nesting: a token minted inside a run carries `agent_run`.
    if let Err(resp) = check_kind(state, &claims, principal, body.background).await {
        return Ok(*resp);
    }
    if claims.agent_run.is_some() {
        return permission_denied(state, principal, &via, RESOURCE, Reason::NotPermitted, agent_run, NESTED_RUN_TEXT).await;
    }
    let resource = format!("agent:{}", audit::scrub_audit_text(&body.profile, 64));
    // 5. The LIVE manifest declares the profile (and attachments, when passed).
    let Some(uses) = live_uses(state, &via).await.map_err(internal("gateway manifest read failed"))? else {
        return Err(refuse(state, principal, &via, &resource, Reason::ViaUnknown, agent_run).await);
    };
    if uses.agent_entry(&body.profile).is_none() || (!body.attachments.is_empty() && !uses.attachments) {
        return Err(refuse(state, principal, &via, &resource, Reason::NotDeclared, agent_run).await);
    }
    // 6. What dooms a request is checked before anything is spent: a launcher is wired.
    let Some(launcher) = state.agent_launcher() else {
        return unavailable(state, principal, &via, &resource, agent_run).await;
    };
    if body.background {
        return super::agent_runs_bg::start(state, launcher, claims, principal, body, &headers, &uses).await;
    }
    foreground(state, launcher, claims, token_exp, principal, body, &uses).await
}

/// The root of the budgeted tree a verified delegation names (its `tree` claim): `Ok(None)` for a claim without one. A value that is not a
/// canonical lowercase hyphenated UUID cannot occur after verification; it is an error here, never read as "no tree" (that would let the
/// run escape the ceiling).
pub(super) fn tree_of(claims: &DelegationClaims) -> Result<Option<uuid::Uuid>, ()> {
    let Some(raw) = claims.tree.as_deref() else {
        return Ok(None);
    };
    match uuid::Uuid::parse_str(raw) {
        Ok(id) if id.hyphenated().to_string() == raw => Ok(Some(id)),
        _ => Err(()),
    }
}

/// The synchronous run of a Turn token (steps 7 to 9 of the module doc).
async fn foreground(
    state: &Arc<GatewayState>,
    launcher: Arc<dyn AgentLauncher>,
    claims: DelegationClaims,
    token_exp: i64,
    principal: kubeclaw_store::PrincipalId,
    body: RunBody,
    uses: &kubeclaw_store::registry::Uses,
) -> Result<Response, Reason> {
    let via = claims.via.clone();
    let agent_run = run_of(&claims);
    let resource = format!("agent:{}", audit::scrub_audit_text(&body.profile, 64));
    let (Some(channel_instance), Some(conversation_ref), Some(turn_id)) =
        (claims.channel_instance.clone(), claims.conversation_ref.clone(), claims.turn_id.clone())
    else {
        return Err(refuse(state, principal, &via, RESOURCE, Reason::NoConversation, agent_run).await);
    };
    // The token's window leaves a run at least `MIN_WINDOW` (the same pure function the launcher applies).
    if token_window(token_exp, chrono::Utc::now().timestamp()).is_none() {
        return permission_denied(state, principal, &via, &resource, Reason::NotPermitted, agent_run, EXPIRES_TOO_SOON_TEXT).await;
    }
    // One nested-call budget unit, as an admitted `/mcp` call takes.
    match state.live_turns.consume_budget(&turn_id, state.config.max_nested_calls_per_turn) {
        crate::turn::live::BudgetOutcome::Allowed { .. } => {}
        crate::turn::live::BudgetOutcome::Exceeded => {
            return Err(refuse(state, principal, &via, &resource, Reason::BudgetExceeded, agent_run).await)
        }
        crate::turn::live::BudgetOutcome::NotLive => {
            return Err(refuse(state, principal, &via, &resource, Reason::TurnEnded, agent_run).await)
        }
    }
    let tree = match tree_of(&claims) {
        Ok(tree) => tree,
        Err(()) => {
            state.live_turns.refund_budget(&turn_id);
            return Err(refuse(state, principal, &via, &resource, Reason::BadToken, agent_run).await);
        }
    };
    let ceiling = uses.agent_entry(&body.profile).and_then(kubeclaw_store::registry::AgentUse::ceiling).map(<[String]>::to_vec);
    // The launcher: identity and conversation come from the verified claims only.
    let refund = || state.live_turns.refund_budget(&turn_id);
    let outcome = launcher
        .start(AgentRunRequest {
            principal,
            channel_instance,
            conversation_ref,
            turn_id: turn_id.clone(),
            via: via.clone(),
            token_exp,
            profile: body.profile,
            task: body.task,
            attachments: body.attachments,
            ceiling,
            tree,
        })
        .await;
    match outcome {
        AgentRunOutcome::Ok(r) => {
            let mut answer = json!({
                "run_id": r.run_id,
                "status": r.status.as_str(),
                "isError": r.is_error,
                "content": r.content,
            });
            // The file retrieval token of the run's anchor (its scope task when it has one, else the run), when one is issued.
            if let Some(token) = super::export_token::for_start(state, &via, &r.anchor).await {
                answer["export_token"] = Value::String(token);
            }
            Ok(Json(answer).into_response())
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn claims(tree: Option<&str>) -> DelegationClaims {
        DelegationClaims {
            tree: tree.map(str::to_string),
            cid: None,
            agent_run: None,
            guard_hops: None,
            sub: uuid::Uuid::nil().to_string(),
            via: "capability:echo".into(),
            mode: DelegationMode::Turn,
            turn_id: None,
            channel_instance: None,
            conversation_ref: None,
            depth: 1,
            epoch: None,
            task_id: None,
            scope: kubeclaw_broker::ScopeClaim::Unscoped,
        }
    }

    #[test]
    fn the_tree_claim_is_none_a_canonical_uuid_or_an_error() {
        let id = uuid::Uuid::from_u128(0xabcdef);
        assert_eq!(tree_of(&claims(None)), Ok(None));
        assert_eq!(tree_of(&claims(Some(&id.to_string()))), Ok(Some(id)));
        for bad in ["garbage", "", &id.to_string().to_uppercase(), &format!("{{{id}}}"), &id.simple().to_string(), &format!("urn:uuid:{id}")] {
            assert_eq!(tree_of(&claims(Some(bad))), Err(()), "{bad:?}");
        }
    }
}
