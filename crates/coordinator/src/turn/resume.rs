//! Turn resume: the boundary between the startup recovery (T2) and the resumed turn body (T3), and the pure classifier of the rows a
//! crashed turn left after its input (docs/specs/2026-12-01-v2-turn-resume.md 10.2).
//!
//! # The entry point
//!
//! [`run_resumed`] is called once per resumable row, on its own detached task, after startup phase 1 has committed. Before the call
//! recovery has: taken the row over (`owner_instance` = this process, a fresh lease, `resume_count` incremented; `row.resume_count` in
//! [`ResumedTurn`] is the NEW value), counted `kubeclaw_turn_resumes_total{outcome="resumed"}`, logged the INFO line `turn resumed after
//! a coordinator restart`, and reserved the conversation's slot under `turn_id = row.id` (`TurnControl::enter_recovered`, held in
//! [`ResumedTurn::slot`]). The row is `running` and every re-admission gate and safety net of spec 8 and 9 has passed.
//!
//! [`run_resumed`] rebuilds the `TurnContext` from the row and its record, binds the turn to its channel instance, restores the Start meta,
//! and runs `run_turn_inner` with a [`ResumeEntry`]: the same lifecycle as any turn (live registration, row guard, activity, cancel and
//! deadline race, End, row end, `on_turn_post`), with the body's input stages replaced as spec 10 says (see `body.rs`). A refusal at the
//! body's entry (covered turn, rows that no longer fit, an attachment gone, a hook refusing now) comes back as [`ResumeRefused`] with
//! nothing sent, and [`crate::turn::recovery::end_resume_refused`] ends the row `interrupted` with the coded End. The shutdown flag gates of
//! spec 11 are `TurnRowGuard`'s and `run_turn_inner`'s. The slot is dropped last.

use std::sync::Arc;

use kubeclaw_proto::channel::AttachmentRef;
use kubeclaw_store::conversation::{ConversationId, Role, TailMessage};
use kubeclaw_store::turn::{ResumePhase, ResumeRecord, TurnRow};

use super::control::SlotGuard;
use super::resume_decide::Outcome;
use super::TurnDeps;
use crate::channel::sink::RegistryOutboundSink;

/// A row recovery decided to resume, with everything `run_resumed` needs that is not in the database.
pub struct ResumedTurn {
    /// The claimed row. `resume_count` is the value AFTER the takeover; `owner_instance` and `lease_until` are as read at claim time
    /// (the row in the database already names this process).
    pub row: TurnRow,
    pub record: ResumeRecord,
    /// The conversation's slot, reserved under `row.id`. Drop it last.
    pub slot: SlotGuard,
}

/// The verbatim text of a dangling call's synthetic result (spec 10.3).
pub const DANGLING_TEXT: &str = "The coordinator restarted while this tool call was in progress; it may or may not have completed. Check before repeating it.";
/// The verbatim text of a dangling call that was waiting for an approval the restart cancelled (spec 10.3).
pub const APPROVAL_DANGLING_TEXT: &str =
    "This tool call was waiting for approval when the coordinator restarted; it did not run.";

/// A resumed body that cannot run after all (spec 13): the covered turn, an attachment gone, a mandatory hook refusing now, rows that no
/// longer form the sequence of 10.2. `run_turn_inner` hands it back unsent; [`run_resumed`] ends the row `interrupted` with the coded
/// `coordinator_restarted` End and counts `outcome`.
#[derive(Debug)]
pub struct ResumeRefused {
    pub outcome: Outcome,
}

impl std::fmt::Display for ResumeRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "turn resume refused at body entry ({})",
            self.outcome.as_str()
        )
    }
}

impl std::error::Error for ResumeRefused {}

pub(super) fn refused(outcome: Outcome) -> anyhow::Error {
    anyhow::Error::new(ResumeRefused { outcome })
}

/// How a resumed turn enters `run_turn_body`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ResumeMode {
    /// Scheduled `pre_input`: nothing was committed; the body runs from scratch with the quota consume skipped (spec 10.5).
    Scratch,
    /// The input is committed: continue from the durable transcript (spec 10.1 to 10.4).
    Continue,
}

/// What a resumed turn carries into `run_turn_inner` and the body.
#[derive(Debug, Clone)]
pub(super) struct ResumeEntry {
    pub mode: ResumeMode,
    pub record: ResumeRecord,
}

impl ResumeEntry {
    pub fn continues(&self) -> bool {
        self.mode == ResumeMode::Continue
    }
}

