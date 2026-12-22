//! The background branch of `POST /v1/agent-runs` (docs/specs/2026-12-22-v2-capability-background-runs.md 5.1, 5.7, section 6): a
//! capability holding a Task-mode delegation starts a run under its own running task. `agent_runs::run` has authenticated the token,
//! admitted the session, validated the body and checked the live `uses`; this module parses the `Idempotency-Key`, hands the request to
//! [`AgentLauncher::start_background`] and maps every [`BackgroundRunOutcome`] to its HTTP answer.
//!
//! No budget unit is taken here: the parent's nested-call unit is spent inside the store transaction that inserts the child, so a refused
//! start spends nothing. Every refusal after the principal is known writes a deny row through `refuse()` (the launcher's own policy
//! denial is already audited and writes no second row).
use super::agent_runs::{custom, permission_denied, unavailable};
use super::error::Reason;
use super::{refuse, task_id_of, GatewayState};
use crate::admin::run_view;
use crate::admin::userref::UserRefs;
use crate::turn::agent::capability_bg::{BackgroundRunOutcome, BackgroundRunRequest};
use crate::turn::agent::launcher::AgentLauncher;
use crate::turn::agent::RunBody;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use kubeclaw_broker::DelegationClaims;
use kubeclaw_store::agent_run::ChildRun;
use kubeclaw_store::audit;
use kubeclaw_store::PrincipalId;
use serde_json::{json, Map, Value};
use std::sync::Arc;

const KEY_TEXT: &str =
    "invalid_request_error: Idempotency-Key must be 1 to 128 visible ASCII characters";

/// The `Idempotency-Key` header: absent is `None`; present it is 1 to 128 visible ASCII characters, exactly once (the admin API's rule).
pub(crate) fn idempotency_key(headers: &HeaderMap) -> Result<Option<String>, Reason> {
    let bad = Reason::InvalidRequest(KEY_TEXT);
    let mut values = headers.get_all("idempotency-key").iter();
    let Some(first) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(bad);
    }
    let key = first.to_str().map_err(|_| bad)?;
    if crate::admin::agent_run_api::key_is_valid(key) {
        Ok(Some(key.to_string()))
    } else {
        Err(bad)
    }
}

/// The run object of a capability-started run without its result: `run_view::base`, the agent counters, `parent_task` and
/// `started_via`. The read routes add `result` and `result_source`; a start answer adds them as `null`.
pub(crate) fn view_json(child: &ChildRun, user: &Value) -> Map<String, Value> {
    let mut m = run_view::base(&child.run, user);
    run_view::agent_counters(&mut m, &child.run.row);
    m.insert(
        "parent_task".to_string(),
        json!({"id": child.parent_id, "external_id": child.parent_external_id}),
    );
    m.insert("started_via".to_string(), json!(child.run.row.started_via));
    m
}

/// The answer of a start: the run object with no result yet (202 for a new run, 200 for a replay, which shows the CURRENT state).
async fn run_response(state: &GatewayState, child: &ChildRun, status: StatusCode) -> Response {
    let principal = child.run.row.principal;
    // After the effect: a failed user lookup falls back to the unresolved reference, never to an error answer.
    let user = UserRefs::load_after_effect(&state.pool, vec![principal])
        .await
        .get(principal);
    let mut view = view_json(child, &user);
    view.insert("result".to_string(), Value::Null);
    view.insert("result_source".to_string(), Value::Null);
    (status, Json(Value::Object(view))).into_response()
}

/// An audited refusal with a caller-chosen status, type and text (the launcher's dynamic texts).
async fn audited_custom(
    state: &GatewayState,
    principal: PrincipalId,
    via: &str,
    resource: &str,
    reason: Reason,
    parts: (StatusCode, &str, &str),
) -> Result<Response, Reason> {
    match refuse(state, principal, via, resource, reason, None).await {
        Reason::Internal => Err(Reason::Internal),
        _ => Ok(custom(parts.0, parts.1, parts.2)),
    }
}

/// The audited refusal `reason`, or the 500 of a deny row that could not be written.
async fn refused(
    state: &GatewayState,
    principal: PrincipalId,
    via: &str,
    resource: &str,
    reason: Reason,
) -> Result<Response, Reason> {
    Err(refuse(state, principal, via, resource, reason, None).await)
}

