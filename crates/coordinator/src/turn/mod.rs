//! The turn loop (architecture spec §7, steps 4-10) -- the single entry
//! point both inbound and originated turns converge on. Step 4 (loading or
//! creating/denying the conversation) is the caller's job; this module
//! takes an already-resolved `TurnContext` and never sees a wire message.

pub mod tools;

use crate::ids::{ConversationId, TurnId};
use crate::jobs::{JobResult, JobRunner, ToolInvocation};
use crate::llm::{CompletionRequest, LlmProvider, Message, Role, StreamEvent, ToolDef};
use crate::quota::{self, QuotaDecision, QuotaKind};
use futures::StreamExt;
use kubeclaw_policy::PolicyEngine;
use kubeclaw_store::conversation::{
    append_message, conversation_history, Message as StoreMessage, Role as StoreRole,
};
use kubeclaw_store::PrincipalId;
use std::sync::Arc;
use tools::{authorize_tool, visible_tool_list, BuiltinTool, ToolSource, VisibleTool};

/// An already-resolved turn: `conversation`, `principal`, `channel_instance`
/// and `conversation_ref` are pinned before `run_turn` is ever called.
/// Inbound turns resolve these from the wire message (architecture §7 steps
/// 1-4); originated turns (Task 7) resolve them from a `ScheduleRow`. Either
/// way `run_turn` itself never sees a wire message.
pub struct TurnContext {
    pub conversation: ConversationId,
    pub principal: PrincipalId,
    pub channel_instance: String,
    pub conversation_ref: String,
    pub turn_id: TurnId,
}

/// Routes `OutboundStart`/`OutboundChunk`/`OutboundEnd` to wherever the
/// conversation's channel actually is. Task 1's live gRPC connection
/// registry implements this over the real `ChannelService` stream; the
/// turn loop itself never touches gRPC, tonic, or a wire message.
#[async_trait::async_trait]
pub trait OutboundSink: Send + Sync {
    async fn send_start(&self, turn_id: &str, conversation_ref: &str) -> anyhow::Result<()>;
    async fn send_chunk(&self, turn_id: &str, text_delta: &str) -> anyhow::Result<()>;
    async fn send_end(
        &self,
        turn_id: &str,
        text: &str,
        error: Option<String>,
    ) -> anyhow::Result<()>;
}

pub struct TurnDeps {
    pub pool: sqlx::PgPool,
    pub policy: Arc<dyn PolicyEngine + Send + Sync>,
    pub llm: Arc<dyn LlmProvider>,
    pub jobs: Arc<dyn JobRunner>,
    pub outbound: Arc<dyn OutboundSink>,
    /// Coordinator built-ins (e.g. `kubeclaw/schedule_turn`, registered by
    /// Task 7). Empty is valid -- a coordinator with no built-ins wired in
    /// still runs a plain tool-calling turn.
    pub builtins: Vec<Arc<dyn BuiltinTool>>,
    pub model: String,
    /// Hard cap on conversation history length. Exceeding it is a turn
    /// error, never a silent truncation (M2a spec §2).
    pub history_cap: usize,
}

#[derive(Clone, Copy)]
enum RoleTag {
    User,
    Assistant,
    Tool,
}

fn history_to_transcript(history: Vec<StoreMessage>) -> Vec<(RoleTag, serde_json::Value)> {
    history
        .into_iter()
        .map(|m| {
            let tag = match m.role {
                StoreRole::User => RoleTag::User,
                StoreRole::Assistant => RoleTag::Assistant,
                StoreRole::Tool => RoleTag::Tool,
            };
            (tag, m.content)
        })
        .collect()
}

fn build_messages(transcript: &[(RoleTag, serde_json::Value)]) -> Vec<Message> {
    transcript
        .iter()
        .map(|(tag, content)| Message {
            role: match tag {
                RoleTag::User => Role::User,
                RoleTag::Assistant => Role::Assistant,
                RoleTag::Tool => Role::Tool,
            },
            content: content.clone(),
        })
        .collect()
}

fn role_str(tag: RoleTag) -> &'static str {
    match tag {
        RoleTag::User => "user",
        RoleTag::Assistant => "assistant",
        RoleTag::Tool => "tool",
    }
}

/// Architecture spec §7 step 7: `on_attachment` then `on_turn_pre`. A no-op
/// in M2a -- there is no MCP hook client yet (M2b). Named and called from
/// the exact point step 7 belongs, so M2b's real implementation slots in
/// here without moving anything around it.
fn run_hooks_noop() {}

