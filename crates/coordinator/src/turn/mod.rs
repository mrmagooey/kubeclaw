//! The turn loop (architecture spec §7, steps 4-10) -- the single entry
//! point both inbound and originated turns converge on. Step 4 (loading or
//! creating/denying the conversation) is the caller's job; this module
//! takes an already-resolved `TurnContext` and never sees a wire message.

pub mod context;
pub mod hooks;
pub mod tools;

use crate::capability::CapabilityClient;
use crate::ids::{ConversationId, TurnId};
use crate::jobs::{JobResult, JobRunner, ToolInvocation};
use crate::llm::{CompletionRequest, LlmProvider, Message, Role, StreamEvent, ToolDef};
use crate::quota::{self, QuotaDecision, QuotaKind};
use crate::RouteOutcome;
use futures::StreamExt;
use kubeclaw_broker::KeyRing;
use kubeclaw_policy::PolicyEngine;
use kubeclaw_store::conversation::{
    append_message, conversation_history, Message as StoreMessage, Role as StoreRole,
};
use kubeclaw_store::PrincipalId;
use std::sync::Arc;
use tools::{
    authorize_capability, authorize_tool, visible_tool_list, BuiltinTool, ToolSource, VisibleTool,
};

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
    /// Records that `turn_id` belongs to `instance_id`, before this turn's
    /// first `send_*` call. An inbound turn resolves this from the wire
    /// connection it arrived on (`channel::mod`'s `handle_inbound`); an
    /// originated turn (Task 7) never had a wire connection at all, so
    /// `schedule::fire_one` (Task 10 fix) is the other, equally required
    /// caller -- without it, `send_end` below has no `instance_id` to route
    /// through and can never report `RouteOutcome::Delivered`, which is
    /// exactly the signal `fire_one` needs to clear `pending_delivery`.
    fn bind_turn(&self, turn_id: &str, instance_id: &str);
    async fn send_start(&self, turn_id: &str, conversation_ref: &str) -> anyhow::Result<()>;
    async fn send_chunk(&self, turn_id: &str, text_delta: &str) -> anyhow::Result<()>;
    /// Returns the `RouteOutcome` of routing the turn's terminal message --
    /// `Delivered` means a live channel connection actually received it;
    /// anything else (`Buffered`, `Deduped`, `UnknownInstance`) means it did
    /// not. Callers that care whether a result truly reached its channel
    /// (currently only `schedule::fire_one`) read this instead of inventing
    /// a second delivery-tracking mechanism.
    async fn send_end(
        &self,
        turn_id: &str,
        text: &str,
        error: Option<String>,
    ) -> anyhow::Result<RouteOutcome>;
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
    /// The coordinator's only client for capability (MCP) servers -- sibling
    /// to `jobs` and `llm` above. Always present; whether capability tools
    /// are ever actually listed is gated by `keyring`, not by this.
    pub capabilities: Arc<dyn CapabilityClient>,
    /// `None` means this coordinator cannot mint an identity token, so
    /// capability tools are never listed or called -- a coordinator that
    /// cannot prove who it's calling on behalf of must not call a
    /// capability anonymously (M2b Task 4 binding constraint).
    pub keyring: Option<KeyRing>,
    /// TTL stamped on every identity token minted for a capability call.
    pub capability_token_ttl: std::time::Duration,
    pub model: String,
    /// Hard cap on conversation history length. Exceeding it is a turn
    /// error, never a silent truncation (M2a spec §2).
    pub history_cap: usize,
    /// The verifier for `Inbound.signed_payload` when it carries an OIDC ID
    /// token (spec §2/§5, M2c Task 6). `None` when this deployment has no
    /// OIDC IdP configured (`CoordinatorConfig::oidc_issuer` etc. unset) --
    /// a channel whose manifest demands verified identity is refused in
    /// that case, and a `signed_payload` presented with no verifier
    /// configured is treated as unverifiable, never as absent.
    pub oidc: Option<Arc<crate::auth::OidcVerifier>>,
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

