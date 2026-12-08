//! C7 (docs/specs/2026-12-07-v2-tool-execution-hardening.md C7-1..C7-3): a nested `/mcp` call to a gated tool, made during a user's live
//! Inbound turn, prompts that user through the turn's own approval gate instead of being refused.
//!
//! A prompt is possible only when ALL hold: the delegation is turn mode and not an agent run's; the turn registered an approval context
//! (`user_present` and no agent run, at the delegation's epoch); an approver is wired; the token's expiry can be read. Anything else keeps
//! the refusal of N1 step 10.

use super::mcp::{
    dial_until_end, is_error_result, tool_exit, CallPlan, Early, CODE_CANCELLED,
    TEXT_CALL_CANCELLED,
};
use super::{extract_token, run_of, GatewayApprover, GatewayState, NestedPrompt, NestedVerdict};
use crate::activity::event::RefusedBy;
use crate::turn::hooks::AskedGuard;
use axum::http::HeaderMap;
use kubeclaw_broker::{DelegationClaims, DelegationMode};
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;

/// The slice of the token's life kept free of a nested prompt: the callee needs it to answer and the caller to return the result.
const TOKEN_MARGIN: Duration = Duration::from_secs(10);

/// What a possible prompt needs: the approver and the turn's registered context, and the latest end of the wait.
pub(super) struct Possible {
    approver: Arc<dyn GatewayApprover>,
    context: crate::turn::live::ApprovalContext,
    turn_id: String,
    latest_end: tokio::time::Instant,
}

/// `Some` when a prompt can be shown for this call (see the module doc).
pub(super) fn possible(
    state: &GatewayState,
    claims: &DelegationClaims,
    headers: &HeaderMap,
) -> Option<Possible> {
    if claims.mode != DelegationMode::Turn || run_of(claims).is_some() {
        return None;
    }
    let turn_id = claims.turn_id.clone()?;
    let approver = state.approver()?;
    let context = state.live_turns.approval_context(&turn_id, claims.epoch)?;
    let exp_ms = super::mcp::token_exp(&extract_token(headers).ok()?)?.checked_mul(1000)?;
    let now_ms = i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_millis(),
    )
    .ok()?;
    let left = Duration::from_millis(u64::try_from(exp_ms.saturating_sub(now_ms)).unwrap_or(0))
        .saturating_sub(TOKEN_MARGIN);
    Some(Possible {
        approver,
        context,
        turn_id,
        latest_end: tokio::time::Instant::now() + left,
    })
}

/// The `reasons` of the row: the static gate, then one `guard_ask` per asking guard.
fn reasons(statically_gated: bool, asked: &[AskedGuard]) -> Value {
    let mut out = Vec::new();
    if statically_gated {
        out.push(json!({"kind": "approval_tools"}));
    }
    for a in asked {
        let mut r = json!({"kind": "guard_ask", "guard": a.capability});
        if let Some(m) = &a.reason {
            r["message"] = Value::String(m.clone());
        }
        out.push(r);
    }
    Value::Array(out)
}

/// Why the call is held for the user: the static gate, the guards that asked and the guard that rewrote the arguments.
#[derive(Clone, Copy)]
pub(super) struct Hold<'a> {
    pub statically_gated: bool,
    pub asked: &'a [AskedGuard],
    pub rewritten_by: Option<&'a str>,
}

/// Prompts the turn's user for this call and returns once it may be dialled. The wait runs under the turn's cancel watch (a turn that
/// ends drops the prompt, which resolves its row `turn_cancelled`) and the request deadline is stretched by the wait it allows.
pub(super) async fn gate(
    state: &GatewayState,
    claims: &DelegationClaims,
    principal: PrincipalId,
    plan: &CallPlan,
    p: &Possible,
    hold: &Hold<'_>,
) -> Result<(), Early> {
    let Hold {
        statically_gated,
        asked,
        rewritten_by,
    } = *hold;
    let prompt = NestedPrompt {
        turn_id: p.turn_id.clone(),
        context: p.context.clone(),
        tool: format!("{}__{}", plan.y, plan.raw),
        capability: plan.y.clone(),
        caller: claims.via.clone(),
        canon: crate::turn::approval::canonical_args(&plan.arguments),
        reasons: reasons(statically_gated, asked),
        asked: asked
            .iter()
            .map(|a| (a.capability.clone(), a.reason.clone()))
            .collect(),
        rewritten_by: rewritten_by.map(str::to_string),
        required: Some(vec![plan.resource.clone()]),
        latest_end: p.latest_end,
    };
    let _stretch = super::mcp::stretch_deadline(
        p.latest_end
            .saturating_duration_since(tokio::time::Instant::now()),
    );
    let Some(verdict) = dial_until_end(state, claims, p.approver.prompt(prompt)).await else {
        return Err(tool_exit(
            state,
            claims,
            principal,
            plan,
            CODE_CANCELLED,
            TEXT_CALL_CANCELLED,
        )
        .await);
    };
    match verdict {
        // The decision may have landed as the turn ended: a turn that is no longer live at the same epoch never dials.
        NestedVerdict::Proceed if state.live_turns.is_live_at(&p.turn_id, claims.epoch) => Ok(()),
        NestedVerdict::Proceed => Err(tool_exit(
            state,
            claims,
            principal,
            plan,
            CODE_CANCELLED,
            TEXT_CALL_CANCELLED,
        )
        .await),
        NestedVerdict::Refused { code, text } => Err(Early::Tagged {
            value: is_error_result(&text),
            code,
            by: Some(RefusedBy::Approval),
        }),
    }
}
