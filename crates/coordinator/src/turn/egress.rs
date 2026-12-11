//! Egress attribution of tool Jobs (docs/specs/2026-12-09-v2-egress-visibility.md V6): the Job's id is fixed and its `egress_workload`
//! row is committed BEFORE the Job is created, so every broker event carrying that id as its token workload can be attributed to the
//! user, turn, call and tool. A registration failure is logged and never fails the call: attribution is diagnostic, the tool is not.

use super::{TurnContext, TurnDeps};
use crate::jobs::ToolInvocation;
use kubeclaw_store::egress::{register_workload, Workload};
use uuid::Uuid;

/// Gives `inv` a Job id (keeping one a volume acquisition already set) and registers it for `tool`.
pub(crate) async fn register_job(
    deps: &TurnDeps,
    ctx: &TurnContext,
    tool: &str,
    call_id: Option<&str>,
    inv: &mut ToolInvocation,
) {
    let job_id = *inv.job_id.get_or_insert_with(Uuid::new_v4);
    register(deps, ctx, tool, call_id, job_id, None).await;
}

/// Registers a background task, whose broker token's workload is the task id.
pub(crate) async fn register_task(deps: &TurnDeps, ctx: &TurnContext, tool: &str, task_id: Uuid) {
    register(deps, ctx, tool, None, task_id, Some(task_id)).await;
}

async fn register(
    deps: &TurnDeps,
    ctx: &TurnContext,
    tool: &str,
    call_id: Option<&str>,
    job_id: Uuid,
    task_id: Option<Uuid>,
) {
    let w = Workload {
        job_id,
        principal: ctx.principal.0,
        turn_id: Some(ctx.turn_id.0.clone()),
        call_id: call_id.map(str::to_string),
        tool: Some(tool.to_string()),
        task_id,
        agent_run_id: ctx.agent_run(),
    };
    // W30: owner admission before the registration (and so before the Job it names): a fenced turn registers nothing.
    if super::durable::admit(deps, ctx).is_err() {
        tracing::info!(turn_id = %ctx.turn_id.0, tool, job = %job_id, "egress workload not registered: the turn is fenced");
        return;
    }
    if let Err(e) = register_workload(&deps.pool, &w).await {
        crate::gateway::metrics::registration_failed();
        tracing::warn!(error = ?e, tool, job = %job_id, "registering the egress workload failed; denied egress of this call will not be attributed");
    }
}
