//! `run_turn_body` and the phases extracted from it (docs/specs/2026-11-30-v2-god-module-split.md G4).

use super::*;

/// The body of a turn (architecture §7 steps 5-10), returning the final
/// assistant text on success. Every fallible step propagates via `?` --
/// `run_turn` below is the *only* place that turns an `Err` here into a
/// terminal message, so there is exactly one place that decides what the
/// channel is told and a future edit to this function cannot forget to call
/// `send_end` on some new error path.
pub(super) async fn run_turn_body(
    deps: &TurnDeps,
    ctx: &TurnContext,
    user_message: Option<String>,
    attachments: Vec<AttachmentRef>,
    trail: &TurnTrail,
    injections: Vec<TaskInjection>,
    group: Option<GroupInjection>,
    // When the turn's deadline drops this body (the summary call ends before it).
    deadline: tokio::time::Instant,
    tap: &ActivityTap,
    // `Some` for a turn resumed after a coordinator restart (docs/specs/2026-12-01-v2-turn-resume.md 10); `None` is every other turn and
    // leaves each stage below exactly as it was.
    resume: Option<&resume::ResumeEntry>,
) -> anyhow::Result<TurnOutput> {
    // The input of a CONTINUED resume is already committed (its rows, hooks aside): the stages that would commit it again are skipped.
    let continuing = resume.filter(|r| r.continues());
    // `send_start` first, before every other fallible step including the
    // quota check right below -- every channel adapter's own `turn_id ->
    // conversation_ref` binding (e.g. `reference/channel-matrix`'s
    // `TurnRooms`, `reference/channel-irc`'s `TurnTargets`) is populated
    // ONLY from `OutboundStart`, and `run_turn`'s wrapper sends a terminal
    // `OutboundEnd` on EVERY exit path, success or `?`-propagated error
    // alike (architecture §7.2: "a turn error to the channel", not
    // silence). `send_start` used to run much later in this function (only
    // once step 8's prompt was built), so any error on an earlier step --
    // most notably `QuotaDecision::AnonymousDenied`/`Exceeded` below --
    // produced an `OutboundEnd` with NO matching `OutboundStart`, which
    // every channel's own binding map logs and drops as unroutable
    // ("no known target ... dropping") -- silently discarding exactly the
    // turn error spec §7 requires be delivered. Found live: an unlinked
    // IRC user's turn denied by `check_and_consume`'s anonymous fail-closed
    // rule never got the not-permitted refusal posted back at all.
    // `reference/channel-matrix`'s own top-of-file doc comment already
    // documented this as the intended contract ("`send_start` is called
    // unconditionally for every turn, regardless of what a channel
    // declared for `streaming`") -- this restores it.
    deps.outbound
        .send_start(&ctx.turn_id.0, &ctx.conversation_ref)
        .await?;

    let charge = match resume {
        None => Charge::Full,
        Some(r) if r.continues() => Charge::Load,
        Some(_) => Charge::NoQuota,
    };
    let admitted = admit_input(deps, ctx, &attachments, charge).await.map_err(|e| resume::entry_error(continuing.is_some(), e))?;
    let AdmittedInput { owned_blobs, names, resolved, pending } = admitted;
    // Named, never `let _ =`: the guard must live to the end of this function (declaration order = drop order).
    let _pending = pending;

    // Before this turn's user message is appended (a synthetic result must directly follow its
    // assistant row): heal a history an earlier dead turn left wedged (spec §14 C4).
    // The typing indicator starts only now -- every refusal above (disabled principal, quota, anonymous denial,
    // attachment ownership) ends the turn without one. The guard lives in `trail` so the caller can `finish` it before the
    // terminal message, and a panic or abort drops it (-> one spawned false).
    let guard = presence::PresenceGuard::start_if_enabled(
        &deps.outbound,
        &ctx.turn_id.0,
        &ctx.conversation_ref,
    )
    .await;
    trail.set_presence(guard);

    // Spec 10.2 / 10.3: the state machine over the rows after the input. A dangling call is closed with the resume texts BEFORE the
    // generic close below would write its own; a stored final reply is sent again with no model call.
    let tail = match continuing {
        Some(r) => {
            let (tail, rows) = resume::load_tail(deps, ctx, r).await?;
            resume::close_dangling(deps, ctx, &rows, &tail).await?;
            if let resume::TailState::Reply { row_id } = tail.state {
                let reply = rows.iter().find(|m| m.id == row_id).ok_or_else(|| anyhow::anyhow!("the stored reply row vanished"))?;
                close_orphan_tool_uses(deps, ctx).await;
                return resume::resend_reply(deps, ctx, reply).await;
            }
            Some(tail)
        }
        None => None,
    };
    close_orphan_tool_uses(deps, ctx).await;

    // A continued turn's injection is committed already (spec 10.1 step 3): nothing is injected, the guard memo is fresh and the
    // follow-up's seeded result attachments are lost (10.4).
    let FollowupSeed { guard_authz, seeded_rich } = match continuing {
        Some(_) => FollowupSeed { guard_authz: hooks::GuardAuthz::default(), seeded_rich: None },
        None => inject_task_followups(deps, ctx, trail, injections, &group).await?,
    };

    let Prologue { visible, unavailable, native_documents, inbound_documents, injected_context, hook_links, consumed_shas, retained, retained_log, reply_text } =
        visible_tools_and_hook_seed(deps, ctx, &user_message, &owned_blobs, &resolved, &names, continuing).await?;
    // The user row is persisted only now: a message refused by a closed on_attachment, the audio check or a guard deny / closed
    // failure above never reaches the history (spec 7.2), and `load_context` below still sees it LAST.
    let current_message_id = match &user_message {
        // Spec 10.1 step 5: the stored input row stays the current message; nothing is persisted again.
        Some(_) if continuing.is_some() => continuing.and_then(|r| r.record.user_message_id),
        Some(text) => {
            let id = persist_user_row(deps, ctx, text, &owned_blobs, &names, &retained).await?;
            // D16: one line per stored item, only now that the row exists; never the text
            for r in &retained_log {
                tracing::info!(index = r.index, capabilities = ?r.capabilities, chars = r.chars, truncated = r.truncated, "retained text stored");
            }
            Some(id)
        }
        None => None,
    };

    // What this turn prompts with (spec §3/§7): the latest persisted
    // summary, if any, plus every message after it. Kept in memory and
    // pushed onto as the loop below appends rows, so ids and cut indices
    // always refer to real, already-committed rows -- and reloaded wholesale
    // after a compaction rather than patched in place, so it can never
    // drift from what a later turn (or this one, on its next prompt) would
    // load fresh from the database.
    let mut ctxw = load_context(&deps.pool, ctx.conversation).await?;
    // The operator system prompt, read once per turn; only the main loop's requests carry it.
    let system = system_prompt::effective_system_prompt(
        kubeclaw_store::registry::channel_instance_system_prompt(&deps.pool, &ctx.channel_instance)
            .await?
            .as_deref(),
        deps.default_system_prompt.as_deref(),
    );
    // The health notes ride the SYSTEM prompt (per turn, never persisted): `injected_context` is hook data, framed and spliced
    // before the turn's user message, and an operational note is not data a capability returned.
    let system = speaker::append_paragraph(system, tools::unavailable_notes_text(&unavailable));
    // Shared or unowned history is labelled per sender, and the system prompt names who this turn acts for (same per-turn rule).
    let speakers = speaker::plan(&deps.pool, ctx, current_message_id, &ctxw.messages, ctxw.summary.as_ref().map(|s| s.covers_through)).await?;
    let system = speaker::append_paragraph(system, speakers.as_ref().map(speaker::Speakers::system_line));
    // Pinned once, before this turn's loop appends anything -- see
    // `splice_prompt`'s doc comment for why injected hook context is
    // spliced at this point rather than the end of a growing tail.
    // A continued turn pins it to the last row of its input, not to the newest row (rows of its own earlier iterations follow it).
    let hook_mark = match continuing.and_then(|r| r.record.input_last_id) {
        Some(mark) => mark,
        None => ctxw.messages.last().map(|m| m.id).unwrap_or(0),
    };
    // Spec 4.1: the reply guards in scope, snapshotted once before the first delta. `Some` = a covered turn: no chunk is sent and
    // no unvetted model text is persisted until the verdict. An Err (manifest load) fails the turn like the other guard phases.
    let reply_plan = hooks::reply_hooks_in_scope(deps, ctx, &guard_authz).await?;
    let covered = reply_plan.is_some();
    // Spec 10.1 step 4 / R9: a covered (reply-guard) turn is not resumed.
    if continuing.is_some() && covered {
        return Err(resume::refused(resume_decide::Outcome::NotResumable));
    }
    let mut held_rows = held::HeldRows::default();
    // Docs/specs/2026-11-27-v2-channel-output.md O4: what this turn delivers and reports, resolved once. With the default settings and
    // an adapter that declares nothing this is `narrated` with no tool activity: today's behaviour.
    let out_eff = channel_output::resolve(deps, ctx, covered).await?;
    let activity = channel_output::ToolActivity::new(out_eff.tool_activity, out_eff.reply == kubeclaw_store::ReplyLevel::Summary);
    let thinking_frames = channel_output::ThinkingFrames::new(&out_eff);
    let narrated = out_eff.reply == kubeclaw_store::ReplyLevel::Narrated;
    // O6: interim text feeds the summary only when the operator's reply ceiling is `narrated`.
    let keep_interim = out_eff.reply == kubeclaw_store::ReplyLevel::Summary && out_eff.reply_ceiling == kubeclaw_store::ReplyLevel::Narrated;
    let mut interim_texts: Vec<String> = Vec::new();
    // Spec 10.2: the counters continue from the rows the crashed run left (A assistant rows, C tool calls).
    let (first_iteration, mut calls_so_far) = match &tail {
        Some(t) => (t.assistant_rows as usize, t.tool_calls as usize),
        None => (0, 0),
    };

    let tool_defs = request_tool_defs(deps, ctx, &visible, &ctxw);

    // Spec §4.1: the turn's rich side outputs. `images_enabled` is asked once.
    let images_enabled = deps.llm.supports_images_for(&deps.model);
    let mut turn_rich = seeded_rich.unwrap_or_default();
    turn_rich.prepend_links(hook_links);
    turn_rich.set_inbound_documents(inbound_documents);
    // The images the PROMPT inlines: `resolved` minus anything a hook consumed. `resolved` itself is untouched (the workspace and
    // the hooks already used it); a consumed image keeps its label and handle.
    let prompt_images: std::borrow::Cow<'_, HashMap<String, String>> = if consumed_shas.is_empty() {
        std::borrow::Cow::Borrowed(&resolved)
    } else {
        std::borrow::Cow::Owned(
            resolved
                .iter()
                .filter(|(sha, _)| !consumed_shas.contains(*sha))
                .map(|(sha, data)| (sha.clone(), data.clone()))
                .collect(),
        )
    };
    let mut final_text = String::new();
    let approvals = approval::TurnApprovals::default(); // outlives the iterations: a refusal holds for the whole turn
    for iteration in first_iteration..MAX_TURN_ITERATIONS {
        // Tool batches are numbered from 1: the iteration that produced the batch (notice positions, 9.2 of the parallel tool calls spec).
        // This is also the T7 `ThinkingDelta.model_call`: exactly one `complete()` per iteration, and a call without thinking
        // (fallback) still consumes its number.
        let batch_no = u32::try_from(iteration + 1).unwrap_or(u32::MAX - 1);
        // Step 8: LLM call via `LlmProvider`. Credentials are stamped by
        // the broker inside the provider impl (Task 3); this loop never
        // sees a provider API key. `build_prompt` compacts inline, before
        // this call, whenever the estimate crosses the threshold (spec §7).
        let (messages, call_thinking) = build_prompt(
            deps,
            ctx,
            &mut ctxw,
            deps.context_window_tokens,
            hook_mark,
            &injected_context,
            &tool_defs,
            system.as_deref(),
            current_message_id,
            &prompt_images,
            &native_documents,
            turn_rich.model_images(),
            turn_rich.model_documents(),
            &held_rows,
            deps.thinking_budget,
            speakers.as_ref(),
        )
        .await?;
        let req = CompletionRequest {
            model: deps.model.clone(),
            system: system.clone(),
            messages,
            tools: tool_defs.clone(),
            max_tokens: deps.max_output_tokens,
            thinking_budget: call_thinking,
        };
        let StreamedReply { mut turn_text, mut tool_calls, measured, stop_reason, thinking_blocks } =
            consume_model_stream(deps, ctx, trail, tap, req, batch_no, &visible, thinking_frames.as_ref(), call_thinking, covered, narrated).await?;
        let mut cut_off = false;
        if is_output_truncation(stop_reason.as_deref()) {
            // B4: EVERY tool call of this response is dropped, complete or not (a cut block whose JSON happens to parse is
            // indistinguishable from a whole one). Clearing BEFORE `assistant_blocks` is built means the stored row, the in-memory tail
            // and a covered turn's `full_content` carry no `tool_use`, and the existing empty-`tool_calls` branches end the turn.
            tool_calls.clear();
            // The marker joins the turn text BEFORE `final_text` and any reply guard see it; an uncovered turn also streams it.
            turn_text.push_str(OUTPUT_LIMIT_MARKER);
            cut_off = true;
            if !covered && narrated {
                deps.outbound.send_chunk(&ctx.turn_id.0, OUTPUT_LIMIT_MARKER).await?;
            }
            OUTPUT_LIMIT_TRUNCATIONS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            tracing::warn!(
                turn_id = %ctx.turn_id.0, limit = deps.max_output_tokens,
                "model reply cut off at the output limit; tool calls of this response dropped"
            );
        }
        final_text.push_str(&turn_text);

        let full_content = assistant_content(thinking_blocks, &turn_text, &tool_calls);
        if tool_calls.is_empty() {
            if let Some(plan) = &reply_plan {
                // O7: the guard reviews the text that will be delivered (narrated: the joined text; final: the last call's; summary: the
                // summary, generated here, before the guard).
                let trigger = if out_eff.reply == kubeclaw_store::ReplyLevel::Summary { delivery_trigger(&user_message, &ctxw) } else { String::new() };
                let delivery = channel_output::deliver(
                    deps,
                    ctx,
                    trail,
                    channel_output::DeliveryInput {
                        eff: &out_eff,
                        joined: std::mem::take(&mut final_text),
                        last: &turn_text,
                        interim: &interim_texts,
                        cut: cut_off,
                        trigger: &trigger,
                        activity: activity.as_ref(),
                        deadline,
                    },
                )
                .await;
                // The final response of a covered turn: the reply phase decides what is persisted and delivered (spec 4.3). This
                // runs inside the body, so a cancel or the deadline drops it with no model text sent or stored.
                return finish_covered_turn(
                    deps,
                    ctx,
                    trail,
                    plan,
                    &held_rows,
                    CoveredFinal {
                        full_content,
                        measured,
                        final_text: delivery.text,
                        summary: delivery.summary,
                        summary_mode: out_eff.reply == kubeclaw_store::ReplyLevel::Summary,
                        rich: turn_rich,
                        text: reply_text.clone(),
                    },
                )
                .await;
            }
        }
        let assistant_id =
            persist_assistant_row(deps, ctx, trail, &mut ctxw, &mut held_rows, covered, &turn_text, full_content, measured).await?;

        if tool_calls.is_empty() {
            // Docs/specs/2026-11-27-v2-channel-output.md section 3.1 / O8: the final row is stored; a `summary` turn then generates its
            // summary (inside the guarded body, so a cancel or the deadline drops it) and stores it on that row. A missing summary is
            // safe: History fails closed (O9).
            let trigger = if out_eff.reply == kubeclaw_store::ReplyLevel::Summary { delivery_trigger(&user_message, &ctxw) } else { String::new() };
            let delivery = channel_output::deliver(
                deps,
                ctx,
                trail,
                channel_output::DeliveryInput {
                    eff: &out_eff,
                    joined: final_text,
                    last: &turn_text,
                    interim: &interim_texts,
                    cut: cut_off,
                    trigger: &trigger,
                    activity: activity.as_ref(),
                    deadline,
                },
            )
            .await;
            if let Some(summary) = &delivery.summary {
                store_delivered_summary(deps, ctx, assistant_id, summary).await;
            }
            return finish_turn(deps, ctx, assistant_id, delivery.text, turn_rich).await;
        }
        if keep_interim && !turn_text.is_empty() {
            interim_texts.push(turn_text.clone());
        }

        // Step 9: the calls of this reply in call order, as segments (docs/specs/2026-11-08-v2-parallel-tool-calls.md 7): a maximal run of
        // opted-in calls is a parallel segment, every other call is a serial segment of one. `KUBECLAW_TURN_TOOL_CONCURRENCY=1` makes
        // every segment serial.
        let env = CallEnv {
            deps,
            ctx,
            visible: &visible,
            owned_blobs: &owned_blobs,
            resolved: &resolved,
            approvals: &approvals,
            guard_authz: &guard_authz,
            trail,
            meta: tools::CallMeta { group_size: tool_calls.len() },
            batch: batch_no,
            transcript: Transcript::Conversation(ctx.conversation, durable::fence_of(deps, &ctx.turn_id.0)),
            window: deps.context_window_tokens, model: &deps.model,
            run_gate: None,
            parked: None,
            run_deadline: None,
            activity: activity.as_ref(),
            call_base: u32::try_from(calls_so_far).unwrap_or(u32::MAX),
            tap,
            call_deadline: Some(deadline),
            background_task: None,
        };
        calls_so_far += tool_calls.len();
        drive_turn_batch(env, &tool_calls, &mut ctxw, &mut turn_rich, images_enabled).await?;
    }

    Err(round_trip_limit(deps, ctx).await)
}