/// Wraps an error of the body's entry stage (before the first model call) of a CONTINUED turn (`continued`) into [`ResumeRefused`]: attachment-derived
/// input that cannot be used now is `not_resumable`, a refusal or a failing hook is `refused`, anything else `failed`. Any other turn keeps
/// its error.
pub(super) fn entry_error(continued: bool, e: anyhow::Error) -> anyhow::Error {
    if !continued || e.downcast_ref::<ResumeRefused>().is_some() {
        return e;
    }
    use super::{
        AttachmentGone, AttachmentNotOwned, AttachmentTooLargeUnhandled,
        AudioTranscriptionUnavailable, DocumentExtractionUnavailable, DocumentTooLargeForModel,
    };
    let outcome = if e.downcast_ref::<AttachmentNotOwned>().is_some()
        || e.downcast_ref::<AttachmentGone>().is_some()
        || e.downcast_ref::<kubeclaw_store::attachment::BlobGone>()
            .is_some()
        || e.downcast_ref::<AttachmentTooLargeUnhandled>().is_some()
        || e.downcast_ref::<AudioTranscriptionUnavailable>().is_some()
        || e.downcast_ref::<DocumentExtractionUnavailable>().is_some()
        || e.downcast_ref::<DocumentTooLargeForModel>().is_some()
    {
        Outcome::NotResumable
    } else if super::is_refusal(&e) || e.downcast_ref::<super::hooks::HookFailed>().is_some() {
        Outcome::Refused
    } else {
        Outcome::Failed
    };
    tracing::warn!(error = %e, outcome = outcome.as_str(), "turn resume: the body entry failed; the turn ends interrupted");
    refused(outcome)
}

/// The rows after the input of a continued turn and their classification (spec 10.2). Inconsistent rows are `not_resumable`.
pub(super) async fn load_tail(
    deps: &TurnDeps,
    ctx: &super::TurnContext,
    entry: &ResumeEntry,
) -> anyhow::Result<(Tail, Vec<TailMessage>)> {
    let after = entry
        .record
        .input_last_id
        .ok_or_else(|| refused(Outcome::NotResumable))?;
    let rows = kubeclaw_store::conversation::messages_after(&deps.pool, ctx.conversation, after)
        .await
        .map_err(|e| {
            tracing::error!(error = ?e, turn_id = %ctx.turn_id.0, "turn resume: reading the rows after the input failed");
            refused(Outcome::Failed)
        })?;
    let tail = classify_tail(&rows).ok_or_else(|| refused(Outcome::NotResumable))?;
    Ok((tail, rows))
}

/// The text of each missing call's synthetic result, in `tool_use` order (spec 10.3). `inputs` maps a `tool_use` id to its stored
/// `input`; a call matches a cancelled approval row by tool name and the SHA-256 of its canonical arguments (the digest the approval gate
/// stored), each row at most once.
pub(super) fn dangling_texts(
    missing: &[(String, String)],
    inputs: &std::collections::HashMap<String, serde_json::Value>,
    cancelled: &[kubeclaw_store::approval_request::RestartCancelled],
) -> Vec<(String, &'static str)> {
    let mut used = vec![false; cancelled.len()];
    missing
        .iter()
        .map(|(id, name)| {
            let digest = inputs
                .get(id)
                .map(|v| super::approval::arguments_sha256(&super::approval::canonical_args(v)));
            let hit = digest.and_then(|d| {
                cancelled
                    .iter()
                    .enumerate()
                    .position(|(i, c)| !used[i] && c.tool == *name && c.arguments_sha256 == d)
            });
            match hit {
                Some(i) => {
                    used[i] = true;
                    (id.clone(), APPROVAL_DANGLING_TEXT)
                }
                None => (id.clone(), DANGLING_TEXT),
            }
        })
        .collect()
}

/// The cancelled approval rows created at or after `since` (the dangling assistant row's `created_at`).
pub(super) fn cancelled_since(
    cancelled: Vec<kubeclaw_store::approval_request::RestartCancelled>,
    since: chrono::DateTime<chrono::Utc>,
) -> Vec<kubeclaw_store::approval_request::RestartCancelled> {
    cancelled
        .into_iter()
        .filter(|c| c.created_at >= since)
        .collect()
}

