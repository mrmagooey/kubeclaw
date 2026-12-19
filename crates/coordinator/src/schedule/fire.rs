//! The post-claim half of a scheduled fire: quota, the deny checks, the fresh `authorize()`, then the advance, the pending flag and the
//! turn row in one transaction (the claim's own when a claim is held, HA-D7).

use super::claim::ClaimTx;
use super::{FireOutcome, Prepared, ScheduledRun};
use crate::quota::{self, QuotaDecision, QuotaKind};
use crate::turn::control::SlotGuard;
use crate::turn::{TurnContext, TurnDeps};
use kubeclaw_policy::{AuthzRequest, Decision, ResourceRef, Verb};
use kubeclaw_store::conversation::load_conversation;
use kubeclaw_store::schedule::ScheduleRow;
use kubeclaw_store::ChannelInstanceId;

/// Everything of `prepare_fire` after the conversation's slot is held, from the quota check to the started turn. With `Some(claim)`
/// every write goes on the claim's transaction (it holds the schedule row's lock); a deny commits it so the failed mark and the audit row
/// persist, and every other early return drops it (a rollback of nothing).
pub(super) async fn fire_checked(
    deps: &TurnDeps,
    row: &ScheduleRow,
    now: chrono::DateTime<chrono::Utc>,
    slot: SlotGuard,
    mut claim: Option<ClaimTx>,
) -> anyhow::Result<Prepared> {
    let turn_id = crate::ids::TurnId(slot.turn_id().to_string());
    // M2a spec §7: quota also bounds schedule FIRING -- this is the control
    // that stops a recurring schedule from generating unbounded spend once
    // it exists. Checked before conversation load/authorize, same position
    // `run_turn_body` gives its own per-turn quota check. Unlike the deny
    // cases below, a quota-exceeded firing never reaches `authorize()`, so
    // it is audited directly here via `deny`, exactly like the other three
    // deny cases that never call `authorize()`.
    match quota::check_and_consume(
        &deps.pool,
        &row.principal,
        Some(&row.channel_instance),
        QuotaKind::ScheduleFire,
    )
    .await?
    {
        QuotaDecision::Allow => {}
        QuotaDecision::Exceeded { retry_after_secs } => {
            return deny_held(
                deps,
                row,
                &format!("quota exceeded for schedule_fire; retry after {retry_after_secs}s"),
                &mut claim,
            )
            .await;
        }
        // fu-11: never a numeric retry-after for the anonymous fail-closed
        // case -- see `quota::ANONYMOUS_DENIED_MESSAGE`'s own doc comment.
        QuotaDecision::AnonymousDenied => {
            tracing::warn!(reason = crate::turn::ANONYMOUS_NO_BUCKET_REASON, schedule_id = ?row.id, "scheduled turn refused: anonymous sender with no schedule_fire bucket");
            return deny_held(deps, row, quota::ANONYMOUS_DENIED_MESSAGE, &mut claim).await;
        }
    }

    // Property 4: an originated turn has no wire payload -- there is no
    // `Inbound`, so architecture §7 steps 2-3 (signature verification,
    // identity resolution) are meaningless and are skipped entirely, not
    // faked. The conversation is loaded, never created: for an originated
    // turn it is the premise, and `load_conversation` (unlike
    // `load_or_create_conversation`) returns `None` rather than silently
    // manufacturing a fresh, history-free one (M2a spec §6.2).
    let Some(conversation) =
        load_conversation(&deps.pool, &row.channel_instance, &row.conversation_ref).await?
    else {
        return deny_held(
            deps,
            row,
            "conversation was deleted or garbage-collected",
            &mut claim,
        )
        .await;
    };

    // Deny case: deactivated principal. `authorize()` only evaluates
    // grants, never `user.status` -- this task checks status explicitly
    // because nothing else in the call graph does.
    let active: Option<bool> =
        kubeclaw_store::rbac::user_is_active(&deps.pool, row.principal.0).await?;
    match active {
        Some(true) => {}
        Some(false) => return deny_held(deps, row, "principal was deactivated", &mut claim).await,
        None => return deny_held(deps, row, "principal no longer exists", &mut claim).await,
    }

    // Deny case: deleted channel instance. Must run BEFORE `authorize()`,
    // not after: `role_binding` rows ceilinging a channel are not foreign-
    // keyed to `channel_instance` (crates/store/migrations/0002_rbac.sql),
    // so a deleted channel instance's stale ceiling grants would otherwise
    // let `authorize()` say `Allow`.
    let channel_exists: bool =
        kubeclaw_store::registry::channel_instance_exists(&deps.pool, &row.channel_instance)
            .await?;
    if !channel_exists {
        return deny_held(deps, row, "channel instance was deleted", &mut claim).await;
    }

    // Property 2: a FRESH authorize() against current state -- never a
    // decision captured when the schedule was created (M2a spec §6.2;
    // architecture §7 step 9 sets this precedent for inline tool calls).
    // Covers deny cases "revoked grant" and "narrowed ceiling" in one call;
    // `SqlPolicyEngine` writes its own audit row for both allow and deny,
    // so this task does not audit this branch itself.
    let resource = format!("schedule:{}", row.id.0);
    let decision = deps
        .policy
        .authorize(&AuthzRequest {
            principal: row.principal,
            verb: Verb::Invoke,
            resource: ResourceRef(resource),
            channel: Some(ChannelInstanceId(row.channel_instance.clone())),
            via: None,
            rationale: None,
            agent_run: None,
        })
        .await?;
    if let Decision::Deny { reason } = decision {
        let written = match claim.as_mut() {
            Some(c) => {
                kubeclaw_store::schedule::mark_schedule_failed_tx(&mut c.tx, row.id, &reason)
                    .await?
            }
            None => {
                kubeclaw_store::schedule::mark_schedule_failed(&deps.pool, row.id, &reason).await?
            }
        };
        if let Some(c) = claim.take() {
            c.tx.commit().await?;
        }
        return match written {
            kubeclaw_store::schedule::ScheduleWrite::SkippedCancelled => {
                Ok(Prepared::Done(FireOutcome::SkippedCancelled))
            }
            // `Missing`: deleted underneath us; the deny stands.
            _ => Ok(Prepared::Done(FireOutcome::Denied(reason))),
        };
    }

    // Property 4 (continued): the turn enters at architecture §7 step 4
    // onward, built directly from the schedule row -- no `Inbound` is
    // synthesized anywhere in this path.
    let ctx = TurnContext {
        started_via: None,
        kind: crate::turn::TurnKind::Scheduled,
        native_identity: None,
        native_message_id: None,
        origin: crate::secrets::resolve::TurnOrigin::not_direct(), // a scheduled turn is never DIRECT (spec 5.1)
        conversation,
        principal: row.principal,
        channel_instance: row.channel_instance.clone(),
        conversation_ref: row.conversation_ref.clone(),
        turn_id,
    };

    start_turn(deps, row, now, ctx, slot, claim).await
}