/// The error a turn ends with at its round-trip limit. It names the tasks this turn started that are still running (read by turn id,
/// so a resumed turn that is already at its limit still finds those of its earlier execution); a read error names none.
async fn round_trip_limit(deps: &TurnDeps, ctx: &TurnContext) -> anyhow::Error {
    let running_tasks = match kubeclaw_store::task::running_ids_of_turn(&deps.pool, &ctx.channel_instance, &ctx.conversation_ref, &ctx.turn_id.0).await {
        Ok(ids) => ids.into_iter().map(|id| id.0).collect(),
        Err(e) => {
            tracing::warn!(turn_id = %ctx.turn_id.0, error = %e, "reading the running tasks of a turn at its round-trip limit failed");
            Vec::new()
        }
    };
    anyhow::Error::new(super::RoundTripLimit { running_tasks })
}

/// What `visible_tools_and_hook_seed` hands back: the step 6 tool list and the step 7 hook outputs.
struct Prologue {
    visible: Vec<tools::VisibleTool>,
    unavailable: Vec<String>,
    native_documents: HashSet<String>,
    inbound_documents: Vec<(String, u64)>,
    injected_context: Vec<serde_json::Value>,
    hook_links: Vec<rich::ConsultedLink>,
    consumed_shas: HashSet<String>,
    retained: Vec<kubeclaw_store::attachment::RetainedText>,
    retained_log: Vec<RetainedLog>,
    reply_text: Option<String>,
}

