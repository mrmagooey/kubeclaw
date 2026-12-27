//! Task creation from a capability `tools/call` result (spec §3.3). Runs in the turn loop's capability arm,
//! after a successful call. It NEVER returns an error: every failure degrades to a model-visible
//! `isError` result, so a task problem cannot fail the turn.

use super::meta::{parse_task_meta, TaskMeta};
use super::{
    audit_task, task_limit_text, TASK_ANONYMOUS_TEXT, TASK_ID_IN_USE_TEXT, TASK_QUOTA_TEXT,
    TASK_REGISTRATION_FAILED_TEXT,
};
use crate::quota::{self, QuotaDecision, QuotaKind};
use crate::turn::{TurnContext, TurnDeps};
use kubeclaw_store::capability::CapabilityRow;
use kubeclaw_store::registry::TaskBudgetDecl;
use kubeclaw_store::task::{self, CreateOutcome, NewTask, TaskRow};
use serde_json::{json, Value};

/// The reason of the deny audit row of a capability task start refused by the chain limit.
const CHAIN_LIMIT_AUDIT_REASON: &str = "chain_limit_reached";

enum Attach {
    Started(TaskRow),
    Existing(TaskRow),
    Replace(String),
    /// The turn is deeper than the chain limit: the result is replaced and the call is `quota_exceeded`.
    ChainRefused,
    Ignore,
}

fn append_text(result: &mut Value, text: String) {
    if let Some(content) = result.get_mut("content").and_then(Value::as_array_mut) {
        content.push(json!({"type": "text", "text": text}));
    }
}

fn error_result(text: &str) -> Value {
    json!({"content": [{"type": "text", "text": text}], "isError": true})
}

fn same_conversation(row: &TaskRow, ctx: &TurnContext) -> bool {
    row.principal == ctx.principal
        && row.channel_instance == ctx.channel_instance
        && row.conversation_ref == ctx.conversation_ref
}

