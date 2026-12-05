//! `POST /v1/delegated/approvals/:id/decision` (docs/specs/2026-12-05-v2-delegated-access.md D9, D10): a delegate approves or denies a
//! pending approval of a user who granted them `approvals_decide`, foreground (registry) or parked (stored).
//!
//! The order of the checks is the contract: login session (`403 session_required`) -> load the approval by id (registry, else the
//! stored row) -> the grant on its STORED owner ([`delegation::decide_access`]; no grant, wrong scope, the caller being the owner and an
//! unknown id all answer the one 404 of a missing id) -> the tool grant (`403 tool_grant_required`) -> the decision body (`400
//! invalid_decision`) -> the decision itself, bound to `arguments_sha256` exactly as an owner's (`409 arguments_mismatch`, `409
//! not_pending`; the first decider wins). An approval that is no longer pending is `409 not_pending` right after the grant check:
//! the tool grant only matters for what can still be decided.
//!
//! The decision runs through the owner's own machinery: the registry's `decide_by_id` with the owner as the principal (`IdCheck::Api`:
//! published, owned, digest), then for a parked request `decide_parked_route` with `Decider::Delegate` (the store re-checks the grant
//! inside its UPDATE). Only the surface differs: `Surface::Delegate` records `via` `delegate:<uuid>`, the resolution `delegate`, the
//! delegate and the grant on the row, with the audit principal still the owner.

#![allow(clippy::result_large_err)]

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use kubeclaw_store::approval_request::{self, Decider};
use kubeclaw_store::PrincipalId;
use serde_json::Value;
use uuid::Uuid;

use super::access::Authed;
use super::approval_api::{
    await_decision, decide_parked_route, internal, not_found, not_pending, parse_decision,
    parse_id, row_view, DecisionBody,
};
use super::delegated_approvals::{canonical_arguments, delegated_json};
use super::{AdminError, AdminJson, AdminState};
use crate::delegation::{self, Access, Subject, Target};
use crate::turn::approval::{
    ApprovalState, ApprovalView, DecideError, DelegateRef, IdCheck, Surface,
};

fn tool_grant_required() -> AdminError {
    AdminError::forbidden_because(
        "tool_grant_required",
        "deciding this approval needs your own grant to invoke its tool; it is read-only for you",
    )
}

/// The approval `id` as the registry or the store holds it, `None` for an unknown id.
async fn load(state: &AdminState, id: Uuid) -> Result<Option<ApprovalView>, AdminError> {
    if let Some((view, _)) = state.turns.approvals().get(id) {
        return Ok(Some(view));
    }
    let row = approval_request::get(&state.pool, id)
        .await
        .map_err(internal)?;
    match row {
        Some(row) => Ok(Some(row_view(state, &row).await)),
        None => Ok(None),
    }
}

/// The grant behind the decision, or the refusal: the checks of the module comment up to the body.
async fn authorize(
    state: &AdminState,
    caller: PrincipalId,
    view: &ApprovalView,
) -> Result<kubeclaw_store::access_grant::GrantRow, AdminError> {
    let pending = view.state == ApprovalState::Pending;
    let canonical = if pending {
        canonical_arguments(state, view).await
    } else {
        None
    };
    let subject = Subject {
        owner: view.principal.0,
        tool: &view.tool,
        source: &view.source,
        canonical_args: canonical.as_deref(),
    };
    let access = if pending {
        delegation::decide_access(&state.pool, state.policy.as_ref(), caller, &subject).await
    } else {
        // Nothing left to decide: only the grant matters, for who may be told the state.
        match delegation::can(
            &state.pool,
            caller,
            kubeclaw_store::access_grant::Scope::ApprovalsDecide,
            view.principal.0,
        )
        .await
        {
            Ok(Some(g)) if caller.0 != view.principal.0 => Ok(Access::Allowed(g)),
            Ok(_) => Ok(Access::NoGrant),
            Err(e) => Err(e),
        }
    };
    match access.map_err(internal)? {
        Access::NoGrant => Err(not_found()),
        Access::NoToolGrant => Err(tool_grant_required()),
        Access::Allowed(g) => Ok(g),
    }
}

/// `POST /v1/delegated/approvals/:id/decision`: `{decision: approve|deny, arguments_sha256}` as on the owner route. `200` with the
/// recorded approval (the delegated object), `202` when the gate has not acknowledged within the ack wait.
pub(crate) async fn decision_route(
    State(state): State<Arc<AdminState>>,
    authed: Authed,
    Path(id): Path<String>,
    AdminJson(body): AdminJson<DecisionBody>,
) -> Result<Response, AdminError> {
    let caller = delegation::require_session(&authed)?;
    let id = parse_id(&id)?;
    let view = load(&state, id).await?.ok_or_else(not_found)?;
    let grant = authorize(&state, caller, &view).await?;
    let decision = parse_decision(&body.decision)?;
    if view.state != ApprovalState::Pending {
        return Err(not_pending(view.state));
    }
    let label = Target::from_grant(&grant).label();
    let by = DelegateRef {
        id: caller,
        username: grant.delegate_username.clone(),
        grant_id: grant.id,
    };
    let surface = Surface::Delegate(by);
    let owner = view.principal;
    let (ack, acked) = tokio::sync::oneshot::channel();
    let decided = state.turns.approvals().decide_by_id(
        id,
        IdCheck::Api {
            principal: owner,
            arguments_sha256: &body.arguments_sha256,
        },
        decision,
        false,
        surface.clone(),
        Some(ack),
    );
    if matches!(decided, Err(DecideError::NotFound)) {
        let decider = Decider::Delegate {
            delegate: caller.0,
            grant_id: grant.id,
        };
        if let Some(v) = decide_parked_route(
            &state,
            id,
            decision,
            decider,
            &body.arguments_sha256,
            surface,
        )
        .await?
        {
            log_decision(caller, id, "recorded");
            return Ok((StatusCode::OK, Json(delegated_json(&v, &label))).into_response());
        }
    }
    let result = await_decision(&state, id, Some(owner.0), decided, acked).await;
    log_decision(
        caller,
        id,
        if result.is_ok() {
            "recorded"
        } else {
            "refused"
        },
    );
    let (status, v) = result?;
    Ok((status, Json::<Value>(delegated_json(&v, &label))).into_response())
}

fn log_decision(delegate: PrincipalId, id: Uuid, outcome: &str) {
    tracing::info!(delegate = %delegate.0, approval = %id, outcome, "delegated approval decision");
}