/// Steps 6 and 7 of `run_turn_body`: the visible tool list, the `on_attachment` hooks and the `on_turn_pre` seed.
async fn visible_tools_and_hook_seed(
    deps: &TurnDeps,
    ctx: &TurnContext,
    user_message: &Option<String>,
    owned_blobs: &[kubeclaw_store::attachment::BlobRow],
    resolved: &HashMap<String, String>,
    names: &HashMap<String, String>,
    continuing: Option<&resume::ResumeEntry>,
) -> anyhow::Result<Prologue> {
    // Step 6: visible tool list.
    let visible_tools = visible_tool_list_with_agent_models(
        &deps.pool,
        deps.policy.as_ref(),
        ctx,
        &deps.builtins,
        deps.capabilities.as_ref(),
        deps.keyring.as_ref(),
        deps.capability_token_ttl,
        &deps.health,
        Some((deps.model.as_str(), deps.turn_control.agent_run_limits().allowed_models.as_slice())),
        Some(sandbox::SandboxOffer { enabled: deps.turn_control.sandbox_exec(), warm: deps.turn_control.sandbox_warm(), exports: deps.turn_control.exports().is_some(), approval_reachable: agent::user_present(ctx), jobs: deps.jobs.as_ref(), volumes: volume::available(deps), scope_task: None }),
    )
    .await?;
    let (visible, unavailable) = (visible_tools.tools, visible_tools.unavailable);

    // Step 7: on_attachment (A9), then on_turn_pre (architecture §6.3).
    //
    // Injected context is never persisted via `append_message` -- it is a
    // per-turn contribution from the capability, not part of the stored
    // conversation history: a stale or since-revoked hook's output must
    // not leak into later turns. It is instead spliced into every prompt
    // this turn builds, by `splice_prompt` via `hook_mark` below.
    // The one exception is text an opted-in `on_attachment` hook returns in `_meta["kubeclaw/retain"]`: it is stored with the
    // attachment binding in the user-row transaction (docs/specs/2026-11-08-v2-retained-attachment-text.md) and only ever read
    // back through `kubeclaw/read_attachment`; it is never spliced into a prompt, except the built-in fallback's `kubeclaw/stt` transcript, which later
    // turns and compaction show inline next to the note (`stt::history_transcripts`).
    let HookSeed { native_documents, inbound_documents, mut injected_context, mut hook_links, consumed_shas, retained, retained_log } =
        run_attachment_hooks(deps, ctx, owned_blobs, resolved, names, continuing.is_some()).await.map_err(|e| resume::entry_error(continuing.is_some(), e))?;
    // Spec 10.4: a continued turn re-runs the hooks against the stored input, and any text they ask to retain is discarded (never written).
    let retained = if continuing.is_some() { Vec::new() } else { retained };
    // `first_turn` is "the conversation has no message rows", read BEFORE this turn's user row exists (spec 7.2); a task result
    // or a turn with no user text is never first. A continued turn asks whether any row precedes its stored input.
    let first_turn = match user_message {
        Some(_) if ctx.kind != TurnKind::TaskResult => match continuing.and_then(|r| r.record.user_message_id) {
            Some(input) => kubeclaw_store::conversation::has_no_messages_before(&deps.pool, ctx.conversation, input).await?,
            None => kubeclaw_store::conversation::has_no_messages(&deps.pool, ctx.conversation).await?,
        },
        _ => false,
    };
    let pre_text = match ctx.kind {
        TurnKind::TaskResult => None,
        _ => user_message.clone(),
    };
    let reply_text = pre_text.clone(); // the same text an opted-in on_turn_reply row gets (spec 3.3)
    let (pre_injected, pre_links) = hooks::injected_content_with_links(
        &hooks::run_turn_pre_hooks(
            deps,
            ctx,
            hooks::turn_pre_args(ctx.kind, first_turn),
            pre_text,
        )
        .await
        .map_err(|e| resume::entry_error(continuing.is_some(), e))?,
        hook_frame::SOURCE_TURN_PRE,
    );
    injected_context.extend(pre_injected);
    hook_links.extend(pre_links);
    Ok(Prologue { visible, unavailable, native_documents, inbound_documents, injected_context, hook_links, consumed_shas, retained, retained_log, reply_text })
}

