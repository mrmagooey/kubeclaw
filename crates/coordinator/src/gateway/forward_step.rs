//! The forward step of the gateway (HA R10, active mode only): an axum layer on the six turn-mode routes.
//!
//! A turn-mode call is served by the replica that owns its turn. The layer decides from the path ([`route_of`]) and the header-only
//! token check, in this order, and every earlier exit leaves the request to the handler exactly as in single mode:
//!
//! 0. a call that names another instance in `x-kubeclaw-forward-to` ([`wrong_instance`]): 421 `not_owner` before the token is looked at.
//! 1. no forwarder (single mode), another route, another method, a token that does not verify, a token that is not turn mode, or
//!    one with no turn id: pass on. A bad token causes no database query and no connect.
//! 2. [`LiveTurns::admit`] says `Admitted`: pass on (the common case reads nothing).
//! 3. the request carries the guard header (it was forwarded already): 421 `not_owner`, never forwarded again. Nothing was applied: the
//!    handler has not run, so no tool ran, no budget was charged and no audit row was written. A `Fenced` turn is also stopped.
//! 4. otherwise [`Forwarder::forward`] runs the whole HA-D11 rule-0 sequence and this module renders its outcome.
//!
//! The route permit of a forwarded call moves into the response body stream, so it is held until the stream ends.

use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::Method;
use axum::middleware::Next;
use axum::response::Response;
use futures::StreamExt;
use kubeclaw_broker::DelegationMode;

use super::error::{ErrorShape, Reason};
use super::metrics::GatewayOutcome;
use super::permits::Pool;
use super::wire::read_capped_body_with;
use super::{metrics, GatewayState};
use crate::forward::{
    addressed_elsewhere, not_owner, owner_unavailable, passthrough_headers, ForwardOutcome,
    OwnerKey, PeerRequest, Port, FORWARD_HEADER,
};
use crate::turn::live::Admission;

/// The routes whose turn-mode tokens are forwarded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RouteKind {
    Messages,
    Embeddings,
    Chat,
    Mcp,
    AgentRuns,
    Attachments,
}

/// The route a path names; `None` for every route that is not a turn-mode call (and `/v1/attachments` without a handle).
pub(crate) fn route_of(path: &str) -> Option<RouteKind> {
    match path {
        "/v1/messages" => Some(RouteKind::Messages),
        "/v1/embeddings" => Some(RouteKind::Embeddings),
        "/v1/chat/completions" => Some(RouteKind::Chat),
        "/mcp" => Some(RouteKind::Mcp),
        "/v1/agent-runs" => Some(RouteKind::AgentRuns),
        _ => {
            let handle = path.strip_prefix("/v1/attachments/")?;
            (!handle.is_empty() && !handle.contains('/')).then_some(RouteKind::Attachments)
        }
    }
}

impl RouteKind {
    /// The error shape the route's handler answers in.
    pub(crate) fn shape(self) -> ErrorShape {
        match self {
            RouteKind::Embeddings | RouteKind::Chat => ErrorShape::OpenAi,
            _ => ErrorShape::Anthropic,
        }
    }

    /// The permit pool the route takes; agent runs have their own permits (`agent_run_permits`), not a pool.
    pub(crate) fn pool(self) -> Option<Pool> {
        match self {
            RouteKind::Messages | RouteKind::Embeddings | RouteKind::Chat => Some(Pool::Llm),
            RouteKind::Mcp => Some(Pool::Mcp),
            RouteKind::Attachments => Some(Pool::Other),
            RouteKind::AgentRuns => None,
        }
    }

    /// The route's own request body cap; `None` for the body-less `GET`.
    pub(crate) fn body_cap(self) -> Option<usize> {
        match self {
            RouteKind::AgentRuns => Some(super::agent_runs::BODY_CAP_BYTES),
            RouteKind::Attachments => None,
            _ => Some(super::BODY_CAP_BYTES),
        }
    }

    fn method(self) -> Method {
        match self {
            RouteKind::Attachments => Method::GET,
            _ => Method::POST,
        }
    }
}

