//! `POST /v1/delegated/approvals/:id/decision` (docs/specs/2026-12-05-v2-delegated-access.md D9, D10): a delegate approves or denies a
//! pending approval of a user who granted them `approvals_decide`, foreground (registry) or parked (stored).
//!
//! The order of the checks is the contract: login session (`403 session_required`; the [`Session`] extractor, first, so an API key never
//! gets a 400) -> the strict query and body (`400 unknown_parameter`, `invalid_content_type`, `invalid_json`, `unknown_field`,
//! `missing_field`, `invalid_body`) -> load the approval by id (registry, else the
//! stored row) -> the grant on its STORED owner ([`delegation::decide_access`]; no grant, wrong scope, the caller being the owner and an
//! unknown id all answer the one 404 of a missing id) -> the tool grant (`403 tool_grant_required`) -> the decision body (`400
//! invalid_decision`) -> the decision itself, bound to `arguments_sha256` exactly as an owner's (`409 arguments_mismatch`, `409
//! not_pending`; the first decider wins). An approval that is no longer pending is `409 not_pending` right after the grant check:
//! the tool grant only matters for what can still be decided. Nothing is written before the grant check: the load only reads, and a
//! stale stored row is closed (as the owner route closes it) only after the grant on its owner was found.
//!
//! The decision runs through the owner's own machinery: the row's conditional write with the owner as the principal (`Check::Api`:
//! published, owned, digest), then for a parked request `decide_parked_route` with `Decider::Delegate` (the store re-checks the grant
//! inside its UPDATE). Only the surface differs: `Surface::Delegate` records `via` `delegate:<uuid>`, the resolution `delegate`, the
//! delegate and the grant on the row, with the audit principal still the owner.

#![allow(clippy::result_large_err)]

use std::sync::Arc;

use axum::extract::State;
use axum::response::{IntoResponse, Response};
use axum::Json;
use kubeclaw_store::access_grant;
use kubeclaw_store::approval_request::{self, Decider};
use kubeclaw_store::PrincipalId;
use serde_json::Value;
use uuid::Uuid;

use super::approval_api::{
    decide_and_answer, internal, not_found, not_pending, parse_decision, parse_id, row_view, Caller,
};
use super::delegated_approvals::{delegated_json, required_resources};
use super::strict::{AdminPath, NoParams, StrictJson, StrictQuery};
use super::{AdminError, AdminState};
use crate::delegation::{self, Access, Delegate, Session, Subject};
use crate::turn::approval::{ApprovalState, ApprovalView, DelegateRef, Surface};

/// Test hook: parks the decision of this approval id just before the grant re-check (`reached` is notified, then `go` awaited), so a
/// test can revoke the grant in exactly that window. `None` clears it.
#[cfg(any(test, feature = "test-hooks"))]
pub type PauseHook = (Uuid, Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>);

#[cfg(any(test, feature = "test-hooks"))]
static TEST_PAUSE: std::sync::Mutex<Option<PauseHook>> = std::sync::Mutex::new(None);

#[cfg(any(test, feature = "test-hooks"))]
pub fn set_test_pause_before_recheck(hook: Option<PauseHook>) {
    *TEST_PAUSE.lock().unwrap() = hook;
}

async fn pause_for_test(id: Uuid) {
    #[cfg(any(test, feature = "test-hooks"))]
    {
        let hook = TEST_PAUSE
            .lock()
            .unwrap()
            .clone()
            .filter(|(h, ..)| *h == id);
        if let Some((_, reached, go)) = hook {
            reached.notify_one();
            go.notified().await;
        }
    }
    #[cfg(not(any(test, feature = "test-hooks")))]
    let _ = id;
}

fn tool_grant_required() -> AdminError {
    AdminError::forbidden_because(
        "tool_grant_required",
        "deciding this approval needs your own grant for everything the call uses (its tool, and any agent profile, credential or volume); it is read-only for you",
    )
}

/// An approval as the route found it: the view, and whether it can still be decided at all (`pending` AND either held by the
/// registry, or stored `pending` and unexpired: its owner may be another replica; a `pending` row past its deadline is read as no longer pending). `row` is the stored row when
/// the registry does not hold the approval: its view is the plain stored one until [`settle`] runs.
struct Loaded {
    view: ApprovalView,
    decidable: bool,
    row: Option<approval_request::ApprovalRow>,
}

/// The approval `id` as the registry or the store holds it, `None` for an unknown id. Reads only: a stale stored row is closed by
/// [`settle`], after the grant check (F13, docs/reviews/2026-12-06-rbac-review-triage.md).
async fn load(state: &AdminState, id: Uuid) -> Result<Option<Loaded>, AdminError> {
    if let Some((view, _)) = state.turns.approvals().get(id) {
        let decidable = view.state == ApprovalState::Pending;
        return Ok(Some(Loaded {
            view,
            decidable,
            row: None,
        }));
    }
    let row = approval_request::get(&state.pool, id)
        .await
        .map_err(internal)?;
    // A refused request does not exist to a delegate (as to its owner).
    Ok(row.filter(|row| row.state != "refused").map(|row| {
        let view = ApprovalView::from(&row);
        // Any pending, unexpired row: the owner may be another replica (the decision is the row's conditional write).
        let decidable = view.state == ApprovalState::Pending
            && (view.parked || view.expires_at > chrono::Utc::now());
        Loaded {
            view,
            decidable,
            row: Some(row),
        }
    }))
}

