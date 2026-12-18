//! The activity routes in active mode (HA R10): a turn's detail and its per-turn event stream live in the buffer of the coordinator
//! that runs the turn, so a request that reaches another coordinator is sent on to the owner. The list needs no forward: it reads the
//! `turn` rows (see `activity_api::list_route`).
//!
//! The caller is authenticated before this module is reached (`reader_for` runs first in every handler), so an unauthenticated or
//! wrong-credential caller never causes an owner lookup or a connect. The request is sent with the caller's own headers (the session
//! or key travels unchanged), so the owner decides what the caller may see: a stranger gets the owner's `404 no such turn`, the same
//! answer as for an unknown turn. The answer streams back unbuffered (`Last-Event-ID` is a header and travels with the request).
//!
//! Note (HA-D24): the forward always speaks plain `http://` to the peer's admin port. That is correct because active mode refuses
//! listener TLS at startup (`replica::refuse_listener_tls`, exit 70); a peer trust design for TLS is a follow-up.
//!
//! What is not forwarded, and why:
//! - the unfiltered stream (`/v1/activity/events` without `turn`) shows the entries of this coordinator's own hub only (HA-D14);
//! - a request that carries the forward guard header is never forwarded again: the owner answers from its own hub, or `404`;
//! - the detail and stream of an ENDED turn answer `404` on a coordinator that does not hold it: the owner lookup (`owner_of_turn`) only
//!   finds unfinished turns, so an ended turn's buffer is served by its owner only (the list still shows it from its row, until the hub's
//!   retention). TODO(R11, active-mode gate): forward it, or document the gap, next to the item below;
//! - the detail and stream of a background or capability-started run (an entry with its own random turn id, which no `turn` row holds)
//!   answer `404` on a coordinator that does not hold it, and the delegated activity list and run events read the local hub only.
//!   TODO(R11, active-mode gate): forward them (they need the run id as the owner key) or document the gap before active mode is enabled.

use axum::body::Body;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use futures::StreamExt;
use kubeclaw_store::turn::ACTIVITY_ROWS_MAX;
use uuid::Uuid;

use super::error::AdminError;
use super::AdminState;
use crate::activity::access::{level_for, Reader};
use crate::activity::{EntryMeta, TurnSummary};
use crate::forward::{
    addressed_elsewhere, passthrough_headers, record_admin_forwarded, ForwardOutcome, OwnerKey,
    PeerRequest, Port, FORWARD_HEADER,
};

/// Sends the `GET` for `turn_id` to the coordinator that owns the turn and returns its answer, or `None` when the request is to be
/// answered here: no forwarder (single mode), a request that was forwarded already, a turn with no live owner, or one this coordinator
/// owns (the handler's own `404 no such turn`). `Some` is the owner's answer, or `503 owner_unavailable` when the owner could not be
/// reached after the forwarder's whole retry sequence (a frozen or dead owner never hangs the request). The handler calls this only when
/// its own hub has no entry visible to the caller.
///
/// `held` is what the answer keeps until its body ends or the caller disconnects (a stream permit): it is taken only when `Some` answer
/// streams back, so on `None` the caller still has it.
pub(super) async fn forward_detail<P: Send + 'static>(
    state: &AdminState,
    headers: &HeaderMap,
    uri: &Uri,
    turn_id: &str,
    held: &mut Option<P>,
) -> Option<Response> {
    let forwarder = state.forwarder.as_ref()?;
    if headers.contains_key(FORWARD_HEADER) {
        return None;
    }
    let key = OwnerKey {
        turn_id: turn_id.to_owned(),
        agent_run: None,
    };
    let req = PeerRequest {
        method: Method::GET,
        path_and_query: uri
            .path_and_query()
            .map_or_else(|| uri.path().to_owned(), |p| p.as_str().to_owned()),
        headers: passthrough_headers(headers),
        body: bytes::Bytes::new(),
    };
    let outcome = match forwarder.forward(&key, Port::Admin, req).await {
        Ok(o) => o,
        Err(e) => {
            tracing::warn!(error = %e, turn_id, "activity forward: owner lookup failed");
            ForwardOutcome::Unavailable
        }
    };
    match outcome {
        ForwardOutcome::Response { response, .. } => {
            record_admin_forwarded("ok");
            Some(
                relay(
                    response.status,
                    response.headers,
                    response.body,
                    held.take(),
                )
                .await,
            )
        }
        ForwardOutcome::Here { .. } => None,
        ForwardOutcome::TurnEnded => {
            record_admin_forwarded("no_owner");
            None
        }
        ForwardOutcome::Unavailable => {
            record_admin_forwarded("unreachable");
            Some(owner_unavailable().into_response())
        }
    }
}