/// The request-time tool definitions of a turn: `visible` with the rationale argument injected, plus the inert `task_result`
/// definition when the history holds one.
fn request_tool_defs(deps: &TurnDeps, ctx: &TurnContext, visible: &[tools::VisibleTool], ctxw: &LoadedContext) -> Vec<ToolDef> {
    // `kubeclaw_rationale` (docs/specs/2026-11-21-v2-tool-call-rationale.md D5) goes into this request-time COPY only: `visible`'s
    // `input_schema` (args validation, pin digests) is never modified. Schemas that cannot take it are skipped, named once per turn.
    let inject_rationale = deps.turn_control.tool_rationale();
    let mut rationale_skipped: Vec<&str> = Vec::new();
    let mut tool_defs: Vec<ToolDef> = visible
        .iter()
        .map(|t| {
            let injected = if inject_rationale { rationale::inject(&t.input_schema) } else { None };
            if inject_rationale && injected.is_none() {
                rationale_skipped.push(&t.name);
            }
            ToolDef {
                name: t.name.clone(),
                description: t.description.clone(),
                input_schema: injected.unwrap_or_else(|| t.input_schema.clone()),
            }
        })
        .collect();
    if !rationale_skipped.is_empty() {
        tracing::debug!(turn_id = %ctx.turn_id.0, tools = ?rationale_skipped, "kubeclaw_rationale not injected into these tools");
    }
    // A delivered background task result is a synthetic `tool_use` named `kubeclaw/task_result` in the history. The
    // real Messages API expects every `tool_use` name in history to be a defined tool, so a request whose history
    // holds one also carries an inert definition (a model that calls it is refused, `admit_call`).
    if ctxw.messages.iter().any(|m| {
        m.role == StoreRole::Assistant && crate::task::has_task_result_tool_use(&m.content)
    }) {
        tool_defs.push(ToolDef {
            name: crate::task::TASK_RESULT_TOOL.to_string(),
            description: crate::task::TASK_RESULT_TOOL_DESCRIPTION.to_string(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {"task_id": {"type": "string"}},
                "required": ["task_id"],
            }),
        });
    }
    tool_defs
}

/// O8: stores the delivered summary on the final row; a miss is counted and logged, never an error (History fails closed, O9).
async fn store_delivered_summary(deps: &TurnDeps, ctx: &TurnContext, assistant_id: i64, summary: &str) {
    let fence = durable::fence_of(deps, &ctx.turn_id.0);
    match kubeclaw_store::conversation::set_delivered_summary(&deps.pool, ctx.conversation, assistant_id, summary, fence.as_ref()).await {
        Ok(true) => {}
        // HA-D2: another process holds the turn's row; the turn ends `Fenced` and its successor writes its own summary.
        Err(error) if kubeclaw_store::fence::is_fenced(&error) => {
            tracing::info!(turn_id = %ctx.turn_id.0, "the delivered summary was not stored: the turn is fenced");
        }
        Ok(false) => {
            channel_output::count_summary_store_failure();
            tracing::warn!(turn_id = %ctx.turn_id.0, summary_store = "no_row", "the delivered summary matched no row; History omits that reply in summary mode");
        }
        Err(error) => {
            channel_output::count_summary_store_failure();
            tracing::warn!(%error, turn_id = %ctx.turn_id.0, summary_store = "error", "storing the delivered summary failed; History omits that reply in summary mode");
        }
    }
}

/// What `admit_input` hands back: the owned blob rows, the sanitised wire names, the inlined bytes and the
/// pending-attachment registration guard (`None` when the turn has no attachments).
struct AdmittedInput {
    owned_blobs: Vec<kubeclaw_store::attachment::BlobRow>,
    names: HashMap<String, String>,
    resolved: HashMap<String, String>,
    pending: Option<live::PendingGuard>,
}