/// The write half of a started fire: the advance, `last_turn_id`, the pending flag and the turn's durable row in ONE transaction (the
/// claim's when one is held), then the bind. Nothing is written when a cancel won the advance.
async fn start_turn(
    deps: &TurnDeps,
    row: &ScheduleRow,
    now: chrono::DateTime<chrono::Utc>,
    ctx: TurnContext,
    slot: SlotGuard,
    claim: Option<ClaimTx>,
) -> anyhow::Result<Prepared> {
    // G2 R7: advance FIRST. A cancel that landed between the authorize()
    // above and here makes this UPDATE match no row (its SQL predicate is
    // `cancelled_at IS NULL`); we then stop before ANY side effect -- no
    // bind_turn, no last_turn_id, no pending flag, no turn. The reasoning
    // below about advancing before the turn still holds (at most one
    // attempt per due occurrence; a crash loses one firing, accepted).
    // Advanced BEFORE the turn runs, not after (Task 10's second fix, same
    // reasoning as `pending_delivery` immediately below): the guarantee is
    // "at most one attempt per due occurrence", and this occurrence stops
    // being due the moment this turn starts, not once it finishes.
    // Advancing only on success would mean a schedule whose turn keeps
    // hitting an internal error (not a *deny* -- every deny case above
    // already returned) re-fires on every single poll forever, which is
    // this very task's original wedge bug wearing a different coat. The
    // tradeoff: a crash between this line and `run_turn` completing loses
    // that one firing. Accepted -- the alternative is an unbounded retry
    // storm of paid LLM/Job cost, which is strictly worse than skipping one
    // occurrence.
    //
    // T10 (docs/specs/2026-11-30-v2-durable-turns.md): the advance, `last_turn_id`, `pending_delivery` and the turn's durable row
    // (`running`: the slot is already held) are ONE transaction, so a crash leaves either none of them or all of them. After a
    // crash with all of them, recovery ends the row `interrupted` and the redelivery state stays consistent. A cancel that wins
    // (SkippedCancelled / Missing) wrote nothing, so the transaction is simply dropped (rolled back).
    // The turn id was minted as a uuid above; the parse cannot fail.
    let mut turn_row = crate::turn::durable::running_row(
        deps.background.instance_id(),
        kubeclaw_store::turn::TurnKind::Scheduled,
        uuid::Uuid::parse_str(&ctx.turn_id.0)?,
        &row.channel_instance,
        &row.conversation_ref,
        row.principal.0,
        ctx.conversation.0,
        row.id.0.to_string(),
    );
    // Spec 6 item 1 (turn resume): the `pre_input` record rides the same insert, so a crash before the prompt is stored is re-runnable.
    turn_row.resume = Some(kubeclaw_store::turn::ResumeRecord::pre_input(row.id.0));
    let mut tx = match claim {
        Some(c) => c.tx,
        None => deps.pool.begin().await?,
    };
    match kubeclaw_store::schedule::advance_next_fire_at_tx(&mut tx, row.id, &row.trigger, now)
        .await?
    {
        kubeclaw_store::schedule::ScheduleWrite::Applied => {}
        kubeclaw_store::schedule::ScheduleWrite::SkippedCancelled => {
            return Ok(Prepared::Done(FireOutcome::SkippedCancelled));
        }
        kubeclaw_store::schedule::ScheduleWrite::Missing => {
            anyhow::bail!("schedule {} vanished while firing", row.id.0);
        }
    }
    // Fix A (final review round): records the turn_id -> schedule mapping that `ConnectionRegistry`'s redelivery hook (wired in
    // `kubeclaw-coordinator`'s `run_server`) needs to clear `pending_delivery` when a buffered result set below is later redelivered
    // on reconnect -- a transition the immediate `RouteOutcome::Delivered` check further down can only ever catch for a connection
    // that was already live when this turn ran.
    kubeclaw_store::schedule::set_last_turn_id_tx(&mut tx, row.id, &ctx.turn_id.0).await?;
    // Marked pending BEFORE the turn runs, not after: the guarantee is "at most one undelivered result", and the result becomes
    // undelivered the moment this turn starts producing one, not once it finishes.
    kubeclaw_store::schedule::set_pending_delivery_tx(&mut tx, row.id, true).await?;
    let inserted = kubeclaw_store::turn::insert_running(&mut tx, &turn_row).await?;
    // The unique index is the backstop of the admission lock (HA R7): a lost slot drops the transaction, which rolls back the advance,
    // `last_turn_id` and the pending flag, and the schedule stays due. (The quota unit is consumed already; only a row the lock does
    // not cover reaches this.) The slot guard drops with the return.
    if inserted != kubeclaw_store::turn::InsertRunning::Inserted {
        super::claim::note_busy(deps, row);
        return Ok(Prepared::Done(FireOutcome::Deferred));
    }
    tx.commit().await?;

    // Bind before `run_turn`'s first `send_*`, after the commit: an originated turn never passes through `channel::mod`'s
    // `handle_inbound` (the only other `bind_turn` caller), so without this call `send_end` below has no `instance_id` to route
    // through, `RouteOutcome::Delivered` could never happen for a fired schedule, and `pending_delivery` would wedge forever.
    deps.outbound
        .bind_turn(&ctx.turn_id.0, &row.channel_instance);
    Ok(Prepared::Run(Box::new(ScheduledRun {
        ctx,
        payload: row.payload.clone(),
        schedule: row.id,
        _slot: slot,
    })))
}