/// What the layer does with a verified turn-mode call, from what this replica knows without any query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Plan {
    /// Serve here (the turn is admitted).
    Local,
    /// A guarded call that is not admitted: 421 `not_owner`, `reason` is the metric label (`not_live` or `fenced`).
    Refuse421(&'static str),
    /// An unguarded call that is not admitted: ask the forwarder who owns the turn.
    Forward,
}

/// Pure: owner admission and the guard header decide, with no I/O.
pub(crate) fn plan(guarded: bool, admission: Admission) -> Plan {
    match (admission, guarded) {
        (Admission::Admitted, _) => Plan::Local,
        (Admission::Fenced, true) => Plan::Refuse421("fenced"),
        (Admission::NotLive, true) => Plan::Refuse421("not_live"),
        (_, false) => Plan::Forward,
    }
}

/// The `kubeclaw_gateway_forwarded_total` result of an outcome (`None`: nothing was forwarded).
pub(crate) fn result_label(outcome: &ForwardOutcome) -> Option<&'static str> {
    match outcome {
        ForwardOutcome::Response { retried: true, .. } => Some("retried_ok"),
        ForwardOutcome::Response { .. } => Some("ok"),
        ForwardOutcome::Here { changed: true } => Some("owner_changed"),
        ForwardOutcome::Here { .. } => None,
        ForwardOutcome::TurnEnded => Some("no_owner"),
        ForwardOutcome::Unavailable => Some("unreachable"),
    }
}

/// A turn-mode call this layer may forward: the route and its verified claims.
struct Call {
    route: RouteKind,
    claims: kubeclaw_broker::DelegationClaims,
    turn_id: String,
}

/// `None` unless the request is a turn-mode call on one of the six routes with a token that verifies. Header-only: no query, no connect.
fn call_of(state: &GatewayState, req: &Request) -> Option<Call> {
    let route = route_of(req.uri().path())?;
    if *req.method() != route.method() {
        return None;
    }
    // Quiet: a bad token falls through to the handler, which logs the refusal once.
    let token = super::extract_token(req.headers()).ok()?;
    let claims = state.keyring.verify_delegation_with_exp(&token).ok()?.0;
    if claims.mode != DelegationMode::Turn {
        return None;
    }
    let turn_id = claims.turn_id.clone()?;
    Some(Call {
        route,
        claims,
        turn_id,
    })
}

pub(crate) async fn layer(
    State(state): State<Arc<GatewayState>>,
    req: Request,
    next: Next,
) -> Response {
    if state.forwarder().is_none() {
        return next.run(req).await;
    }
    if let Some(refusal) = wrong_instance(&state, &req) {
        return refusal;
    }
    let Some(call) = call_of(&state, &req) else {
        return next.run(req).await;
    };
    let admission = state.live_turns.admit(&call.turn_id, call.claims.epoch);
    let guarded = req.headers().contains_key(FORWARD_HEADER);
    match plan(guarded, admission) {
        Plan::Local => next.run(req).await,
        Plan::Refuse421(reason) => refuse_not_owner(&state, &call, reason),
        Plan::Forward => forward_call(&state, call, req, next).await,
    }
}

/// 421 for a turn route call that names another instance (R11 decision 3 / ruling 2 (M7)): before authentication, permits, audit or
/// the body. Active mode only (the caller checked the forwarder). Other routes are not forwarded and do not carry the header.
fn wrong_instance(state: &GatewayState, req: &Request) -> Option<Response> {
    let route = route_of(req.uri().path())?;
    let me = state.forwarder()?.me();
    if !addressed_elsewhere(req.headers(), me) {
        return None;
    }
    // Unauthenticated: debug only, so a caller cannot write a log line per request (`not_owner{reason="wrong_instance"}` counts it).
    tracing::debug!(route = ?route, "gateway call refused: it names another instance");
    metrics::record_not_owner("wrong_instance");
    Some(not_owner(route.shape()))
}

/// 421, before anything of the call is applied (the handler never runs). A fenced turn is stopped here.
fn refuse_not_owner(state: &GatewayState, call: &Call, reason: &'static str) -> Response {
    let why = state.live_turns.fenced_or_stale(&call.turn_id);
    if reason == "fenced" {
        state.live_turns.fence_turn(&call.turn_id);
    }
    tracing::info!(turn_id = %call.turn_id, reason, cause = why.unwrap_or("none"), "gateway call refused: this replica does not own the turn");
    metrics::record_not_owner(reason);
    not_owner(call.route.shape())
}