/// Phases 2-5 of `run_turn_body`: disabled-principal check, quota, attachment ownership, blob inlining and the pending-attachment
/// registration. Every refusal ends the turn before any model call or presence indicator.
/// What `admit_input` charges. Only a fresh turn pays everything; a resumed turn's fire or input was charged before the restart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Charge {
    /// Every other turn: usage-budget check and `llm_turn` quota.
    Full,
    /// A resumed scheduled `pre_input` turn (spec 10.5): the budget check runs, the quota consume is skipped (the fire charged `schedule_fire`).
    NoQuota,
    /// A continued resume (spec 10.1 step 2): load-only. No budget check here (the loop's own check before each model call applies) and
    /// no quota.
    Load,
}

async fn admit_input(deps: &TurnDeps, ctx: &TurnContext, attachments: &[AttachmentRef], charge: Charge) -> anyhow::Result<AdmittedInput> {
    // S3-T4: disabled principal. `authorize()` (`kubeclaw_policy::sql`)
    // already denies every grant for a disabled user, but that alone would
    // just leave the model talking with zero visible tools -- the same
    // "conversation, zero tools" shape architecture §4.2 deliberately gives
    // an UNRESOLVED (anonymous) identity. A disable is not that: it must
    // refuse the turn outright, mirroring `QuotaDecision::AnonymousDenied`'s
    // fail-closed rule immediately below, and -- like that check -- before
    // the LLM is ever called. Covers both an inbound turn (`channel::mod::
    // handle_inbound`) and an originated one (`schedule::fire_one`, which
    // already checks status itself before ever calling `run_turn` -- this is
    // redundant there, not a gap, and keeps a single second-line check for
    // every caller of `run_turn` regardless of how future callers resolve
    // `ctx.principal`).
    let active: Option<bool> =
        kubeclaw_store::rbac::user_is_active(&deps.pool, ctx.principal.0).await?;
    if active != Some(true) {
        return Err(PrincipalDisabled.into());
    }

    // The usage budget, BEFORE the quota: both are refusals, but the budget check consumes nothing, so a budget-refused turn costs no
    // `llm_turn` quota unit (the quota check below consumes one). A turn whose first model call would be refused is refused here,
    // before the user row is persisted, a task follow-up is consumed or a hook or the prompt build runs, exactly as a quota refusal
    // is (docs/specs/2026-12-01-v2-usage-budgets.md 5.3). The loop checks again before every model call; a failing read fails open.
    if charge != Charge::Load {
        crate::usage::check(&deps.pool, ctx.principal.0, Some(&ctx.channel_instance), chrono::Utc::now()).await?;
    }

    // Step 5: quota.
    if charge == Charge::Full {
        durable::admit(deps, ctx)?;
        match quota::check_and_consume(
            &deps.pool,
            &ctx.principal,
            Some(&ctx.channel_instance),
            QuotaKind::LlmTurn,
        )
        .await?
        {
            QuotaDecision::Allow => {}
            QuotaDecision::Exceeded { retry_after_secs } => {
                return Err(QuotaExceeded { retry_after_secs }.into());
            }
            // fu-11: a distinct error type, not `QuotaExceeded { retry_after_secs:
            // u64::MAX }` -- see `quota::ANONYMOUS_DENIED_MESSAGE`'s own doc
            // comment for why that shape must never reach the wire.
            QuotaDecision::AnonymousDenied => return Err(AnonymousQuotaDenied.into()),
        }
    }

    // A5: every attachment this inbound named must belong to THIS channel
    // instance. `AttachmentRef.uri` is `blob:sha256:<hex>` (A3); anything
    // else, or any sha256 this instance never uploaded, fails the whole
    // turn closed -- content addressing without an ownership check would
    // let any channel probe for or reuse another channel's uploaded bytes
    // by guessing a hash. Identity comes only from `ctx.channel_instance`
    // (the verified turn context), never from a field on `attachments`
    // itself -- a mismatched sha256/mime/size in the inbound's own
    // `AttachmentRef` cannot override the stored row: `fetch_owned_blob`
    // is looked up by `sha256` alone, and every value used from here on
    // (`owned_blobs`) is the DATABASE's row, not the inbound's claim.
    // D31/D32: advisory wire names, sanitised, keyed by sha256 (the stored blob row, not the wire, stays authoritative).
    let names = inbound_names(attachments);
    let mut owned_blobs: Vec<kubeclaw_store::attachment::BlobRow> =
        Vec::with_capacity(attachments.len());
    for a in attachments {
        let Some(sha256) = a.uri.strip_prefix("blob:sha256:") else {
            tracing::warn!(
                channel_instance = ?ctx.channel_instance,
                uri = ?a.uri,
                "rejecting inbound: attachment uri is not a well-formed blob:sha256:<hex> reference"
            );
            anyhow::bail!("malformed attachment reference");
        };
        match kubeclaw_store::attachment::fetch_owned_blob(
            &deps.pool,
            &ctx.channel_instance,
            sha256,
        )
        .await?
        {
            Some(row) => owned_blobs.push(row),
            None => {
                tracing::warn!(
                    channel_instance = ?ctx.channel_instance,
                    sha256 = ?sha256,
                    "rejecting inbound: attachment not owned by this channel instance"
                );
                return Err(AttachmentNotOwned.into());
            }
        }
    }

    // A9: every owned attachment's bytes, base64-encoded, fetched once and
    // reused for both the on_attachment hook payload (built in `run_attachment_hooks`) and A8's
    // current-turn image resolution (in build_prompt) -- never read from
    // the blob store twice for the same turn.
    let mut resolved: HashMap<String, String> = HashMap::new();
    // A large blob is never loaded: no entry in `resolved`, label and handle only (docs/specs/2026-10-29-v2-small-interface-items.md 6.3).
    for blob in owned_blobs.iter().filter(|b| is_inline(b)) {
        let bytes = kubeclaw_store::attachment::fetch_blob_bytes(
            &deps.pool,
            &ctx.channel_instance,
            &blob.sha256,
        )
        .await?
        .ok_or_else(|| {
            anyhow::anyhow!(
                "attachment sha256={} vanished between resolution and use in the same turn",
                blob.sha256
            )
        })?;
        resolved.insert(
            blob.sha256.clone(),
            base64::engine::general_purpose::STANDARD.encode(&bytes),
        );
    }

    // C17: the gateway can serve this message's attachments by handle DURING the hooks, before the user row exists. Registered only when
    // there are attachments (a text-only or task-result turn registers nothing); the guard is returned in `AdmittedInput` and lives to the end of
    // `run_turn_body`, so it spans both hook phases and drops on every exit (Ok, Err, cancel, deadline, panic unwind). It authorises nothing new: `fetch_owned_blob`
    // above already proved the channel instance owns each blob.
    let pending = if owned_blobs.is_empty() {
        None
    } else {
        let items = owned_blobs
            .iter()
            .map(|b| live::PendingItem {
                channel_instance_id: b.channel_instance_id.clone(),
                sha256: b.sha256.clone(),
                mime: b.mime.clone(),
                name: names.get(&b.sha256).cloned(),
            })
            .collect();
        Some(deps.pending_attachments.register(&ctx.turn_id.0, ctx.conversation, items)?)
    };
    Ok(AdmittedInput { owned_blobs, names, resolved, pending })
}