/// Writes an audit row directly into `authz_audit`
/// (`crates/store/migrations/0004_audit_quota.sql`) and marks the schedule
/// failed (first; if the schedule is cancelled nothing is written, G2 R6).
/// Used only for the deny cases that never call `authorize()`
/// (quota exceeded, deactivated principal, deleted channel instance, deleted
/// conversation) -- the two that do call `authorize()` (revoked grant,
/// narrowed ceiling) get their audit row from `SqlPolicyEngine` itself and
/// must not double-audit by also calling this. "Never a silent drop" (M2a
/// spec §6.2) applies to every deny case equally; it would be a real gap if
/// only the `authorize()`-routed cases were audited and the rest no longer
/// wrote anything the moment their checks moved out of the `authorize()`
/// call path.
async fn deny(
    deps: &TurnDeps,
    row: &ScheduleRow,
    reason: &str,
    mut claim: Option<&mut ClaimTx>,
) -> anyhow::Result<FireOutcome> {
    use kubeclaw_store::schedule::ScheduleWrite;
    // Cancelled wins (G2 D3a): a cancelled schedule is neither failed nor
    // audited as a failure by the scheduler. The audit row is written after
    // the mark; if that INSERT fails the error is logged by
    // `fire_due_schedules` and the schedule stays failed (accepted, spec 5.3).
    // A held claim's `FOR UPDATE` lock makes any write to the row on another connection wait for it, so both writes go on the claim's.
    let marked = match claim.as_deref_mut() {
        Some(c) => {
            kubeclaw_store::schedule::mark_schedule_failed_tx(&mut c.tx, row.id, reason).await?
        }
        None => kubeclaw_store::schedule::mark_schedule_failed(&deps.pool, row.id, reason).await?,
    };
    if marked == ScheduleWrite::SkippedCancelled {
        return Ok(FireOutcome::SkippedCancelled);
    }
    let resource = format!("schedule:{}", row.id.0);
    match claim {
        Some(c) => {
            kubeclaw_store::audit::insert_schedule_deny_audit(
                &mut *c.tx,
                row.principal.0,
                &resource,
                reason,
            )
            .await?
        }
        None => {
            kubeclaw_store::audit::insert_schedule_deny_audit(
                &deps.pool,
                row.principal.0,
                &resource,
                reason,
            )
            .await?
        }
    }

    Ok(FireOutcome::Denied(reason.to_string()))
}

/// [`deny`] for a fire that may hold a claim: the failed mark and the audit row ride the claim's transaction, which is committed so they persist.
async fn deny_held(
    deps: &TurnDeps,
    row: &ScheduleRow,
    reason: &str,
    claim: &mut Option<ClaimTx>,
) -> anyhow::Result<Prepared> {
    let outcome = deny(deps, row, reason, claim.as_mut()).await?;
    if let Some(c) = claim.take() {
        c.tx.commit().await?;
    }
    Ok(Prepared::Done(outcome))
}