/// Builds one Anthropic `tool_result` content block from `result` --
/// `run_one_tool_call`'s return value, which is always the MCP
/// `CallToolResult` shape (`{"content": [...], "isError": bool}`), whether
/// it came from `job_result_to_content`, a builtin's own `Ok`/`Err`, or one
/// of the deny-path literals in `run_one_tool_call` itself. Every one of
/// those producers emits exactly one `{"type": "text", "text": ...}`
/// content block in practice, so this extracts that single string for the
/// wire's `content` field -- Anthropic accepts a plain string here just as
/// well as a nested block array, and a plain string is what `reference/
/// fake-llm`'s `first_tool_result_text` (and a real model) can read
/// directly, rather than a re-serialized JSON blob. Falls back to
/// stringifying the whole `content` array for any other shape, so an
/// unexpected result still round-trips as *something* rather than being
/// silently dropped.
fn tool_result_block(tool_use_id: &str, result: &serde_json::Value) -> serde_json::Value {
    let content = result
        .get("content")
        .and_then(|c| c.as_array())
        .and_then(|blocks| blocks.first())
        .and_then(|block| block.get("text"))
        .and_then(|t| t.as_str())
        .map(str::to_string)
        .unwrap_or_else(|| {
            result
                .get("content")
                .cloned()
                .unwrap_or(serde_json::Value::Null)
                .to_string()
        });
    let is_error = result
        .get("isError")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    serde_json::json!({
        "type": "tool_result",
        "tool_use_id": tool_use_id,
        "content": content,
        "is_error": is_error,
    })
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

    let Some(tool) = visible.iter().find(|t| t.name == name) else {
        // Reachable only if the model hallucinates a name it was never
        // shown -- step 6 never put it in `visible` in the first place.
        return Ok(serde_json::json!({
            "content": [{"type": "text", "text": format!("unknown tool {name}")}],
            "isError": true,
        }));
    };

    // Step 9: re-authorize. Grants can change mid-conversation; step 6
    // having shown this tool to the model does not make it still allowed.
    // A capability tool is re-authorized by its CAPABILITY (`capability:
    // <name>`), never by its qualified per-tool name -- the same scope
    // step 6 checked it at, so the two can never disagree.
    let still_authorized = match &tool.source {
        ToolSource::Capability { capability, .. } => {
            authorize_capability(deps.policy.as_ref(), ctx, &capability.name).await?
        }
        ToolSource::Registry(_) | ToolSource::Builtin(_) => {
            authorize_tool(deps.policy.as_ref(), ctx, name).await?
        }
    };
    if !still_authorized {
        return Ok(serde_json::json!({
            "content": [{"type": "text", "text": format!("tool {name} is no longer authorized for this principal")}],
            "isError": true,
        }));
    }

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
            // Logged here, not just propagated: an unexpected JobRunner
            // error (as opposed to a JobResult::Error/Timeout, both handled
            // above) ends the whole turn via `?`, and `anyhow::Error`'s
            // `Display` (what the channel and `send_end` ultimately see)
            // only shows the outermost `.context(...)` message, dropping
            // the underlying cause. This is the one place that cause is
            // still available, so it goes to the server log before it's
            // lost -- exactly what made a real cluster failure here
            // (Task 10) take multiple rebuild cycles to diagnose.
            let result = deps
                .jobs
                .run(manifest, &invocation, &ctx.principal)
                .await
                .inspect_err(|e| {
                    tracing::error!(error = ?e, tool = name, "tool Job run failed");
                })?;
            Ok(job_result_to_content(result))
        }
        ToolSource::Capability {
            capability,
            raw_tool_name,
        } => {
            // Unreachable in practice: `visible` only ever contains a
            // `Capability` source when `visible_tool_list` was given
            // `Some(keyring)` (see `tools::visible_tool_list`), and `deps`
            // here is the very same `deps` that built `visible`. Checked
            // anyway rather than `.expect()`-ing a keyring into existence --
            // a coordinator that cannot mint identity must not call a
            // capability anonymously, full stop, even on a path that
            // "shouldn't" be reachable.
            let Some(keyring) = deps.keyring.as_ref() else {
                return Ok(serde_json::json!({
                    "content": [{"type": "text", "text": format!("capability {} has no identity keyring configured", capability.name)}],
                    "isError": true,
                }));
            };

            // Identity comes from the pinned `TurnContext`, never from the
            // model-supplied `arguments` -- a model-controlled principal or
            // conversation_ref here would reopen the impersonation hole
            // M2a closed.
            let token = keyring
                .mint_identity(
                    &ctx.principal.0.to_string(),
                    &ctx.channel_instance,
                    &ctx.conversation_ref,
                    &capability.name,
                    deps.capability_token_ttl,
                )
                .inspect_err(|e| {
                    tracing::error!(error = ?e, capability = %capability.name, "minting capability identity token failed");
                })?;

            // A transport error becomes an `isError` result to the model,
            // not a turn error -- the model can recover from a failed tool
            // call, matching the Job path's behaviour above. Fail open per
            // architecture §7.2: a capability outage must not fail the turn.
            match deps
                .capabilities
                .call_tool(&capability.endpoint, &token, raw_tool_name, arguments)
                .await
            {
                Ok(result) => Ok(serde_json::json!({
                    "content": result.content,
                    "isError": result.is_error,
                })),
                Err(e) => {
                    tracing::warn!(error = ?e, capability = %capability.name, tool = %raw_tool_name, "capability tool call failed");
                    Ok(serde_json::json!({
                        "content": [{"type": "text", "text": format!("capability tool {name} failed: {e}")}],
                        "isError": true,
                    }))
                }
            }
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
        return Err(QuotaExceeded { retry_after_secs }.into());
    }

    if let Some(text) = &user_message {
        // Bare string, not `{"text": text}` (Task 10 fix): `Message.content`
        // is documented (crates/coordinator/src/llm/mod.rs) as "exactly
        // the JSON shape that has to go out over HTTP" -- `AnthropicProvider`
        // forwards it verbatim as the wire `content` field, and Anthropic's
        // Messages API takes a plain string or an array of content blocks
        // for user turns, never an arbitrary object. `FakeLlm` (used by
        // this crate's own integration tests) never inspects request
        // content at all, so this only ever surfaced once a shape-checking
        // fake (this task's `reference/fake-llm`) sat on the other end of
        // a real `AnthropicProvider` call.
        append_message(
            &deps.pool,
            ctx.conversation,
            "user",
            &serde_json::json!(text),
            None,
        )
        .await?;
    }

    // Step 6: visible tool list.
    let visible = visible_tool_list(
        &deps.pool,
        deps.policy.as_ref(),
        ctx,
        &deps.builtins,
        deps.capabilities.as_ref(),
        deps.keyring.as_ref(),
        deps.capability_token_ttl,
    )
    .await?;

    // Step 7: on_attachment then on_turn_pre (architecture §6.3).
    //
    // `on_attachment` has nothing to run over here: attachment payloads are
    // not yet threaded from the wire message into `TurnContext`/`run_turn`
    // (the blob server `config.rs` notes as unbuilt in M2a is the missing
    // piece) -- so there is no attachment content to check "only when the
    // turn actually has attachments" against. `run_hooks` for
    // `HookKind::OnAttachment` is fully implemented and unit-tested
    // (`capability_hooks.rs`); wiring it in here is a one-line call once an
    // attachment payload reaches this point.
    let injected_context =
        hooks::run_hooks(deps, ctx, hooks::HookKind::OnTurnPre, serde_json::json!({})).await?;

    let history = conversation_history(&deps.pool, ctx.conversation, deps.history_cap)
        .await
        .map_err(|e| {
            anyhow::anyhow!(
                "conversation history exceeds the configured cap of {}: {e}",
                deps.history_cap
            )
        })?;
    let mut transcript = history_to_transcript(history);
    // Injected context is appended in the order `run_hooks` returned it,
    // never persisted via `append_message` -- it is a per-turn contribution
    // from the capability, not part of the stored conversation history a
    // stale or since-revoked hook's output should not leak into later
    // turns.
    for content in injected_context {
        transcript.push((RoleTag::User, content));
    }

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
                StreamEvent::Usage { .. } => {}
            }
        }
        final_text.push_str(&turn_text);

        // Anthropic's real content-block array for an assistant turn (Task
        // 10 fix, same reasoning as the user message above): a `text`
        // block (only if the model actually said something) followed by
        // one `tool_use` block per call, never the ad-hoc
        // `{"text":..., "tool_calls":[...]}` object this used to build --
        // that shape is not valid `content` for a `role: "assistant"`
        // message on the wire, and a real (or realistic fake) provider
        // reading this back as history would see no text and no tool use
        // at all.
        let mut assistant_blocks: Vec<serde_json::Value> = Vec::new();
        if !turn_text.is_empty() {
            assistant_blocks.push(serde_json::json!({"type": "text", "text": turn_text}));
        }
        for (id, name, args) in &tool_calls {
            assistant_blocks.push(
                serde_json::json!({"type": "tool_use", "id": id, "name": name, "input": args}),
            );
        }
        let assistant_content = serde_json::json!(assistant_blocks);
        append_message(
            &deps.pool,
            ctx.conversation,
            role_str(RoleTag::Assistant),
            &assistant_content,
            None,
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
            // Anthropic's real content-block array for a tool result (Task
            // 10 fix): a `tool_result` block naming the `tool_use_id` it
            // answers, never the ad-hoc `{"tool_call_id":..., "name":...,
            // "result":...}` object this used to build. `wire_role`
            // (llm/anthropic.rs) already collapses `Role::Tool` to `"user"`
            // on the wire, matching Anthropic's convention that a tool
            // result is itself sent as a user-role message.
            let tool_content = serde_json::json!([tool_result_block(&id, &result)]);
            append_message(
                &deps.pool,
                ctx.conversation,
                role_str(RoleTag::Tool),
                &tool_content,
                None,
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
///
/// Returns the terminal message's `RouteOutcome` (Task 10 fix) -- on
/// *either* branch below, success or a turn error, since `fire_one` needs
/// to know whether a failed turn's error message actually reached the
/// channel just as much as it needs to know that for a successful one. A
/// schedule that wedges on its first failed turn is the same bug in a
/// different coat.
pub async fn run_turn(
    deps: &TurnDeps,
    ctx: TurnContext,
    user_message: Option<String>,
) -> anyhow::Result<RouteOutcome> {
    // No `?` anywhere in this match -- captured in `outcome` rather than
    // returned directly -- so step 10's `on_turn_post` below always runs
    // after `send_end`, on every exit path, and can never be skipped by a
    // future edit adding an early return here.
    let outcome = match run_turn_body(deps, &ctx, user_message).await {
        Ok(final_text) => {
            deps.outbound
                .send_end(&ctx.turn_id.0, &final_text, None)
                .await
        }
        Err(e) => {
            // Never relay `e`'s text to the channel: `run_turn_body` errors
            // can carry internal detail (catalog config, DB errors, job
            // failures -- e.g. `resolve_base_url_envs`'s "which has no
            // catalog entry" message) all the way up via `?`. Same rule
            // `channel::mod`'s identity/conversation failure paths and
            // `broker::proxy`'s `opaque_error` already enforce: full detail
            // to the log, a fixed generic message on the wire.
            tracing::error!(error = %e, turn_id = %ctx.turn_id.0, "run_turn_body failed");
            // A quota denial is the caller's own state, not internal detail,
            // and spec §7 requires it be distinguishable from a crash --
            // otherwise "anonymous has no bucket provisioned" is reported
            // identically to "the database is down".
            let wire = match e.downcast_ref::<QuotaExceeded>() {
                Some(q) => q.to_string(),
                None => TURN_ERROR_MESSAGE.to_string(),
            };
            deps.outbound.send_end(&ctx.turn_id.0, "", Some(wire)).await
        }
    };

    // Step 10: on_turn_post, after send_end, never before -- and its
    // result is discarded entirely, success or failure, so nothing that
    // runs after the turn's terminal message went out can change what the
    // turn reported.
    if let Err(e) = hooks::run_hooks(
        deps,
        &ctx,
        hooks::HookKind::OnTurnPost,
        serde_json::json!({}),
    )
    .await
    {
        tracing::warn!(error = %e, turn_id = %ctx.turn_id.0, "on_turn_post hook failed");
    }

    outcome
}

/// The fixed, generic message `run_turn` puts on the wire for every
/// `run_turn_body` error, in place of the error's own text -- same rule
/// `channel::mod`'s identity/conversation failure paths and
/// `broker::proxy`'s `opaque_error` already enforce. `pub` so tests can
/// assert against this exact string rather than duplicating the literal.
/// A quota denial, as a distinct type so `run_turn` can tell it apart from
/// an internal failure without string-matching an error message.
///
/// Spec §7 requires quota denials be distinguishable on the wire. They were
/// not: every `run_turn_body` error collapsed into `TURN_ERROR_MESSAGE`, so
/// an operator who enabled anonymous access but forgot to provision a bucket
/// saw exactly what a database outage produces. That makes a correctly
/// denied turn look like a broken one, and sends them debugging the wrong
/// thing.
///
/// Unlike the internal errors `TURN_ERROR_MESSAGE` exists to withhold, this
/// one is safe to surface: it describes the caller's own quota state and
/// leaks no catalog, schema or infrastructure detail.
#[derive(Debug)]
pub struct QuotaExceeded {
    pub retry_after_secs: u64,
}

impl std::fmt::Display for QuotaExceeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "quota exceeded; retry after {}s", self.retry_after_secs)
    }
}

impl std::error::Error for QuotaExceeded {}

pub const TURN_ERROR_MESSAGE: &str = "an internal error occurred while processing this turn";