/// Closes the turn's own dangling calls (state 3) with the verbatim texts of spec 10.3, one `INSERT .. WHERE NOT EXISTS` each, BEFORE
/// the body's generic `close_orphan_tool_uses` would write its own text. A failed read or write is `failed`: a `tool_use` left open
/// would wedge the conversation.
pub(super) async fn close_dangling(
    deps: &TurnDeps,
    ctx: &super::TurnContext,
    rows: &[TailMessage],
    tail: &Tail,
) -> anyhow::Result<()> {
    let TailState::Dangling {
        assistant_row_id,
        missing,
    } = &tail.state
    else {
        return Ok(());
    };
    // A fenced write is the turn's own `Fenced` ending (another process holds the row), not a refusal of the resume.
    let fail = |e: anyhow::Error| {
        if kubeclaw_store::fence::is_fenced(&e) {
            return e;
        }
        tracing::error!(error = ?e, turn_id = %ctx.turn_id.0, "turn resume: closing a dangling tool call failed");
        refused(Outcome::Failed)
    };
    // The claim transaction of a resumed row already cancelled its pending requests; this per-turn form covers one raised since.
    let fence = super::durable::fence_of(deps, &ctx.turn_id.0);
    kubeclaw_store::approval_request::cancel_pending_for_turn_fenced(
        &deps.pool,
        &ctx.turn_id.0,
        fence.as_ref(),
    )
    .await
    .map_err(|e| fail(e.into()))?;
    let cancelled =
        kubeclaw_store::approval_request::restart_cancelled_for_turn(&deps.pool, &ctx.turn_id.0)
            .await
            .map_err(fail)?;
    let assistant = rows.iter().find(|r| r.id == *assistant_row_id);
    // Only approval rows raised after the dangling assistant row can belong to its calls: a row cancelled by an EARLIER restart of the
    // same turn (a turn resumed more than once) must not make a later identical call "did not run".
    let cancelled = match assistant {
        Some(a) => cancelled_since(cancelled, a.created_at),
        None => cancelled,
    };
    let inputs: std::collections::HashMap<String, serde_json::Value> = assistant
        .and_then(|r| r.content.as_array())
        .into_iter()
        .flatten()
        .filter(|b| b["type"] == "tool_use")
        .filter_map(|b| Some((b["id"].as_str()?.to_string(), b["input"].clone())))
        .collect();
    for (id, text) in dangling_texts(missing, &inputs, &cancelled) {
        let content = serde_json::json!([super::tool_result_block(&id, text, true)]);
        kubeclaw_store::conversation::insert_tool_result_unless_answered(
            &deps.pool,
            ctx.conversation,
            &content,
            &id,
            *assistant_row_id,
            fence.as_ref(),
        )
        .await
        .map_err(fail)?;
    }
    Ok(())
}

/// Whether the End of the turn was already handed to the End path by an earlier process: `turn.end_routed_at` is set, or an `acks`
/// instance has a stored `channel_outbound` row for it (pending, failed or expired: an acked row is deleted, so a delivered-and-acked End
/// is not seen). A failed read counts as "not routed" (a possible duplicate is better than a lost End).
async fn end_already_routed(deps: &TurnDeps, ctx: &super::TurnContext) -> bool {
    if let Ok(id) = ctx.turn_id.0.parse::<uuid::Uuid>() {
        match kubeclaw_store::turn::get(&deps.pool, id).await {
            Ok(Some(row)) if row.end_routed_at.is_some() => return true,
            Ok(_) => {}
            Err(e) => {
                tracing::warn!(error = %e, turn_id = %ctx.turn_id.0, "turn resume: reading end_routed_at failed; assuming the End was not routed")
            }
        }
    }
    match kubeclaw_store::channel_outbound::exists_for_turn(
        &deps.pool,
        &ctx.channel_instance,
        &ctx.turn_id.0,
    )
    .await
    {
        Ok(found) => found,
        Err(e) => {
            tracing::warn!(error = %e, turn_id = %ctx.turn_id.0, "turn resume: reading the stored End failed; assuming it was not routed");
            false
        }
    }
}

/// State 2 (spec 10.2): the final assistant row was stored, only the End may be missing. No model call: the output of the normal
/// finishing path with the row's text (in summary reply mode the stored `delivered_summary` when set). A covered turn is refused. When
/// the End was already routed (see [`end_already_routed`]) nothing is sent again: the output is marked `routed` and the body only ends
/// the row `completed`. The window left: a non-`acks` instance's End that was sent live and lost with the process, and an acked End of
/// an `acks` instance whose row end write did not land, are indistinguishable from a missing End and are sent once more.
pub(super) async fn resend_reply(
    deps: &TurnDeps,
    ctx: &super::TurnContext,
    reply: &TailMessage,
) -> anyhow::Result<super::TurnOutput> {
    if end_already_routed(deps, ctx).await {
        return Ok(super::TurnOutput {
            text: String::new(),
            rich: Default::default(),
            routed: true,
        });
    }
    let authz = super::hooks::GuardAuthz::default();
    let plan = super::hooks::reply_hooks_in_scope(deps, ctx, &authz)
        .await
        .map_err(|e| entry_error(true, e))?;
    if plan.is_some() {
        return Err(refused(Outcome::NotResumable));
    }
    let eff = super::channel_output::resolve(deps, ctx, false)
        .await
        .map_err(|e| entry_error(true, e))?;
    let text = match (&reply.delivered_summary, eff.reply) {
        (Some(summary), kubeclaw_store::ReplyLevel::Summary) => summary.clone(),
        _ => super::channel_output::message_text(&reply.content),
    };
    super::finish_turn(
        deps,
        ctx,
        reply.id,
        text,
        super::rich::TurnRichState::default(),
    )
    .await
}

