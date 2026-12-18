//! `POST /v1/peer/live-approvals` (HA R10 decision 9): another coordinator asks what this one's approval registry holds of some
//! pending live approvals (their canonical arguments and recorded resources), so a delegate, an owner or a stream served there can show them.
//!
//! Authentication is a peer token (`x-kubeclaw-peer`, `typ` and `aud` `coordinator-peer`, 30 s), checked BEFORE the body is read: a missing,
//! forged, expired or wrong-type token (an egress-report or a delegation token among them) is `401 invalid_token` and nothing is read. A
//! peer token can be replayed for its 30 s, so the endpoint stays read-only and narrow: it answers only for the ids asked, at most
//! [`LIVE_FETCH_MAX_IDS`] (more is `400 invalid_request_error`, and so is a malformed body), and only for entries the registry has
//! published and not expired (`ApprovalRegistry::get`); an id it does not hold is simply absent from the answer. The route is not behind the
//! forward layer (it is not a turn route and never forwards), and the answer's body is never logged.

use std::sync::Arc;

use axum::body::Body;
use axum::extract::State;
use axum::http::{header, HeaderMap, HeaderValue};
use axum::response::{IntoResponse, Response};
use axum::Json;
use kubeclaw_broker::peer_token::PeerVerify;
use serde::Deserialize;
use uuid::Uuid;

use super::error::Reason;
use super::permits::Pool;
use super::wire::read_capped_body_with;
use super::GatewayState;
use crate::admin::live_peer::LivePeer;
use crate::forward::{LIVE_FETCH_MAX_IDS, PEER_HEADER};

/// Body cap: 64 ids with their quotes and commas, with room to spare.
const BODY_CAP_BYTES: usize = 8 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Ask {
    ids: Vec<Uuid>,
}

pub(super) async fn live_approvals(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    match run(&state, headers, body).await {
        Ok(resp) => resp,
        Err(reason) => reason.into_response(),
    }
}

async fn run(
    state: &Arc<GatewayState>,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, Reason> {
    // Active mode only: a coordinator with no forwarder has no peers, so the route does not exist for it (nothing is read, no permit taken).
    if state.forwarder().is_none() {
        return Err(Reason::NotFound);
    }
    // A call that names another instance is refused before anything is taken or read (R11 decision 3 / ruling 2 (M7)).
    if crate::forward::addressed_elsewhere(&headers, state.forwarder().expect("checked above").me())
    {
        super::metrics::record_not_owner("wrong_instance");
        return Ok(crate::forward::not_owner(
            super::error::ErrorShape::Anthropic,
        ));
    }
    let pre_auth = state.take_pre_auth()?;
    let token = headers
        .get(PEER_HEADER)
        .and_then(|v| v.to_str().ok())
        .filter(|t| !t.is_empty())
        .ok_or(Reason::BadToken)?;
    if let Err(e) = state.keyring.verifying_only().verify_peer(token) {
        // The token itself is never logged.
        tracing::warn!(error = %e, "live approvals refused a peer token");
        return Err(Reason::BadToken);
    }
    let _route = state.promote(pre_auth, Pool::Other, "peer")?;
    let bytes = read_capped_body_with(state, &headers, body, BODY_CAP_BYTES).await?;
    let ask: Ask = serde_json::from_slice(&bytes).map_err(|_| {
        Reason::InvalidRequest("invalid_request_error: the body must be {\"ids\": [uuid, ...]}")
    })?;
    if ask.ids.len() > LIVE_FETCH_MAX_IDS {
        return Err(Reason::InvalidRequest(
            "invalid_request_error: at most 64 ids per request",
        ));
    }
    let entries = state
        .approvals()
        .map(|registry| LivePeer::local(registry, &ask.ids))
        .unwrap_or_default();
    let mut resp = Json(serde_json::json!({ "entries": entries })).into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(resp)
}