/// Every outcome of the start, as its HTTP answer.
async fn answer(
    state: &GatewayState,
    principal: PrincipalId,
    via: &str,
    resource: &str,
    outcome: BackgroundRunOutcome,
) -> Result<Response, Reason> {
    match outcome {
        BackgroundRunOutcome::Started(child) => {
            Ok(run_response(state, &child, StatusCode::ACCEPTED).await)
        }
        BackgroundRunOutcome::Replayed(child) => {
            Ok(run_response(state, &child, StatusCode::OK).await)
        }
        // The policy check wrote the deny row, so there is no second one; otherwise the gateway writes it.
        BackgroundRunOutcome::NotAvailable {
            text,
            audited: true,
        } => Ok(custom(StatusCode::FORBIDDEN, "permission_error", &text)),
        BackgroundRunOutcome::NotAvailable {
            text,
            audited: false,
        }
        | BackgroundRunOutcome::Quota(text) => {
            permission_denied(
                state,
                principal,
                via,
                resource,
                Reason::NotPermitted,
                None,
                &text,
            )
            .await
        }
        BackgroundRunOutcome::Capacity(text) => {
            let parts = (
                StatusCode::TOO_MANY_REQUESTS,
                "rate_limit_error",
                text.as_str(),
            );
            audited_custom(
                state,
                principal,
                via,
                resource,
                Reason::ConcurrencyCap,
                parts,
            )
            .await
        }
        BackgroundRunOutcome::ParentNotRunning => {
            refused(state, principal, via, resource, Reason::TaskNotRunning).await
        }
        BackgroundRunOutcome::DeadlineTooClose => {
            refused(
                state,
                principal,
                via,
                resource,
                Reason::TaskDeadlineTooClose,
            )
            .await
        }
        BackgroundRunOutcome::TooManyRuns => {
            refused(state, principal, via, resource, Reason::TooManyRuns).await
        }
        BackgroundRunOutcome::TaskBudget => {
            refused(state, principal, via, resource, Reason::TaskBudgetExceeded).await
        }
        BackgroundRunOutcome::KeyUsed => {
            refused(state, principal, via, resource, Reason::IdempotencyKeyUsed).await
        }
        BackgroundRunOutcome::RequestInProgress => {
            refused(state, principal, via, resource, Reason::RequestInProgress).await
        }
        BackgroundRunOutcome::StartBusy => {
            refused(state, principal, via, resource, Reason::StartBusy).await
        }
        BackgroundRunOutcome::DatabaseBusy => {
            refused(state, principal, via, resource, Reason::DatabaseBusy).await
        }
        BackgroundRunOutcome::Unavailable => {
            unavailable(state, principal, via, resource, None).await
        }
        BackgroundRunOutcome::Internal => Err(Reason::Internal),
    }
}

/// Steps 7 and 8 onward of spec 5.1: the `Idempotency-Key`, then the launcher's start. Identity and the parent task come from the
/// verified claims (the row is the authority; `admit_session` has already checked the claims against it), never from the body.
pub(crate) async fn start(
    state: &Arc<GatewayState>,
    launcher: Arc<dyn AgentLauncher>,
    claims: DelegationClaims,
    principal: PrincipalId,
    body: RunBody,
    headers: &HeaderMap,
    uses: &kubeclaw_store::registry::Uses,
) -> Result<Response, Reason> {
    let via = claims.via.clone();
    let resource = format!("agent:{}", audit::scrub_audit_text(&body.profile, 64));
    let idempotency_key = match idempotency_key(headers) {
        Ok(key) => key,
        Err(reason) => return refused(state, principal, &via, &resource, reason).await,
    };
    let parent_task = task_id_of(&claims).ok_or(Reason::BadToken)?;
    let ceiling = uses
        .agent_entry(&body.profile)
        .and_then(kubeclaw_store::registry::AgentUse::ceiling)
        .map(<[String]>::to_vec);
    let outcome = launcher
        .start_background(BackgroundRunRequest {
            principal,
            via: via.clone(),
            parent_task,
            profile: body.profile,
            task: body.task,
            attachments: body.attachments,
            deadline_seconds: body.deadline_seconds,
            idempotency_key,
            ceiling,
            max_nested_calls: state.config.max_nested_calls_per_task,
        })
        .await;
    answer(state, principal, &via, &resource, outcome).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn headers(values: &[&[u8]]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for v in values {
            h.append("idempotency-key", HeaderValue::from_bytes(v).unwrap());
        }
        h
    }

    #[test]
    fn idempotency_key_rules() {
        assert_eq!(idempotency_key(&HeaderMap::new()).unwrap(), None);
        for ok in ["a".to_string(), "a".repeat(128), "k!~-_.:".to_string()] {
            assert_eq!(
                idempotency_key(&headers(&[ok.as_bytes()])).unwrap(),
                Some(ok)
            );
        }
        let long = "a".repeat(129);
        let bad: [&[u8]; 5] = [
            b"",
            b"two words",
            "caf\u{e9}".as_bytes(),
            long.as_bytes(),
            b"tab\there",
        ];
        for v in bad {
            assert_eq!(
                idempotency_key(&headers(&[v])),
                Err(Reason::InvalidRequest(KEY_TEXT)),
                "{v:?}"
            );
        }
        assert_eq!(
            idempotency_key(&headers(&[b"one", b"one"])),
            Err(Reason::InvalidRequest(KEY_TEXT))
        );
    }
}