/// The turn context of a resumed row, from the row and its record (spec 10.1). `Err` is the label of the refusal.
async fn rebuild_ctx(
    deps: &TurnDeps,
    row: &TurnRow,
    record: &ResumeRecord,
) -> Result<super::TurnContext, Outcome> {
    use kubeclaw_store::turn::TurnKind as Stored;
    let conversation = match row.conversation_id {
        Some(c) => ConversationId(c),
        None => {
            match kubeclaw_store::conversation::load_conversation(
                &deps.pool,
                &row.channel_instance_id,
                &row.conversation_ref,
            )
            .await
            {
                Ok(Some(c)) => c,
                Ok(None) => return Err(Outcome::Refused),
                Err(e) => {
                    tracing::error!(error = ?e, turn_id = %row.id, "turn resume: loading the conversation failed");
                    return Err(Outcome::Failed);
                }
            }
        }
    };
    let inbound = row.kind == Stored::Inbound;
    let kind = match row.kind {
        Stored::Inbound => super::TurnKind::Inbound,
        Stored::Scheduled => super::TurnKind::Scheduled,
        Stored::TaskResult | Stored::TaskGroupResult => super::TurnKind::TaskResult,
        // A maintenance row has no turn to run.
        Stored::Maintenance => return Err(Outcome::Refused),
    };
    Ok(super::TurnContext {
        started_via: record.started_via.as_deref().map(Arc::from),
        kind,
        origin: crate::secrets::resolve::TurnOrigin {
            direct: inbound && record.direct.unwrap_or(false),
        },
        conversation,
        principal: kubeclaw_store::PrincipalId(row.principal_id),
        channel_instance: row.channel_instance_id.clone(),
        conversation_ref: row.conversation_ref.clone(),
        turn_id: crate::ids::TurnId(row.id.to_string()),
        native_identity: record.native_identity.clone().filter(|_| inbound),
        native_message_id: record.native_message_id.clone().filter(|_| inbound),
    })
}

/// The committed input of a continued turn, as `run_turn_inner`'s inputs: the text of the stored user row and the attachment references
/// of its `kubeclaw_attachment` blocks (the blocks and `message_attachment` are written in one transaction). A follow-up has neither.
async fn load_input(
    deps: &TurnDeps,
    ctx: &super::TurnContext,
    record: &ResumeRecord,
) -> Result<(Option<String>, Vec<AttachmentRef>), Outcome> {
    let Some(id) = record.user_message_id else {
        return Ok((None, Vec::new()));
    };
    let msg = match kubeclaw_store::conversation::load_message(&deps.pool, ctx.conversation, id)
        .await
    {
        Ok(Some(m)) => m,
        Ok(None) => return Err(Outcome::NotResumable),
        Err(e) => {
            tracing::error!(error = ?e, turn_id = %ctx.turn_id.0, "turn resume: reading the input row failed");
            return Err(Outcome::Failed);
        }
    };
    let attachments = msg
        .content
        .as_array()
        .into_iter()
        .flatten()
        .filter(|b| b["type"] == "kubeclaw_attachment")
        .filter_map(|b| {
            let sha = b["sha256"].as_str()?;
            Some(AttachmentRef {
                uri: format!("blob:sha256:{sha}"),
                mime: b["mime"].as_str().unwrap_or_default().to_string(),
                size: b["size"].as_u64().unwrap_or_default(),
                sha256: sha.to_string(),
                name: b["name"].as_str().unwrap_or_default().to_string(),
            })
        })
        .collect();
    Ok((
        Some(super::channel_output::message_text(&msg.content)),
        attachments,
    ))
}

