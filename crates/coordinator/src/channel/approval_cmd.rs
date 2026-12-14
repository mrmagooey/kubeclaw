//! The chat surface of approval decisions: `/approve CODE`, `/deny CODE` and the structured approve/deny controls (plan R8 task 5).
//! Both decide the approval's ROW (`decide_live`, or `decide_parked` for a parked request), so any replica answers for any owner.

use kubeclaw_store::approval_request::{self, DecideOutcome, Decider, ParkedDecision};

use super::{
    approval_reply_async, decision_reply, Reply, TurnDeps, APPROVAL_USAGE_CODE,
    APPROVAL_USAGE_MESSAGE, NO_PENDING_APPROVAL_CODE, NO_PENDING_APPROVAL_MESSAGE,
};
use crate::turn::approval::{code_hash, CodeLimiter, Command, Decision, Surface};
use crate::turn::control::Owner;

/// What `/approve` answers for a parked request whose notice did not show the full arguments (A5): the owner is told where to approve.
const APPROVE_IN_UI_TEXT: &str = "Approve this request in the approval UI.";

fn failure() -> Reply<'static> {
    Reply::Error {
        code: NO_PENDING_APPROVAL_CODE,
        message: NO_PENDING_APPROVAL_MESSAGE,
    }
}

/// The reply to `/approve`, `/approve CODE`, `/deny CODE` and a usage hint, behind the idempotency check. Does not wait on the running
/// turn and writes nothing to history.
pub(super) async fn command_reply(
    deps: &TurnDeps,
    (instance_id, conversation_ref): (&str, &str),
    idem: &Option<String>,
    owner: &Owner,
    command: Command,
) -> Reply<'static> {
    approval_reply_async(deps, instance_id, idem, async {
        match command {
            Command::Usage => Reply::Error {
                code: APPROVAL_USAGE_CODE,
                message: APPROVAL_USAGE_MESSAGE,
            },
            Command::Decide {
                decision,
                code: None,
            } => decision_reply(false, decision),
            Command::Decide {
                decision,
                code: Some(code),
            } => decide_code(deps, instance_id, conversation_ref, owner, &code, decision).await,
        }
    })
    .await
}

/// The reply to a structured approve/deny control, behind the idempotency check.
pub(super) async fn control_reply(
    deps: &TurnDeps,
    (instance_id, conversation_ref): (&str, &str),
    idem: &Option<String>,
    owner: &Owner,
    (approval_id, arguments_sha256, decision): (&str, &str, Decision),
) -> Reply<'static> {
    approval_reply_async(deps, instance_id, idem, async {
        let decided = crate::turn::approval_decide::decide_control(
            deps,
            instance_id,
            conversation_ref,
            owner,
            approval_id,
            arguments_sha256,
            decision,
        )
        .await;
        decision_reply(decided, decision)
    })
    .await
}

/// `/approve CODE` and `/deny CODE`: one lookup among the owner's pending requests of exactly this instance and conversation (live or
/// parked; an anonymous owner matches only its own channel identity), then the decision on the row. Failed codes are counted per
/// (instance, conversation, principal) and a blocked key is refused before any lookup, even for a correct code; the anonymous principal
/// is never counted or blocked. Every failure is the one `no_pending_approval` reply, so a mismatch is never an oracle. Nothing here
/// logs the code.
pub(super) async fn decide_code(
    deps: &TurnDeps,
    instance_id: &str,
    conversation_ref: &str,
    owner: &Owner,
    code: &str,
    decision: Decision,
) -> Reply<'static> {
    let (principal, subject) = owner.parts();
    let counted = principal.0 != kubeclaw_store::ANONYMOUS_PRINCIPAL;
    let limiter = CodeLimiter::new(deps.pool.clone());
    if counted
        && limiter
            .blocked(instance_id, conversation_ref, principal.0, None)
            .await
    {
        return failure();
    }
    let hash = code_hash(&code.to_ascii_uppercase());
    let found = match approval_request::find_pending_by_code(
        &deps.pool,
        &hash,
        instance_id,
        conversation_ref,
        principal.0,
        subject,
    )
    .await
    {
        Ok(f) => f,
        Err(error) => {
            tracing::warn!(?error, instance_id = %instance_id, "looking up an approval by code failed");
            return failure();
        }
    };
    let Some(found) = found else {
        record_failure(
            &limiter,
            counted,
            instance_id,
            conversation_ref,
            principal.0,
        )
        .await;
        return failure();
    };
    if found.parked && decision == Decision::Approve && !found.channel_approve {
        return Reply::Ack(APPROVE_IN_UI_TEXT);
    }
    let decided = if found.parked {
        decide_parked_code(deps, instance_id, owner, &found, decision).await
    } else {
        crate::turn::approval_decide::decide_found_live(
            deps,
            instance_id,
            conversation_ref,
            owner,
            (found.id, &hash),
            decision,
        )
        .await
    };
    if decided {
        return decision_reply(true, decision);
    }
    record_failure(
        &limiter,
        counted,
        instance_id,
        conversation_ref,
        principal.0,
    )
    .await;
    failure()
}

async fn record_failure(
    limiter: &CodeLimiter,
    counted: bool,
    instance_id: &str,
    conversation_ref: &str,
    principal: uuid::Uuid,
) {
    if counted {
        limiter
            .record_failure(instance_id, conversation_ref, principal, None)
            .await;
    }
}

/// A5, A12: a PARKED request found by its code decides with the STORED digest of exactly the arguments that were shown, in one
/// transaction with the API (`decide_parked`); then SSE `Resolved` and the run-approvals metric from the stored row.
async fn decide_parked_code(
    deps: &TurnDeps,
    instance_id: &str,
    owner: &Owner,
    found: &kubeclaw_store::approval_notice::CodeMatch,
    decision: Decision,
) -> bool {
    let (parked_decision, outcome) = match decision {
        Decision::Approve => (ParkedDecision::Approve, "approved"),
        Decision::Deny => (ParkedDecision::Deny, "denied"),
    };
    let surface = Surface::Channel;
    let via = surface.via(instance_id);
    let principal = owner.principal();
    match approval_request::decide_parked(
        &deps.pool,
        found.id,
        parked_decision,
        Decider::Owner(principal.0),
        &found.arguments_sha256,
        surface.resolution().as_str(),
        &via,
    )
    .await
    {
        Ok(DecideOutcome::Decided { .. }) => {
            crate::turn::approval_row::announce_parked_resolution_or(
                &deps.pool,
                &deps.turn_control,
                found.id,
                outcome,
                None,
            )
            .await;
            true
        }
        Ok(_) => false,
        Err(error) => {
            tracing::warn!(?error, "deciding a parked approval from the channel failed");
            false
        }
    }
}

/// Test seam for [`decide_code`]: `Ok(ack text)`, or `Err(error code)` for every failure.
#[doc(hidden)]
pub async fn decide_code_result(
    deps: &TurnDeps,
    (instance_id, conversation_ref): (&str, &str),
    owner: &Owner,
    code: &str,
    decision: Decision,
) -> Result<&'static str, &'static str> {
    match decide_code(deps, instance_id, conversation_ref, owner, code, decision).await {
        Reply::Ack(text) => Ok(text),
        Reply::Error { code, .. } => Err(code),
    }
}