/// What `inject_task_followups` hands back for the later phases.
struct FollowupSeed {
    guard_authz: hooks::GuardAuthz,
    seeded_rich: Option<rich::TurnRichState>,
}

/// Phase 7 of `run_turn_body`: injects a task follow-up's synthetic pair (one transaction that also flips the task `pending ->
/// delivered`), guarding each member's result. Creates the turn's guard-authorization memo.
async fn inject_task_followups(
    deps: &TurnDeps,
    ctx: &TurnContext,
    trail: &TurnTrail,
    injections: Vec<TaskInjection>,
    group: &Option<GroupInjection>,
) -> anyhow::Result<FollowupSeed> {
    // G5b: a task follow-up injects its synthetic pair HERE, where a user message would go: after the
    // quota check and the orphan heal, in ONE transaction that also flips the task `pending -> delivered`
    // (spec §9.3, R8). `AlreadyHandled` = another worker or a restart delivered it first: this turn fails
    // with the fixed generic error and adds nothing.
    // The guard-authorization memo for this turn: the task result guard and every later tool-result guard share it (it is returned in `FollowupSeed`).
    let guard_authz = hooks::GuardAuthz::default();
    let mut seeded_rich = None;
    if !injections.is_empty() {
        anyhow::ensure!(group.is_some() || injections.len() == 1, "a follow-up of several tasks needs its task group");
        let n = injections.len();
        let framing = match group {
            Some(_) => crate::task::delivery::Framing::Group { member_cap: crate::task::member_cap(n) },
            None => crate::task::delivery::Framing::Single,
        };
        let images_enabled = deps.llm.supports_images_for(&deps.model);
        // ONE rich state for the whole turn; each member is loaded, guarded and framed, then DROPPED before the next (peak raw
        // memory: one member).
        let mut state = rich::TurnRichState::default();
        let mut finished: Vec<FinishedMemberEntry> = Vec::with_capacity(n);
        for mut inj in injections {
            crate::task::delivery::load_lazy(deps, &mut inj).await?;
            // The stored result text was filtered by its writer and is never rescanned. Delivery filters exactly the two texts it
            // creates itself: the spill preview below (file content the model is about to read) and a guard's replacement text.
            let rules = deps.turn_control.output_rules();
            let subject = crate::task::store_result::AuditSubject {
                principal: Some(ctx.principal.0),
                subject: format!("task:{}", inj.task_id.0),
                tool: inj.rule_tool.clone(),
                agent_run: None,
            };
            if let Some(preview) = inj.output.as_mut().and_then(|o| o.text.take()) {
                let applied = rules.apply(serde_json::Value::String(preview), crate::output_rules::Shape::Plain, inj.rule_tool.as_deref()).await;
                durable::admit(deps, ctx)?; // W29: the rule counters and audit rows are written only under owner admission
                crate::task::store_result::record_pass(&deps.pool, inj.rule_tool.as_deref(), &applied.hits, applied.overrun, &subject).await;
                let text = match applied.value {
                    serde_json::Value::String(t) => t,
                    _ => crate::output_rules::WITHHELD.to_string(),
                };
                if let Some(o) = inj.output.as_mut() {
                    o.text = Some(text);
                }
            }
            // Spec 6.3: the result guard runs on the RAW result, inside this turn, BEFORE anything is persisted. A core
            // text (a timeout, a self-cancel with no reason) skips it; a self-cancel's raw is its reason alone, never its core line. An Err here (infrastructure) fails the turn before anything is persisted: the rows stay
            // pending, the worker defers, and the redelivery is guarded again. The budget is split across the n members.
            let verdict = if inj.core_text {
                hooks::ToolResultVerdict::Pass
            } else {
                let call = hooks::ToolResultCall {
                    tool: &inj.tool,
                    source: hooks::ToolResultSource::Task,
                    capability: inj.capability_tool.as_ref().map(|(c, _)| c.as_str()),
                    raw_tool: inj.capability_tool.as_ref().map(|(_, t)| t.as_str()),
                    tool_use_id: &inj.tool_use_id,
                    result: &inj.raw,
                    max_response_bytes: context::response_budget_bytes(deps.context_window_tokens, n),
                    filtered: inj.result_filtered,
                };
                let guarded = hooks::run_tool_result_hooks(deps, ctx, &call, &guard_authz).await?;
                trail.add_notices(guarded.notices, notice::DELIVERY_POS); // at most one per (hook, capability) however many members triggered it
                filter_replacement(rules, deps, ctx, inj.rule_tool.as_deref(), &subject, guarded.verdict).await.0
            };
            let (task_id, failure, tool) = (inj.task_id, inj.failure, inj.tool.clone());
            let member = crate::task::delivery::finish_member(inj, images_enabled, verdict, &mut state, framing);
            finished.push(FinishedMemberEntry { task_id, failure, tool, member });
        }
        let previews: Vec<(uuid::Uuid, String)> = finished.iter_mut().filter_map(|f| f.member.agent_preview.take()).collect();
        persist_followup(deps, ctx, trail, group.as_ref(), finished).await?;
        // D4: the follow-up committed, so these results are what the parent model now sees; the previews follow the delivery.
        for (run, text) in previews {
            // Derived from the delivered content, which its writer filtered, and from the passes above: no scan.
            if let Err(error) = crate::task::store_result::set_preview_prefiltered(&deps.pool, run, None, &text).await {
                tracing::warn!(?error, %run, "could not store the guarded preview of a delivered subagent run");
            }
        }
        seeded_rich = Some(state);
    }
    Ok(FollowupSeed { guard_authz, seeded_rich })
}

/// What `run_attachment_hooks` hands back: the attachment-derived inputs of the prompt and of the user row.
struct HookSeed {
    native_documents: HashSet<String>,
    inbound_documents: Vec<(String, u64)>,
    injected_context: Vec<serde_json::Value>,
    hook_links: Vec<rich::ConsultedLink>,
    consumed_shas: HashSet<String>,
    retained: Vec<kubeclaw_store::attachment::RetainedText>,
    retained_log: Vec<RetainedLog>,
}