/// The resumed turn (spec 10, plan T3): rebuilds the context, binds the turn and restores the Start meta like `run_recovered_inbound`,
/// runs the body through `run_turn_inner` (which ends the row, sends the End and runs `on_turn_post`), settles a scheduled turn's
/// `pending_delivery` after its End and drops the slot last. A body-entry refusal is `end_resume_refused`.
pub async fn run_resumed(deps: &Arc<TurnDeps>, sink: &RegistryOutboundSink, run: ResumedTurn) {
    let ResumedTurn { row, record, slot } = run;
    let turn_id = row.id.to_string();
    match resume_body(deps, sink, &row, record).await {
        Ok(route) => {
            if row.kind == kubeclaw_store::turn::TurnKind::Scheduled {
                super::recovery::settle_scheduled_pending(
                    deps,
                    sink,
                    &turn_id,
                    &row.channel_instance_id,
                    route,
                    Some(&super::recovery::taken_fence(
                        deps.background.instance_id(),
                        &row,
                    )),
                )
                .await;
            }
        }
        Err(Stop::Refused(outcome)) => {
            super::recovery::end_resume_refused(deps, sink, &row, outcome).await;
        }
        // The turn ran and ended its row; only its terminal send failed (as `run_turn`'s `Err` for any turn).
        Err(Stop::Sent(e)) if kubeclaw_store::fence::is_fenced(&e) => {
            tracing::info!(turn_id = %turn_id, "a resumed turn was fenced: another process holds its row");
        }
        Err(Stop::Sent(e)) => {
            tracing::error!(error = %e, turn_id = %turn_id, "a resumed turn's own terminal delivery failed");
        }
    }
    sink.forget_turn(&turn_id);
    drop(slot);
}

enum Stop {
    Refused(Outcome),
    Sent(anyhow::Error),
}

async fn resume_body(
    deps: &Arc<TurnDeps>,
    sink: &RegistryOutboundSink,
    row: &TurnRow,
    record: ResumeRecord,
) -> Result<crate::RouteOutcome, Stop> {
    use kubeclaw_store::turn::TurnKind as Stored;
    let ctx = rebuild_ctx(deps, row, &record)
        .await
        .map_err(Stop::Refused)?;
    let turn_id = ctx.turn_id.0.clone();
    sink.bind_resumed(&turn_id, &row.channel_instance_id);
    if row.kind == Stored::Inbound {
        // The raw idempotency key is not stored (only its scoped hash), so the key field stays empty; the native id is restored.
        sink.set_start_meta(
            &turn_id,
            crate::channel::sink::StartMeta::reply(
                "",
                record.native_message_id.as_deref().unwrap_or_default(),
            ),
        );
    }
    let (mode, user_message, attachments) = if record.phase == ResumePhase::PreInput {
        // Spec 10.5: the prompt is re-read from the schedule row now; a cancelled or failed schedule was refused by the gates.
        let Some(schedule) = record.schedule_id else {
            return Err(Stop::Refused(Outcome::NotResumable));
        };
        let view = match kubeclaw_store::schedule::resume_view(
            &deps.pool,
            kubeclaw_store::schedule::ScheduleId(schedule),
        )
        .await
        {
            Ok(Some(v)) => v,
            Ok(None) => return Err(Stop::Refused(Outcome::Refused)),
            Err(e) => {
                tracing::error!(error = ?e, turn_id = %turn_id, "turn resume: reading the schedule failed");
                return Err(Stop::Refused(Outcome::Failed));
            }
        };
        if view.cancelled_at.is_some() || view.failed_reason.is_some() {
            return Err(Stop::Refused(Outcome::Refused));
        }
        (
            ResumeMode::Scratch,
            Some(crate::schedule::framed_payload(&view.payload)),
            Vec::new(),
        )
    } else {
        let (text, attachments) = load_input(deps, &ctx, &record)
            .await
            .map_err(Stop::Refused)?;
        (ResumeMode::Continue, text, attachments)
    };
    let entry = ResumeEntry { mode, record };
    match super::run_turn_inner(
        deps,
        ctx,
        user_message,
        attachments,
        Vec::new(),
        None,
        Some(entry),
    )
    .await
    {
        Ok(route) => Ok(route),
        Err(e) => match e.downcast_ref::<ResumeRefused>() {
            Some(r) => Err(Stop::Refused(r.outcome)),
            None => Err(Stop::Sent(e)),
        },
    }
}

/// Where a crashed turn stood, from the raw rows after its input (spec 10.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TailState {
    /// (1) no rows: the first model call.
    NoRows,
    /// (2) the last row is an assistant row WITHOUT `tool_use`: the reply was stored, only the End may be missing.
    Reply { row_id: i64 },
    /// (3) the last assistant row has `tool_use` blocks and some `tool` rows are missing: `missing` are the unanswered calls
    /// `(tool_use id, tool name)` in `tool_use` order.
    Dangling {
        assistant_row_id: i64,
        missing: Vec<(String, String)>,
    },
    /// (4) the last batch is fully answered: the next model call.
    Answered,
}