/// Takes the permits, buffers the body up to the route's cap and runs the forwarding sequence.
async fn forward_call(state: &Arc<GatewayState>, call: Call, req: Request, next: Next) -> Response {
    let shape = call.route.shape();
    let fwd = state.forwarder().expect("checked by the layer").clone();
    let pre_auth = if call.route == RouteKind::AgentRuns {
        None
    } else {
        match state.take_pre_auth() {
            Ok(p) => Some(p),
            Err(r) => return r.render(shape),
        }
    };
    let (parts, body) = req.into_parts();
    let bytes = match call.route.body_cap() {
        Some(cap) => match read_capped_body_with(state, &parts.headers, body, cap).await {
            Ok(b) => b,
            Err(r) => return r.render(shape),
        },
        None => bytes::Bytes::new(),
    };
    let permit = match take_permits(state, &call) {
        Ok(p) => p,
        Err(r) => return r.render(shape),
    };
    drop(pre_auth);
    let key = OwnerKey {
        turn_id: call.turn_id.clone(),
        agent_run: call
            .claims
            .agent_run
            .as_deref()
            .and_then(|r| uuid::Uuid::parse_str(r).ok()),
    };
    let peer_req = PeerRequest {
        method: parts.method.clone(),
        path_and_query: parts
            .uri
            .path_and_query()
            .map_or_else(|| parts.uri.path().to_owned(), |p| p.as_str().to_owned()),
        headers: passthrough_headers(&parts.headers),
        body: bytes.clone(),
    };
    let outcome = match fwd.forward(&key, Port::Gateway, peer_req).await {
        Ok(o) => o,
        Err(e) => {
            // The first owner lookup failed: "could not find out", never "no owner" and never a local fallback.
            tracing::warn!(error = %e, turn_id = %call.turn_id, "gateway forward: owner lookup failed");
            ForwardOutcome::Unavailable
        }
    };
    if let Some(label) = result_label(&outcome) {
        metrics::record_forwarded(label);
    }
    match outcome {
        ForwardOutcome::Response {
            response, owner, ..
        } => {
            tracing::info!(owner = %owner, turn_id = %call.turn_id, route = ?call.route, "gateway call forwarded");
            relay(response.status, response.headers, response.body, permit)
        }
        ForwardOutcome::Here { .. } => {
            // The handler takes its own permits.
            drop(permit);
            next.run(Request::from_parts(parts, Body::from(bytes)))
                .await
        }
        ForwardOutcome::TurnEnded => Reason::TurnEnded.render(shape),
        ForwardOutcome::Unavailable => owner_unavailable(shape),
    }
}

/// What a forwarded call holds until its stream ends.
type Held = Box<dyn std::any::Any + Send>;

/// The permits the route's own handler takes: a pool permit, or for agent runs the run-request total and the per-capability cap.
fn take_permits(state: &GatewayState, call: &Call) -> Result<Held, Reason> {
    match call.route.pool() {
        Some(pool) => Ok(Box::new(state.take_route(pool, &call.claims)?)),
        None => {
            let total = state.agent_run_permits.take_total()?;
            let cap = state.agent_run_permits.take_capability(&call.claims.via)?;
            Ok(Box::new((total, cap)))
        }
    }
}