/// Phase 9 of `run_turn_body`: the `on_attachment` hooks and every refusal check that follows them (audio, large item, native
/// documents), all before the user row exists. A turn without attachments returns the empty seed.
async fn run_attachment_hooks(
    deps: &TurnDeps,
    ctx: &TurnContext,
    owned_blobs: &[kubeclaw_store::attachment::BlobRow],
    resolved: &HashMap<String, String>,
    names: &HashMap<String, String>,
    continuing: bool,
) -> anyhow::Result<HookSeed> {
    let mut native_documents: HashSet<String> = HashSet::new();
    let mut inbound_documents: Vec<(String, u64)> = Vec::new();
    let mut injected_context = Vec::new();
    let mut hook_links: Vec<rich::ConsultedLink> = Vec::new();
    let mut consumed_shas: HashSet<String> = HashSet::new();
    // Filled at the end of the on_attachment block (after every refusal check) and stored by `persist_user_row`.
    let mut retained: Vec<kubeclaw_store::attachment::RetainedText> = Vec::new();
    let mut retained_log: Vec<RetainedLog> = Vec::new();
    if !owned_blobs.is_empty() {
        let descriptors = attachment_descriptors(owned_blobs, resolved, names)?;
        let records = hooks::run_attachment_hooks(deps, ctx, &descriptors).await?;
        let (attachment_injected, attachment_links) = hooks::injected_content_with_links(&records, hook_frame::SOURCE_ATTACHMENT);
        // D: consumed shas, keyed by sha (the resolved map is keyed by sha). Images of a consumed item are not inlined later in the prompt.
        consumed_shas = hooks::consumed_by(&records)
            .into_iter()
            .filter_map(|i| owned_blobs.get(i))
            .map(|b| b.sha256.clone())
            .collect();
        // #124: audio needs a capability that RECEIVED audio and answered with real text (or, with STT configured, the fallback
        // transcribes it). Checked first (6.3), so when audio is uncovered its error wins over any document error. Only the pure
        // checks run here; the transcription (which spends) runs after every later refusal.
        let audio_plan = stt::check_audio(deps, owned_blobs, &records)?;
        // C7 layer 2: a large item no hook handled (text or consume) fails the turn before the user row exists. Checked after audio
        // so uncovered large audio reports the transcript error. The name and size never go to the log or the wire.
        if let Some(index) = owned_blobs
            .iter()
            .enumerate()
            .find(|(i, b)| !is_inline(b) && !hooks::item_covered(&records, *i))
            .map(|(i, _)| i)
        {
            tracing::warn!(index, "large attachment not handled by any on_attachment hook");
            return Err(AttachmentTooLargeUnhandled.into());
        }
        // G5a follow-up: per document. A covered document stays text; an uncovered one the provider can read goes to the
        // model natively; any other refuses the whole message. Then the native budget (5.2). All before the user row.
        let native =
            native_document_indices(owned_blobs, &records, |m| deps.llm.supports_document_for(&deps.model, m))?;
        let sizes: Vec<(&str, u64)> = native
            .iter()
            .map(|&i| {
                (
                    owned_blobs[i].mime.as_str(),
                    u64::try_from(owned_blobs[i].size).unwrap_or(u64::MAX),
                )
            })
            .collect();
        if !context::native_documents_fit(deps.context_window_tokens, &sizes) {
            return Err(DocumentTooLargeForModel.into());
        }
        // Every pure refusal has passed: now the fallback may spend.
        let stt = stt::cover_audio(deps, ctx, owned_blobs, audio_plan, continuing).await?;
        native_documents.extend(native.iter().map(|&i| owned_blobs[i].sha256.clone()));
        inbound_documents = native
            .iter()
            .map(|&i| {
                (
                    owned_blobs[i].mime.clone(),
                    u64::try_from(owned_blobs[i].size).unwrap_or(u64::MAX),
                )
            })
            .collect();
        (retained, retained_log) = retained_for_row(&records);
        (retained, retained_log) = merge_retained(retained, retained_log, stt.retained);
        injected_context.extend(attachment_injected);
        injected_context.extend(stt.injected);
        hook_links.extend(attachment_links);
    }
    Ok(HookSeed { native_documents, inbound_documents, injected_context, hook_links, consumed_shas, retained, retained_log })
}

/// One model call's collected reply (`consume_model_stream`).
struct StreamedReply {
    turn_text: String,
    tool_calls: Vec<ModelCall>,
    measured: Option<i32>,
    stop_reason: Option<String>,
    thinking_blocks: Vec<serde_json::Value>,
}

/// The stream-consume block of one loop iteration: opens the model call, folds its usage into the turn totals, relays text chunks and
/// thinking frames, and collects the tool calls, thinking blocks, measured prompt size and stop reason. `covered` and `narrated`
/// are the two adjacent bools: `covered` = the turn is covered by a reply guard, `narrated` = the effective reply level is `Narrated`
/// (interim text streams to an uncovered turn).
#[allow(clippy::too_many_arguments)]
async fn consume_model_stream(
    deps: &TurnDeps,
    ctx: &TurnContext,
    trail: &TurnTrail,
    tap: &ActivityTap,
    req: CompletionRequest,
    batch_no: u32,
    visible: &[tools::VisibleTool],
    thinking_frames: Option<&channel_output::ThinkingFrames>,
    call_thinking: Option<u32>,
    covered: bool,
    narrated: bool,
) -> anyhow::Result<StreamedReply> {
    // The usage budget check before every model call, including the later iterations of a turn: a budget exhausted mid-turn ends the
    // turn here with the refusal text (docs/specs/2026-12-01-v2-usage-budgets.md 5.3, 6.2). A broken budget read fails open.
    crate::usage::check(&deps.pool, ctx.principal.0, Some(&ctx.channel_instance), chrono::Utc::now()).await?;
    // One record per call, however it ends: at the end of the stream below (a stream cut after its usage block still spent those
    // tokens) or, when the turn body is dropped mid-stream (cancel, deadline), by the guard's drop.
    let mut rec = crate::usage::RecordOnDrop::new(&deps.pool, &deps.usage, super::usage_context(ctx, kubeclaw_store::usage::Source::Turn), &deps.model);
    let reply = read_model_stream(deps, ctx, trail, tap, req, batch_no, visible, thinking_frames, call_thinking, covered, narrated, &mut rec).await;
    rec.finish().await;
    reply
}