/// The view after the grant check: for a stored row, `row_view` (the row as stored; it never writes). `decidable` stays as loaded.
fn settle(mut loaded: Loaded) -> Loaded {
    if let Some(row) = &loaded.row {
        loaded.view = row_view(row, chrono::Utc::now());
    }
    loaded
}

/// The state a not-decidable approval answers `409 not_pending` with: as stored, except that a `pending` row past its deadline is `expired`
/// (the owner route's answer for the same case).
fn settled_state(view: &ApprovalView) -> ApprovalState {
    if view.state == ApprovalState::Pending && view.expires_at <= chrono::Utc::now() {
        ApprovalState::Expired
    } else {
        view.state
    }
}

/// The grant behind the decision, or the refusal: the checks of the module comment up to the body.
async fn authorize(
    state: &AdminState,
    who: &Delegate<'_>,
    loaded: &Loaded,
) -> Result<access_grant::GrantRow, AdminError> {
    let view = &loaded.view;
    let required = if loaded.decidable {
        required_resources(state, view.id).await
    } else {
        None
    };
    let subject = Subject {
        owner: view.principal.0,
        required: required.as_deref(),
    };
    let access = if loaded.decidable {
        delegation::decide_access(&state.pool, who, &subject).await
    } else {
        // Nothing left to decide: only the grant matters, for who may be told the state.
        match delegation::can(
            &state.pool,
            who.id,
            access_grant::Scope::ApprovalsDecide,
            view.principal.0,
        )
        .await
        {
            Ok(Some(g)) if who.id.0 != view.principal.0 => Ok(Access::Allowed(Box::new(g))),
            Ok(_) => Ok(Access::NoGrant),
            Err(e) => Err(e),
        }
    };
    match access.map_err(internal)? {
        Access::NoGrant => Err(not_found()),
        Access::NoToolGrant => Err(tool_grant_required()),
        Access::Allowed(g) => Ok(*g),
    }
}

/// The decision body, strict (an unknown field is `400 unknown_field`).
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DecisionBody {
    decision: String,
    arguments_sha256: String,
}

/// `POST /v1/delegated/approvals/:id/decision`: `{decision: approve|deny, arguments_sha256}` as on the owner route. `200` with the
/// recorded approval (the delegated object); `202` is no longer produced.
pub(crate) async fn decision_route(
    State(state): State<Arc<AdminState>>,
    Session(caller): Session,
    AdminPath(id): AdminPath<String>,
    StrictQuery(_): StrictQuery<NoParams>,
    StrictJson(body): StrictJson<DecisionBody>,
) -> Result<Response, AdminError> {
    let id = parse_id(&id)?;
    let who = Delegate::new(state.policy.as_ref(), caller);
    let loaded = load(&state, id).await?.ok_or_else(not_found)?;
    let grant = authorize(&state, &who, &loaded).await?;
    let loaded = settle(loaded);
    let decision = parse_decision(&body.decision)?;
    let view = &loaded.view;
    if !loaded.decidable {
        return Err(not_pending(settled_state(view)));
    }
    let owner = view.principal;
    delegation::record_argument_delivery(&state.pool, owner.0, caller, id, grant.id)
        .await
        .map_err(internal)?;
    let by = DelegateRef {
        id: caller,
        username: grant.delegate_username.clone(),
        integration: grant.delegate_integration,
        grant_id: grant.id,
    };
    let decider = Decider::Delegate {
        delegate: caller.0,
        grant_id: grant.id,
    };
    pause_for_test(id).await;
    // An early check only: `decide_and_answer` reads the row before its conditional write, and the store's SQL re-checks the grant
    // atomically with that write, so a grant revoked in between still cannot decide.
    if !access_grant::decider_grant_holds(&state.pool, grant.id, caller.0, owner.0)
        .await
        .map_err(internal)?
    {
        return Err(not_found());
    }
    let result = decide_and_answer(
        &state,
        id,
        owner,
        decision,
        &body.arguments_sha256,
        decider,
        // The surface decides for a delegate; no key or session of the delegate's own is involved.
        Caller {
            surface: Surface::Delegate(by),
            credential: &crate::admin::Credential::Session,
        },
    )
    .await;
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
    let label = delegation::Target::from_grant(&grant).label();
    Ok((status, Json::<Value>(delegated_json(&v, &label, caller))).into_response())
}

fn log_decision(delegate: PrincipalId, id: Uuid, outcome: &str) {
    tracing::info!(delegate = %delegate.0, approval = %id, outcome, "delegated approval decision");
}