/// The owner's answer, streamed, with the route permit held until the stream ends or is dropped (a disconnecting client drops it,
/// which closes the upstream request).
fn relay(
    status: axum::http::StatusCode,
    headers: axum::http::HeaderMap,
    body: Body,
    permit: Held,
) -> Response {
    let held =
        futures::stream::unfold((body.into_data_stream(), permit), |(mut s, p)| async move {
            s.next().await.map(|item| (item, (s, p)))
        });
    let mut resp = Response::new(Body::from_stream(held));
    *resp.status_mut() = status;
    *resp.headers_mut() = headers;
    // The owner counts the call under its real outcome; this replica's sample is the hop.
    resp.extensions_mut().insert(GatewayOutcome("forwarded"));
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_of_ignores_run_subpaths() {
        for p in [
            "/v1/agent-runs/abc",
            "/v1/agent-runs/abc/cancel",
            "/v1/agent-runs/",
        ] {
            assert_eq!(route_of(p), None, "{p}");
        }
    }

    #[test]
    fn route_of_names_exactly_the_six_turn_routes() {
        assert_eq!(route_of("/v1/messages"), Some(RouteKind::Messages));
        assert_eq!(route_of("/v1/embeddings"), Some(RouteKind::Embeddings));
        assert_eq!(route_of("/v1/chat/completions"), Some(RouteKind::Chat));
        assert_eq!(route_of("/mcp"), Some(RouteKind::Mcp));
        assert_eq!(route_of("/v1/agent-runs"), Some(RouteKind::AgentRuns));
        assert_eq!(
            route_of("/v1/attachments/abc"),
            Some(RouteKind::Attachments)
        );
        for other in [
            "/v1/notices",
            "/v1/tasks",
            "/v1/tasks/x",
            "/v1/tasks/x/extend",
            "/v1/tasks/x/cancel",
            "/v1/tasks/x/complete",
            "/v1/tasks/x/export-token",
            "/v1/exports",
            "/v1/exports/x",
            "/v1/tasks/self/progress",
            "/v1/egress-events",
            "/v1/service-token",
            "/healthz",
            "/v1/attachments",
            "/v1/attachments/",
            "/v1/attachments/a/b",
            "/v1/messages/",
            "/",
        ] {
            assert_eq!(route_of(other), None, "{other}");
        }
    }

    #[test]
    fn route_kinds_carry_the_handlers_shape_pool_and_cap() {
        assert_eq!(RouteKind::Chat.shape(), ErrorShape::OpenAi);
        assert_eq!(RouteKind::Embeddings.shape(), ErrorShape::OpenAi);
        assert_eq!(RouteKind::Messages.shape(), ErrorShape::Anthropic);
        assert_eq!(RouteKind::Mcp.pool(), Some(Pool::Mcp));
        assert_eq!(RouteKind::Chat.pool(), Some(Pool::Llm));
        assert_eq!(RouteKind::AgentRuns.pool(), None);
        assert_eq!(RouteKind::Messages.body_cap(), Some(4 * 1024 * 1024));
        assert_eq!(RouteKind::AgentRuns.body_cap(), Some(64 * 1024));
        assert_eq!(RouteKind::Attachments.body_cap(), None);
    }

    #[test]
    fn plan_serves_locally_when_admitted() {
        for guarded in [false, true] {
            assert_eq!(plan(guarded, Admission::Admitted), Plan::Local);
        }
    }

    #[test]
    fn plan_with_the_guard_header_never_forwards_and_refuses_421_for_every_non_admitted_state() {
        assert_eq!(plan(true, Admission::NotLive), Plan::Refuse421("not_live"));
        assert_eq!(plan(true, Admission::Fenced), Plan::Refuse421("fenced"));
    }

    #[test]
    fn plan_without_the_guard_asks_the_forwarder_for_every_non_admitted_state() {
        assert_eq!(plan(false, Admission::NotLive), Plan::Forward);
        assert_eq!(plan(false, Admission::Fenced), Plan::Forward);
    }

    #[test]
    fn outcomes_map_to_the_forwarded_metric_labels() {
        assert_eq!(result_label(&ForwardOutcome::TurnEnded), Some("no_owner"));
        assert_eq!(
            result_label(&ForwardOutcome::Unavailable),
            Some("unreachable")
        );
        assert_eq!(
            result_label(&ForwardOutcome::Here { changed: true }),
            Some("owner_changed")
        );
        assert_eq!(result_label(&ForwardOutcome::Here { changed: false }), None);
        let r = |retried| ForwardOutcome::Response {
            owner: uuid::Uuid::nil(),
            response: crate::forward::PeerResponse {
                status: axum::http::StatusCode::OK,
                headers: Default::default(),
                body: Body::empty(),
            },
            retried,
        };
        assert_eq!(result_label(&r(false)), Some("ok"));
        assert_eq!(result_label(&r(true)), Some("retried_ok"));
    }
}