/// `result` is the MCP-shaped `{content, isError}` the loop is about to normalise; `meta` the call's `_meta`.
pub async fn attach_task(
    deps: &TurnDeps,
    ctx: &TurnContext,
    capability: &CapabilityRow,
    result: &mut Value,
    meta: Option<&Value>,
    origin_tool: &str,
) -> Option<crate::turn::failure::FailureCode> {
    let meta = meta?;
    // Only a SUCCESSFUL result may start a task. `isError` is a bool the caller built itself.
    if result.get("isError") != Some(&Value::Bool(false)) {
        return None;
    }
    let parsed = match parse_task_meta(meta) {
        Ok(None) => return None,
        Ok(Some(m)) => m,
        Err(e) => {
            // The id is untrusted wire text: Debug-escaped and truncated; the description is never logged.
            let external_id: String = meta
                .get(super::META_KEY)
                .and_then(|m| m.get("external_id"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .chars()
                .take(64)
                .collect();
            tracing::warn!(
                capability = ?capability.name, rule = e.rule(), external_id = ?external_id,
                "ignoring a malformed kubeclaw/task _meta (no task created)"
            );
            return None;
        }
    };
    // Opt-in (D2): the manifest must declare uses.tasks.
    if !capability.uses.tasks {
        tracing::warn!(
            capability = ?capability.name,
            "ignoring kubeclaw/task _meta: the manifest does not declare uses.tasks"
        );
        return None;
    }
    let mut failure = None;
    match run(deps, ctx, capability, parsed, origin_tool).await {
        Ok(Attach::Started(row)) => append_text(
            result,
            format!("task {} started: {}{}", row.id.0, row.description, super::JOIN_HINT),
        ),
        Ok(Attach::Existing(row)) => append_text(
            result,
            format!(
                "task {} is {}: {}",
                row.id.0,
                row.status.as_str(),
                row.description
            ),
        ),
        Ok(Attach::Replace(text)) => *result = error_result(&text),
        Ok(Attach::ChainRefused) => {
            failure = Some(crate::turn::failure::FailureCode::QuotaExceeded);
            *result = error_result(crate::turn::agent::CHAIN_LIMIT_REACHED);
        }
        Ok(Attach::Ignore) => {}
        Err(e) => {
            tracing::error!(error = ?e, capability = ?capability.name, "registering a background task failed");
            *result = error_result(TASK_REGISTRATION_FAILED_TEXT);
        }
    }
    failure
}

async fn run(
    deps: &TurnDeps,
    ctx: &TurnContext,
    capability: &CapabilityRow,
    m: TaskMeta,
    origin_tool: &str,
) -> anyhow::Result<Attach> {
    // (1) The capability must be able to complete the task: an ACTIVE service principal.
    match kubeclaw_store::identity::service_principal_status(&deps.pool, &capability.name).await? {
        Some(status) if status == "active" => {}
        _ => {
            tracing::warn!(
                capability = ?capability.name,
                "ignoring kubeclaw/task _meta: the capability has no active service principal"
            );
            return Ok(Attach::Ignore);
        }
    }
    // (2) A duplicate (a retried tools/call): the same conversation gets the CURRENT state, anyone else an error.
    if let Some(existing) =
        task::find_by_external_id(&deps.pool, "capability", &capability.name, &m.external_id)
            .await?
    {
        return Ok(if same_conversation(&existing, ctx) {
            Attach::Existing(existing)
        } else {
            Attach::Replace(TASK_ID_IN_USE_TEXT.to_string())
        });
    }
    // (2b) A turn deeper than the chain limit starts no task: before the quota, so nothing is spent.
    if super::chain_limit_refused(
        deps.live_turns.chain_depth(&ctx.turn_id.0),
        deps.turn_control.agent_run_limits().max_chain_depth,
    ) {
        // No task row exists, so the deny is audited directly (best effort, like `audit_task`).
        if let Err(e) = kubeclaw_store::audit::insert_audit(
            &deps.pool,
            ctx.principal.0,
            "invoke",
            &format!("capability:{}", capability.name),
            "deny",
            CHAIN_LIMIT_AUDIT_REASON,
            Some(&task::via_label("capability", &capability.name)),
        )
        .await
        {
            tracing::warn!(error = ?e, capability = ?capability.name, "writing the chain-limit audit row failed");
        }
        return Ok(Attach::ChainRefused);
    }
    // (3) Quota is charged to the ORIGINAL principal, never to the service principal. The decision selects
    // `refuse` for the insert, so it must precede `create_task`: a token is therefore spent even when a
    // simultaneous identical retry wins the insert race or the insert errors (a retry that is already
    // visible was answered at step 2 for free). Accepted: there is no refund API, and the loss is one token.
    crate::turn::durable::admit(deps, ctx)?; // W26: owner admission before the consume
    let refuse = match quota::check_and_consume(
        &deps.pool,
        &ctx.principal,
        Some(&ctx.channel_instance),
        QuotaKind::TaskCreate,
    )
    .await?
    {
        QuotaDecision::Allow => None,
        QuotaDecision::Exceeded { .. } => Some("quota"),
        QuotaDecision::AnonymousDenied => {
            tracing::warn!(reason = crate::turn::ANONYMOUS_NO_BUCKET_REASON, instance_id = %ctx.channel_instance, "task creation refused: anonymous sender with no task_create bucket");
            Some("anonymous")
        }
    };
    // (4) The pinned context, never the capability's `_meta`.
    let fence = crate::turn::durable::fence_of(deps, &ctx.turn_id.0);
    let budget = TaskBudgetDecl::effective(capability.uses.task_budget.as_ref(), m.budget.as_ref());
    let outcome = task::create_task_for_turn(
        &deps.pool,
        &NewTask {
            chain_depth: deps.live_turns.chain_depth(&ctx.turn_id.0),
            source: "capability",
            id: None,
            global_cap: None,
            capability: &capability.name,
            external_id: &m.external_id,
            principal: ctx.principal,
            channel_instance: &ctx.channel_instance,
            conversation_ref: &ctx.conversation_ref,
            conversation_id: ctx.conversation.0,
            origin_turn_id: &ctx.turn_id.0,
            description: &m.description,
            deadline_seconds: m.deadline_seconds,
            refuse,
            origin_tool: Some(origin_tool),
            parent: None,
            scope_from: ctx.scope_task(),
            budget,
            max_running_per_principal: deps.turn_control.max_running_tasks_per_principal(),
        },
        fence.as_ref(),
    )
    .await?;
    Ok(match outcome {
        CreateOutcome::Created(row) => {
            audit_task(&deps.pool, &row, "allow", "task created").await;
            super::report_task_started(deps.turn_control.activity(), &row, "capability");
            Attach::Started(row)
        }
        // Lost a race with an identical retry: it is the same conversation by construction.
        CreateOutcome::Existing(row) => Attach::Existing(row),
        CreateOutcome::InUse => Attach::Replace(TASK_ID_IN_USE_TEXT.to_string()),
        // Only job creates pass a global cap and only an agent start sets `parent`; fail closed.
        CreateOutcome::CapacityReached
        | CreateOutcome::ParentNotRunning
        | CreateOutcome::ParentDeadlineTooClose
        | CreateOutcome::TooManyChildren
        | CreateOutcome::TaskBudgetExceeded
        | CreateOutcome::TaskLimit
        | CreateOutcome::TargetScopeRequired
        | CreateOutcome::TargetScopeConflict
        | CreateOutcome::TargetScopeTooLate => Attach::Replace(task_limit_text(deps.turn_control.max_running_tasks_per_principal())),
        CreateOutcome::Refused { row, reason } => {
            audit_task(
                &deps.pool,
                &row,
                "deny",
                &format!("task creation refused: {reason}"),
            )
            .await;
            Attach::Replace(match reason {
                "quota" => TASK_QUOTA_TEXT.to_string(),
                "anonymous" => TASK_ANONYMOUS_TEXT.to_string(),
                _ => task_limit_text(deps.turn_control.max_running_tasks_per_principal()),
            })
        }
    })
}