fn job_result_to_content(result: JobResult) -> serde_json::Value {
    match result {
        JobResult::Ok(v) => v,
        JobResult::Error {
            exit_code,
            stderr_tail,
        } => serde_json::json!({
            "content": [{"type": "text", "text": format!("tool exited {exit_code}: {stderr_tail}")}],
            "isError": true,
        }),
        JobResult::Timeout => serde_json::json!({
            "content": [{"type": "text", "text": "tool timed out"}],
            "isError": true,
        }),
    }
}

async fn run_one_tool_call(
    deps: &TurnDeps,
    ctx: &TurnContext,
    visible: &[VisibleTool],
    name: &str,
    arguments: serde_json::Value,
) -> anyhow::Result<serde_json::Value> {
    if let QuotaDecision::Exceeded { retry_after_secs } = quota::check_and_consume(
        &deps.pool,
        &ctx.principal,
        Some(&ctx.channel_instance),
        QuotaKind::ToolInvocation,
    )
    .await?
    {
        return Ok(serde_json::json!({
            "content": [{"type": "text", "text": format!("quota exceeded for tool_invocation; retry after {retry_after_secs}s")}],
            "isError": true,
        }));
    }

    // Step 9: re-authorize. Grants can change mid-conversation; step 6
    // having shown this tool to the model does not make it still allowed.
    if !authorize_tool(deps.policy.as_ref(), ctx, name).await? {
        return Ok(serde_json::json!({
            "content": [{"type": "text", "text": format!("tool {name} is no longer authorized for this principal")}],
            "isError": true,
        }));
    }

    let Some(tool) = visible.iter().find(|t| t.name == name) else {
        // Reachable only if the model hallucinates a name it was never
        // shown -- `authorize_tool` just passed, but nothing in `visible`
        // (built from the very same check at step 6) matches.
        return Ok(serde_json::json!({
            "content": [{"type": "text", "text": format!("unknown tool {name}")}],
            "isError": true,
        }));
    };

    match &tool.source {
        ToolSource::Builtin(b) => match b.call(ctx, arguments).await {
            Ok(v) => Ok(v),
            Err(e) => Ok(serde_json::json!({
                "content": [{"type": "text", "text": format!("{e}")}],
                "isError": true,
            })),
        },
        ToolSource::Registry(manifest) => {
            let invocation = ToolInvocation {
                tool: name.to_string(),
                arguments,
                turn_id: ctx.turn_id.0.clone(),
                workspace: format!("/workspace/{}", ctx.turn_id.0),
            };
            let result = deps.jobs.run(manifest, &invocation, &ctx.principal).await?;
            Ok(job_result_to_content(result))
        }
    }
}

/// Bounds how many LLM-call/tool-call round trips a single turn may make
/// (architecture §7 steps 8-9). Without this, a model that keeps requesting
/// a tool -- whether the tool succeeds, fails, or is denied at step 9 --
/// drives an unbounded number of paid LLM calls and Kubernetes Job spawns:
/// nothing else in the loop terminates it, since quota (step 5) is checked
/// once per turn, a denial produces an `isError` *result* rather than
/// stopping the turn, and a principal with no `quota_bucket` row is
/// unrestricted by design (`quota.rs`'s own `ponytail:` note). Picked
/// generously so a legitimate multi-step tool chain never hits it in
/// practice; hitting it is a turn error to the channel, never a silent cutoff
/// of the model's output.
pub const MAX_TURN_ITERATIONS: usize = 25;