/// 421 `not_owner` for a request to a forwarded activity route (a per-turn detail or the event stream) that names another instance
/// in `x-kubeclaw-forward-to`. The access middleware calls this before it authenticates. `None` in single mode (no forwarder), for
/// every other route and for a call that names this instance or none.
pub(super) fn wrong_instance(
    state: &AdminState,
    headers: &HeaderMap,
    template: &str,
) -> Option<AdminError> {
    let me = state.forwarder.as_ref()?.me();
    let forwarded = matches!(
        template,
        "/v1/activity/turns/:turn_id" | "/v1/activity/events"
    );
    (forwarded && addressed_elsewhere(headers, me)).then(|| {
        AdminError::new(
            StatusCode::MISDIRECTED_REQUEST,
            "not_owner",
            "this coordinator is not the instance the call names",
        )
    })
}

/// 503 in the admin error envelope: the owner could not be reached; the caller may retry.
fn owner_unavailable() -> AdminError {
    AdminError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "owner_unavailable",
        "the coordinator that runs this turn could not be reached",
    )
}

/// The owner's answer, streamed, with `held` kept until the body ends or the caller disconnects (which drops the upstream request). An
/// error answer is read whole, for at most `ERROR_BODY_MAX` bytes and `ERROR_BODY_WAIT`: a body over the cap, a read error or a stall
/// past the wait leaves an empty body. It is marked as an envelope only when it is JSON with a string `code` (what the owner's admin
/// router wrote); anything else (a proxy's page, a bare status, an empty body) is left unmarked for this router's net to wrap.
async fn relay<P: Send + 'static>(
    status: StatusCode,
    headers: HeaderMap,
    body: Body,
    held: P,
) -> Response {
    const ERROR_BODY_MAX: usize = 64 * 1024;
    const ERROR_BODY_WAIT: std::time::Duration = std::time::Duration::from_secs(5);
    let mut resp = if status.is_client_error() || status.is_server_error() {
        let bytes =
            tokio::time::timeout(ERROR_BODY_WAIT, axum::body::to_bytes(body, ERROR_BODY_MAX))
                .await
                .map(Result::unwrap_or_default)
                .unwrap_or_default();
        let enveloped = serde_json::from_slice::<serde_json::Value>(&bytes)
            .ok()
            .is_some_and(|v| v.get("code").is_some_and(serde_json::Value::is_string));
        let mut resp = Response::new(Body::from(bytes));
        if enveloped {
            resp.extensions_mut().insert(super::envelope::Enveloped);
        }
        resp
    } else {
        let stream =
            futures::stream::unfold((body.into_data_stream(), held), |(mut s, h)| async move {
                s.next().await.map(|item| (item, (s, h)))
            });
        Response::new(Body::from_stream(stream))
    };
    *resp.status_mut() = status;
    *resp.headers_mut() = headers;
    resp
}

/// The `turn` rows the list shows besides the local hub's entries (HA R10 decision 11): unfinished turns and ended ones within the hub's
/// retention that the local hub does not hold, as summaries without the buffer fields, limited to what `reader` may see. Every row
/// the reader may see is at `Status` level: detail needs the buffer, which only the owner has. Empty without a forwarder (single mode
/// reads the hub only and issues no query).
///
/// A turn row without a conversation id (admitted, not yet attached to its conversation) is not listed, exactly as the hub has no
/// entry for it before the conversation is known. The store filters by the reader (own turns, roster conversations; everything for an
/// operator) and puts unfinished turns first before its 512-row limit; an operator's list beyond 512 rows is cut (TODO(R11): keyset in
/// SQL).
pub(super) async fn row_summaries(
    state: &AdminState,
    reader: &Reader,
    conversation: Option<Uuid>,
    local_ids: &[String],
) -> Result<Vec<TurnSummary>, AdminError> {
    if state.forwarder.is_none() {
        return Ok(Vec::new());
    }
    let hub = state.turns.activity();
    let retention =
        chrono::Duration::from_std(hub.retention()).unwrap_or(chrono::Duration::days(1));
    let since = chrono::Utc::now() - retention;
    let members: Vec<Uuid> = reader.members.iter().copied().collect();
    let filter = if reader.admin {
        kubeclaw_store::turn::ActivityFilter::Operator
    } else {
        kubeclaw_store::turn::ActivityFilter::Reader {
            principal: reader.principal.0,
            members: &members,
        }
    };
    let rows = kubeclaw_store::turn::activity_rows(
        &state.pool,
        since,
        conversation,
        local_ids,
        filter,
        None,
        ACTIVITY_ROWS_MAX,
    )
    .await
    .map_err(|e| {
        tracing::error!(error = %e, "activity list: reading the turn rows failed");
        AdminError::internal()
    })?;
    Ok(rows
        .iter()
        .filter_map(|row| {
            let meta = EntryMeta::from_row(row)?;
            level_for(reader, &meta)?;
            Some(TurnSummary::from_row(&meta, row))
        })
        .collect())
}