#[allow(clippy::too_many_arguments)]
async fn read_model_stream(
    deps: &TurnDeps,
    ctx: &TurnContext,
    trail: &TurnTrail,
    tap: &ActivityTap,
    req: CompletionRequest,
    batch_no: u32,
    visible: &[tools::VisibleTool],
    thinking_frames: Option<&channel_output::ThinkingFrames>,
    call_thinking: Option<u32>,
    covered: bool,
    narrated: bool,
    rec: &mut crate::usage::RecordOnDrop,
) -> anyhow::Result<StreamedReply> {
    // `model.finished` is published when the scope drops: at the end of the stream below, or on an error or a dropped turn.
    let mut model_scope = tap.model_call(batch_no, &deps.model);
    let mut stream = crate::llm::complete_metered(deps.llm.as_ref(), req).await?;
    trail.metrics().begin_call();
    // Folds this call's usage into the turn totals when it drops, however the call ends (spec 4.7).
    let mut call_usage = metrics::CallUsage::new(&trail.metrics);

    let mut turn_text = String::new();
    let mut tool_calls: Vec<ModelCall> = Vec::new();
    // The provider's own count of this call's prompt size (spec §7 step
    // 4) -- `None` if the provider sent no `Usage` event (a malformed
    // usage block, per T2), in which case `append_message` below stores
    // `NULL` and the next `estimate` falls back to chars/4 for this row.
    let mut measured: Option<i32> = None;
    let mut stop_reason: Option<String> = None;
    // This call's complete thinking blocks, in order; stored first in the assistant row (T4), never delivered (T5).
    let mut thinking_blocks: Vec<serde_json::Value> = Vec::new();
    while let Some(event) = stream.next().await {
        match event? {
            // Deltas become live-only frames (T7) when this call has thinking enabled and the effective level is `stream`; they
            // never enter the turn text. The signed blocks are kept for replay.
            StreamEvent::ThinkingDelta(delta) => {
                if let (Some(frames), Some(_)) = (thinking_frames, call_thinking) {
                    frames.send(deps, ctx, batch_no, &delta, false).await;
                }
            }
            StreamEvent::ThinkingBlock(block) => {
                if let (Some(frames), Some(_)) = (thinking_frames, call_thinking) {
                    if block["type"].as_str() == Some("redacted_thinking") {
                        frames.send(deps, ctx, batch_no, "", true).await;
                    }
                }
                thinking_blocks.push(block);
            }
            StreamEvent::TextDelta(delta) => {
                turn_text.push_str(&delta);
                // A covered turn streams nothing: the verdict comes first (spec 4.2). `final` and `summary` never stream (O5).
                if !covered && narrated {
                    deps.outbound.send_chunk(&ctx.turn_id.0, &delta).await?;
                }
            }
            StreamEvent::ToolCall {
                id,
                name,
                arguments,
            } => {
                // D6: the rationale leaves the arguments here, before history, validation, guards, the digest or dispatch see
                // them. Stripped even when injection is off, unless the tool's own schema declares the name.
                let mut arguments = arguments;
                let declares = visible.iter().find(|t| t.name == name).is_some_and(|t| rationale::declares(&t.input_schema));
                let rationale = rationale::strip(declares, &mut arguments);
                tool_calls.push(ModelCall { id, name, arguments, rationale });
            }
            StreamEvent::End {
                stop_reason: reason,
            } => {
                model_scope.stop_reason(&reason);
                stop_reason = Some(reason);
            }
            StreamEvent::Usage {
                input_tokens,
                uncached_input_tokens,
                cache_creation_tokens,
                cache_read_tokens,
                output_tokens,
            } => {
                rec.usage.set(uncached_input_tokens, cache_creation_tokens, cache_read_tokens, output_tokens);
                // Saturating, not wrapping: `prompt_tokens` is `i32` in
                // the store (spec T1), and a `u32` input_tokens count
                // above `i32::MAX` must clamp rather than go negative.
                measured = Some(i32::try_from(input_tokens).unwrap_or(i32::MAX));
                call_usage.set(input_tokens, output_tokens);
                model_scope.usage(input_tokens, output_tokens);
            }
            StreamEvent::Served { model, .. } => rec.set_model(&model),
        }
    }
    drop(call_usage);
    drop(model_scope);
    Ok(StreamedReply { turn_text, tool_calls, measured, stop_reason, thinking_blocks })
}

/// The assistant row's content: thinking blocks first, then the text block (only if the model said something), then one `tool_use`
/// block per call.
fn assistant_content(thinking_blocks: Vec<serde_json::Value>, turn_text: &str, tool_calls: &[ModelCall]) -> serde_json::Value {
    // Anthropic's real content-block array for an assistant turn (Task
    // 10 fix, same reasoning as the user message in `run_turn_body`): a `text`
    // block (only if the model actually said something) followed by
    // one `tool_use` block per call, never the ad-hoc
    // `{"text":..., "tool_calls":[...]}` object this used to build --
    // that shape is not valid `content` for a `role: "assistant"`
    // message on the wire, and a real (or realistic fake) provider
    // reading this back as history would see no text and no tool use
    // at all.
    let mut assistant_blocks: Vec<serde_json::Value> = thinking_blocks;
    if !turn_text.is_empty() {
        assistant_blocks.push(serde_json::json!({"type": "text", "text": turn_text}));
    }
    for ModelCall { id, name, arguments: args, .. } in tool_calls {
        assistant_blocks.push(
            serde_json::json!({"type": "tool_use", "id": id, "name": name, "input": args}),
        );
    }
    serde_json::json!(assistant_blocks)
}

/// Stores one iteration's assistant row, holds its text back when the turn is covered by a reply guard, records it on the trail and
/// pushes it onto the in-memory tail. Returns the row id.
#[allow(clippy::too_many_arguments)]
async fn persist_assistant_row(
    deps: &TurnDeps,
    ctx: &TurnContext,
    trail: &TurnTrail,
    ctxw: &mut LoadedContext,
    held_rows: &mut held::HeldRows,
    covered: bool,
    turn_text: &str,
    full_content: serde_json::Value,
    measured: Option<i32>,
) -> anyhow::Result<i64> {
    // A covered iteration that produced text persists its tool_use blocks only; the full row is held until the verdict
    // (spec 4.4). The in-memory tail keeps the FULL content, so the model's own context in the turn is unaffected.
    let held_text = covered && !turn_text.is_empty();
    let stored_content = if held_text {
        held::tool_use_only(&full_content)
    } else {
        full_content.clone()
    };
    let assistant_id = kubeclaw_store::conversation::append_message_fenced(
        &deps.pool,
        ctx.conversation,
        "assistant",
        &stored_content,
        measured,
        None,
        durable::fence_of(deps, &ctx.turn_id.0).as_ref(),
    )
    .await?;
    if held_text {
        held_rows.push(assistant_id, full_content.clone());
    }
    // Pushed onto the in-memory tail with the row's real id and the
    // measured usage that row was just persisted with -- `estimate`'s
    // next call needs both: the id to know this row is a valid anchor
    // (not measured against a now-stale, pre-compaction prompt), and
    // the token count to use as that anchor.
    trail.record(assistant_id);
    ctxw.messages.push(StoredMessage {
        id: assistant_id,
        role: StoreRole::Assistant,
        content: full_content,
        prompt_tokens: measured,
        sender_principal_id: None,
        sender_username: None,
        sender_native_identity: None,
    });
    Ok(assistant_id)
}