/// [`TailState`] plus the loop counters: `assistant_rows` (A) and `tool_calls` (C), the total number of `tool_use` blocks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tail {
    pub state: TailState,
    pub assistant_rows: u32,
    pub tool_calls: u32,
}

/// Classifies the raw rows after a turn's input. `None` = inconsistent (the rows do not form `(assistant, tool*)*` where every `tool`
/// row answers a not yet answered `tool_use` of the assistant row before it; any `user` row; a text-only assistant row followed by
/// anything): the turn is `not_resumable`.
pub fn classify_tail(rows: &[TailMessage]) -> Option<Tail> {
    struct Batch {
        row_id: i64,
        /// `(id, name)` of every `tool_use` in order.
        calls: Vec<(String, String)>,
        answered: std::collections::HashSet<String>,
    }
    let mut assistant_rows = 0u32;
    let mut tool_calls = 0u32;
    let mut batch: Option<Batch> = None;
    for r in rows {
        match r.role {
            Role::User => return None,
            Role::Assistant => {
                // The previous assistant row must be complete: a text-only row ends the turn, a batch must be fully answered.
                if let Some(b) = &batch {
                    if b.calls.is_empty() || b.answered.len() != b.calls.len() {
                        return None;
                    }
                }
                let calls: Vec<(String, String)> = r
                    .content
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|b| b["type"] == "tool_use")
                    .filter_map(|b| {
                        Some((
                            b["id"].as_str()?.to_string(),
                            b["name"].as_str().unwrap_or_default().to_string(),
                        ))
                    })
                    .collect();
                assistant_rows += 1;
                tool_calls += u32::try_from(calls.len()).ok()?;
                batch = Some(Batch {
                    row_id: r.id,
                    calls,
                    answered: Default::default(),
                });
            }
            Role::Tool => {
                let b = batch.as_mut()?;
                let id = super::context::tool_result_id(&r.content)?;
                if !b.calls.iter().any(|(c, _)| c == id) || !b.answered.insert(id.to_string()) {
                    return None;
                }
            }
        }
    }
    let state = match &batch {
        None => TailState::NoRows,
        Some(b) if b.calls.is_empty() => TailState::Reply { row_id: b.row_id },
        Some(b) if b.answered.len() == b.calls.len() => TailState::Answered,
        Some(b) => TailState::Dangling {
            assistant_row_id: b.row_id,
            missing: b
                .calls
                .iter()
                .filter(|(id, _)| !b.answered.contains(id))
                .cloned()
                .collect(),
        },
    };
    Some(Tail {
        state,
        assistant_rows,
        tool_calls,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn assistant(id: i64, calls: &[(&str, &str)]) -> TailMessage {
        let mut blocks = vec![json!({"type": "text", "text": "thinking aloud"})];
        for (cid, name) in calls {
            blocks.push(json!({"type": "tool_use", "id": cid, "name": name, "input": {}}));
        }
        TailMessage {
            id,
            role: Role::Assistant,
            content: json!(blocks),
            delivered_summary: None,
            retracted: false,
            created_at: chrono::Utc::now(),
        }
    }

    fn tool(id: i64, tool_use_id: &str) -> TailMessage {
        TailMessage {
            id,
            role: Role::Tool,
            content: json!([{"type": "tool_result", "tool_use_id": tool_use_id, "content": "ok"}]),
            delivered_summary: None,
            retracted: false,
            created_at: chrono::Utc::now(),
        }
    }

    fn user(id: i64) -> TailMessage {
        TailMessage {
            id,
            role: Role::User,
            content: json!([{"type": "text", "text": "hi"}]),
            delivered_summary: None,
            retracted: false,
            created_at: chrono::Utc::now(),
        }
    }

    fn tail(rows: &[TailMessage]) -> Tail {
        classify_tail(rows).expect("consistent")
    }

    #[test]
    fn the_four_states() {
        let t = tail(&[]);
        assert_eq!(
            (t.state, t.assistant_rows, t.tool_calls),
            (TailState::NoRows, 0, 0)
        );
        // (2) a stored reply.
        let t = tail(&[
            assistant(11, &[("a", "t1")]),
            tool(12, "a"),
            assistant(13, &[]),
        ]);
        assert_eq!(
            (t.state, t.assistant_rows, t.tool_calls),
            (TailState::Reply { row_id: 13 }, 2, 1)
        );
        // (3) two parallel calls, one answered: the other is dangling.
        let t = tail(&[assistant(11, &[("a", "t1"), ("b", "t2")]), tool(12, "b")]);
        assert_eq!(
            t.state,
            TailState::Dangling {
                assistant_row_id: 11,
                missing: vec![("a".into(), "t1".into())]
            }
        );
        assert_eq!((t.assistant_rows, t.tool_calls), (1, 2));
        // (3) nothing answered, in tool_use order.
        let t = tail(&[assistant(11, &[("a", "t1"), ("b", "t2")])]);
        assert_eq!(
            t.state,
            TailState::Dangling {
                assistant_row_id: 11,
                missing: vec![("a".into(), "t1".into()), ("b".into(), "t2".into())]
            }
        );
        // (4) the batch is complete (answers may arrive in any order).
        let t = tail(&[
            assistant(11, &[("a", "t1"), ("b", "t2")]),
            tool(12, "b"),
            tool(13, "a"),
        ]);
        assert_eq!(
            (t.state, t.assistant_rows, t.tool_calls),
            (TailState::Answered, 1, 2)
        );
        // Two rounds, the second dangling.
        let t = tail(&[
            assistant(11, &[("a", "t1")]),
            tool(12, "a"),
            assistant(13, &[("c", "t3")]),
        ]);
        assert_eq!((t.assistant_rows, t.tool_calls), (2, 2));
        assert!(matches!(
            t.state,
            TailState::Dangling {
                assistant_row_id: 13,
                ..
            }
        ));
    }

    fn cancelled(
        tool: &str,
        input: &serde_json::Value,
    ) -> kubeclaw_store::approval_request::RestartCancelled {
        kubeclaw_store::approval_request::RestartCancelled {
            tool: tool.to_string(),
            arguments_sha256: super::super::approval::arguments_sha256(
                &super::super::approval::canonical_args(input),
            ),
            created_at: chrono::Utc::now(),
        }
    }

    #[test]
    fn a_cancelled_approval_matches_by_tool_and_canonical_arguments_once() {
        let a = json!({"path": "/a", "mode": "r"});
        // The same arguments in another key order are the same canonical string.
        let a_reordered = json!({"mode": "r", "path": "/a"});
        let b = json!({"path": "/b"});
        let missing = vec![
            ("c1".to_string(), "fs".to_string()),
            ("c2".to_string(), "fs".to_string()),
            ("c3".to_string(), "fs".to_string()),
            ("c4".to_string(), "other".to_string()),
        ];
        let inputs = std::collections::HashMap::from([
            ("c1".to_string(), a_reordered.clone()),
            ("c2".to_string(), a.clone()),
            ("c3".to_string(), b.clone()),
            ("c4".to_string(), a.clone()),
        ]);
        // One cancelled row for `fs` with the arguments of `a`: it matches the first call only (each row at most one call).
        let texts = dangling_texts(&missing, &inputs, &[cancelled("fs", &a)]);
        assert_eq!(
            texts,
            vec![
                ("c1".to_string(), APPROVAL_DANGLING_TEXT),
                ("c2".to_string(), DANGLING_TEXT),
                ("c3".to_string(), DANGLING_TEXT),
                ("c4".to_string(), DANGLING_TEXT),
            ]
        );
        // Two rows match two calls; a row of another tool never matches.
        let texts = dangling_texts(
            &missing,
            &inputs,
            &[
                cancelled("fs", &a),
                cancelled("fs", &b),
                cancelled("zzz", &a),
            ],
        );
        assert_eq!(texts[0].1, APPROVAL_DANGLING_TEXT);
        assert_eq!(
            texts[1].1, DANGLING_TEXT,
            "the first row was used by c1; c2 has the same digest but no row left"
        );
        assert_eq!(texts[2].1, APPROVAL_DANGLING_TEXT);
        assert_eq!(texts[3].1, DANGLING_TEXT);
        // No cancelled rows: every call gets the default text; a call with no stored input never matches.
        let none = dangling_texts(
            &missing,
            &std::collections::HashMap::new(),
            &[cancelled("fs", &a)],
        );
        assert!(none.iter().all(|(_, t)| *t == DANGLING_TEXT));
    }

    #[test]
    fn the_texts_are_the_specs_verbatim() {
        assert_eq!(
            DANGLING_TEXT,
            "The coordinator restarted while this tool call was in progress; it may or may not have completed. Check before repeating it."
        );
        assert_eq!(
            APPROVAL_DANGLING_TEXT,
            "This tool call was waiting for approval when the coordinator restarted; it did not run."
        );
    }

    #[test]
    fn entry_errors_are_typed_for_a_continued_turn_only() {
        let plain = || anyhow::anyhow!("boom");
        let kept = entry_error(false, plain());
        assert!(
            kept.downcast_ref::<ResumeRefused>().is_none(),
            "a fresh turn keeps its error"
        );
        let failed = entry_error(true, plain());
        assert_eq!(
            failed.downcast_ref::<ResumeRefused>().unwrap().outcome,
            Outcome::Failed
        );
        let gone = entry_error(true, anyhow::Error::new(super::super::AttachmentNotOwned));
        assert_eq!(
            gone.downcast_ref::<ResumeRefused>().unwrap().outcome,
            Outcome::NotResumable
        );
        let denied = entry_error(true, anyhow::Error::new(super::super::PrincipalDisabled));
        assert_eq!(
            denied.downcast_ref::<ResumeRefused>().unwrap().outcome,
            Outcome::Refused
        );
        // The speech-to-text fallback failing is a plain failure; a missing capability stays not resumable.
        let stt_failed = entry_error(true, super::super::AudioTranscriptionFailed.into());
        assert_eq!(
            stt_failed.downcast_ref::<ResumeRefused>().unwrap().outcome,
            Outcome::Failed
        );
        let no_capability = entry_error(true, super::super::AudioTranscriptionUnavailable.into());
        assert_eq!(
            no_capability
                .downcast_ref::<ResumeRefused>()
                .unwrap()
                .outcome,
            Outcome::NotResumable
        );
        // An already typed refusal is kept as it is.
        let typed = entry_error(true, refused(Outcome::NotResumable));
        assert_eq!(
            typed.downcast_ref::<ResumeRefused>().unwrap().outcome,
            Outcome::NotResumable
        );
    }

    #[test]
    fn inconsistent_sequences_are_rejected() {
        // A tool row first.
        assert!(classify_tail(&[tool(11, "a")]).is_none());
        // A user row after the input.
        assert!(classify_tail(&[user(11)]).is_none());
        assert!(classify_tail(&[assistant(11, &[]), user(12)]).is_none());
        // Two assistant rows with an unanswered tool_use between.
        assert!(classify_tail(&[assistant(11, &[("a", "t1")]), assistant(12, &[])]).is_none());
        // A text-only assistant row followed by another row.
        assert!(classify_tail(&[assistant(11, &[]), assistant(12, &[])]).is_none());
        assert!(classify_tail(&[assistant(11, &[]), tool(12, "a")]).is_none());
        // A tool row for an unknown id, a duplicate answer, an answer of an earlier batch.
        assert!(classify_tail(&[assistant(11, &[("a", "t1")]), tool(12, "zzz")]).is_none());
        assert!(
            classify_tail(&[assistant(11, &[("a", "t1")]), tool(12, "a"), tool(13, "a")]).is_none()
        );
        assert!(classify_tail(&[
            assistant(11, &[("a", "t1")]),
            tool(12, "a"),
            assistant(13, &[("b", "t2")]),
            tool(14, "a")
        ])
        .is_none());
        // A tool row without a tool_result block.
        let bad = TailMessage {
            id: 12,
            role: Role::Tool,
            content: json!([]),
            delivered_summary: None,
            retracted: false,
            created_at: chrono::Utc::now(),
        };
        assert!(classify_tail(&[assistant(11, &[("a", "t1")]), bad]).is_none());
    }

    #[test]
    fn a_cancelled_row_from_before_the_dangling_assistant_row_is_left_out() {
        let a = json!({"path": "/a"});
        let call_row_at = chrono::Utc::now();
        let mut earlier = cancelled("fs", &a);
        earlier.created_at = call_row_at - chrono::Duration::seconds(30);
        let mut later = cancelled("fs", &a);
        later.created_at = call_row_at + chrono::Duration::seconds(1);
        let missing = vec![("c1".to_string(), "fs".to_string())];
        let inputs = std::collections::HashMap::from([("c1".to_string(), a.clone())]);
        // The row of an earlier restart does not make the later identical call "did not run".
        let kept = cancelled_since(vec![earlier.clone()], call_row_at);
        assert!(kept.is_empty());
        assert_eq!(dangling_texts(&missing, &inputs, &kept)[0].1, DANGLING_TEXT);
        // A row raised after the assistant row still matches, and the earlier one beside it is not consumed in its place.
        let kept = cancelled_since(vec![earlier, later], call_row_at);
        assert_eq!(kept.len(), 1);
        assert_eq!(
            dangling_texts(&missing, &inputs, &kept)[0].1,
            APPROVAL_DANGLING_TEXT
        );
    }
}