/// The body of a turn (architecture §7 steps 5-10), returning the final
/// assistant text on success. Every fallible step propagates via `?` --
/// `run_turn` below is the *only* place that turns an `Err` here into a
/// terminal message, so there is exactly one place that decides what the
/// channel is told and a future edit to this function cannot forget to call
/// `send_end` on some new error path.
async fn run_turn_body(
    deps: &TurnDeps,
    ctx: &TurnContext,
    user_message: Option<String>,
) -> anyhow::Result<String> {
    // Step 5: quota.
    if let QuotaDecision::Exceeded { retry_after_secs } = quota::check_and_consume(
        &deps.pool,
        &ctx.principal,
        Some(&ctx.channel_instance),
        QuotaKind::LlmTurn,
    )
    .await?
    {
        anyhow::bail!("quota exceeded for llm_turn; retry after {retry_after_secs}s");
    }

    if let Some(text) = &user_message {
        append_message(
            &deps.pool,
            ctx.conversation,
            "user",
            &serde_json::json!({"text": text}),
        )
        .await?;
    }

    // Step 6: visible tool list.
    let visible = visible_tool_list(&deps.pool, deps.policy.as_ref(), ctx, &deps.builtins).await?;

    // Step 7: hooks (M2b; no-op here).
    run_hooks_noop();

    let history = conversation_history(&deps.pool, ctx.conversation, deps.history_cap)
        .await
        .map_err(|e| {
            anyhow::anyhow!(
                "conversation history exceeds the configured cap of {}: {e}",
                deps.history_cap
            )
        })?;
    let mut transcript = history_to_transcript(history);

    deps.outbound
        .send_start(&ctx.turn_id.0, &ctx.conversation_ref)
        .await?;

    let tool_defs: Vec<ToolDef> = visible
        .iter()
        .map(|t| ToolDef {
            name: t.name.clone(),
            description: t.description.clone(),
            input_schema: t.input_schema.clone(),
        })
        .collect();

    let mut final_text = String::new();
    for _ in 0..MAX_TURN_ITERATIONS {
        // Step 8: LLM call via `LlmProvider`. Credentials are stamped by
        // the broker inside the provider impl (Task 3); this loop never
        // sees a provider API key.
        let req = CompletionRequest {
            model: deps.model.clone(),
            system: None,
            messages: build_messages(&transcript),
            tools: tool_defs.clone(),
            max_tokens: 4096,
        };
        let mut stream = deps.llm.complete(req).await?;

        let mut turn_text = String::new();
        let mut tool_calls: Vec<(String, String, serde_json::Value)> = Vec::new();
        while let Some(event) = stream.next().await {
            match event? {
                StreamEvent::TextDelta(delta) => {
                    turn_text.push_str(&delta);
                    deps.outbound.send_chunk(&ctx.turn_id.0, &delta).await?;
                }
                StreamEvent::ToolCall {
                    id,
                    name,
                    arguments,
                } => {
                    tool_calls.push((id, name, arguments));
                }
                StreamEvent::End { .. } => {}
            }
        }
        final_text.push_str(&turn_text);

        let assistant_content = serde_json::json!({
            "text": turn_text,
            "tool_calls": tool_calls.iter().map(|(id, name, args)| serde_json::json!({"id": id, "name": name, "arguments": args})).collect::<Vec<_>>(),
        });
        append_message(
            &deps.pool,
            ctx.conversation,
            role_str(RoleTag::Assistant),
            &assistant_content,
        )
        .await?;
        transcript.push((RoleTag::Assistant, assistant_content));

        if tool_calls.is_empty() {
            return Ok(final_text);
        }

        // Step 9: sequential within a turn (architecture spec §5) -- a
        // model emitting parallel tool calls is a stated but unbuilt
        // upgrade path, not something either JobRunner impl exercises yet.
        for (id, name, arguments) in tool_calls {
            let result = run_one_tool_call(deps, ctx, &visible, &name, arguments).await?;
            let tool_content =
                serde_json::json!({"tool_call_id": id, "name": name, "result": result});
            append_message(
                &deps.pool,
                ctx.conversation,
                role_str(RoleTag::Tool),
                &tool_content,
            )
            .await?;
            transcript.push((RoleTag::Tool, tool_content));
        }
    }

    anyhow::bail!(
        "turn exceeded the maximum of {MAX_TURN_ITERATIONS} LLM/tool round trips without completing"
    )
}

/// The single entry point both inbound and originated turns converge on
/// (architecture §7 step 4 onward). `ctx.conversation` is already loaded --
/// this function realises steps 5-10 only; step 4 (load-or-create for an
/// inbound turn, load-or-deny for an originated one) is the caller's job,
/// because the two entry points resolve it differently (M2a spec §6.2).
///
/// Guarantees a terminal `OutboundEnd` on every exit path, success or
/// failure (architecture §7.2: "a turn error to the channel", not silence).
/// `run_turn_body` propagates every fallible step via `?`; this function is
/// the one and only place that converts its `Result` into what the channel
/// is told, so no future error path inside the body can bypass it.
pub async fn run_turn(
    deps: &TurnDeps,
    ctx: TurnContext,
    user_message: Option<String>,
) -> anyhow::Result<()> {
    match run_turn_body(deps, &ctx, user_message).await {
        Ok(final_text) => {
            deps.outbound
                .send_end(&ctx.turn_id.0, &final_text, None)
                .await
        }
        Err(e) => {
            deps.outbound
                .send_end(&ctx.turn_id.0, "", Some(e.to_string()))
                .await
        }
    }
}
