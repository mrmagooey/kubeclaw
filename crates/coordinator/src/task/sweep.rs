//! The task sweeper (spec §10), run by `task::task_tick` BEFORE delivery so a timeout's follow-up is delivered
//! in the same tick. Five steps, each its own statement(s): time out overdue running tasks, cancel the
//! running tasks of a removed capability, cancel the running Jobs of removed tools and the running Jobs and subagent runs of disabled users, drop the staged
//! output of ended tasks, and tell capabilities about tasks that ended without their
//! completion (retried with growing pauses for 24 hours, five seconds per call).

use super::cap_notice::{self, Outcome};
use crate::turn::TurnDeps;
use kubeclaw_broker::KeyRing;
use kubeclaw_store::registry;
use kubeclaw_store::task::{self, TaskRow};
use std::time::Duration;

pub const SWEEP_BATCH: i64 = 100;
pub const NOTIFY_BATCH: i64 = 10;
pub const CAP_NOTIFY_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Default, PartialEq, Eq)]
pub struct SweepReport {
    pub timed_out: usize,
    pub capability_removed: u64,
    pub tool_removed: u64,
    pub principal_disabled: u64,
    pub output_chunks_dropped: u64,
    pub outputs_cleared: u64,
    pub pending_retractions_purged: u64,
    pub notified: usize,
}

pub async fn sweep(deps: &TurnDeps) -> anyhow::Result<SweepReport> {
    let timed_out = task::timeout_overdue(&deps.pool, SWEEP_BATCH).await?;
    for id in &timed_out {
        tracing::warn!(task = %id.0, "a background task passed its deadline and timed out");
    }
    let capability_removed = task::cancel_removed_capabilities(&deps.pool, SWEEP_BATCH).await?;
    if capability_removed > 0 {
        tracing::warn!(
            count = capability_removed,
            "cancelled the running tasks of removed capabilities"
        );
    }
    let tool_removed = task::cancel_removed_tools(&deps.pool, SWEEP_BATCH).await?;
    if tool_removed > 0 {
        tracing::warn!(
            count = tool_removed,
            "cancelled the running background Jobs of removed or undeclared tools"
        );
    }
    let principal_disabled = task::cancel_disabled_principal_jobs(&deps.pool, SWEEP_BATCH).await?;
    if principal_disabled > 0 {
        tracing::warn!(
            count = principal_disabled,
            "cancelled the running background Jobs and subagent runs of disabled users"
        );
    }
    let output = kubeclaw_store::task_output::sweep_task_output(&deps.pool, SWEEP_BATCH).await?;
    if output.chunks_dropped + output.outputs_cleared > 0 {
        tracing::info!(
            chunks_dropped = output.chunks_dropped,
            outputs_cleared = output.outputs_cleared,
            "dropped staged task output of ended tasks"
        );
    }
    let pending_retractions_purged = kubeclaw_store::conversation::purge_pending_retractions(&deps.pool).await?;
    if pending_retractions_purged > 0 {
        tracing::info!(count = pending_retractions_purged, "purged expired pending message retractions");
    }
    let notified = notify_capabilities(deps).await?;
    Ok(SweepReport {
        timed_out: timed_out.len(),
        capability_removed,
        tool_removed,
        principal_disabled,
        output_chunks_dropped: output.chunks_dropped,
        outputs_cleared: output.outputs_cleared,
        pending_retractions_purged,
        notified,
    })
}

/// How many undelivered notices one tick closes at the window (the rest follow on the next ticks).
pub const EXPIRE_BATCH: i64 = 500;

async fn notify_capabilities(deps: &TurnDeps) -> anyhow::Result<usize> {
    // Leader duty (HA-D7): a follower sends nothing, expires nothing and leaves `cap_notified_at` alone.
    if !deps.background.singletons().gate().verify().await {
        return Ok(0);
    }
    // Expiry needs no keyring and runs before anything else: a notice older than the window is closed once and counted.
    if let Err(e) = expire_stale(deps).await {
        // Delivery does not depend on expiry: the next tick expires again.
        tracing::error!(error = ?e, "expiring capability task-ended notices failed");
    }
    // Without a signing key this coordinator cannot authenticate to a capability: nobody is notified and nothing is
    // counted here. The rows stay due and are counted once, as `expired`, when they pass the window (the capability
    // still learns from the 409 of a late completion).
    let Some(keyring) = deps.keyring.as_ref() else {
        return Ok(0);
    };
    let rows = task::pending_capability_notices(&deps.pool, NOTIFY_BATCH).await?;
    let results =
        futures::future::join_all(rows.iter().map(|row| notify_one(deps, keyring, row))).await;
    let mut sent = 0;
    for (row, result) in rows.iter().zip(results) {
        match result {
            Ok(true) => sent += 1,
            Ok(false) => {}
            Err(e) => {
                tracing::error!(task = %row.id.0, error = ?e, "notifying a capability failed");
                // A row whose bookkeeping keeps failing must still leave the batch: count it as a failed attempt
                // (with the same growing delay), or it would sit at the head of the due rows for ever.
                record_failed_attempt(deps, row).await;
            }
        }
    }
    Ok(sent)
}

async fn expire_stale(deps: &TurnDeps) -> anyhow::Result<()> {
    let expired = task::expire_capability_notices(&deps.pool, EXPIRE_BATCH).await?;
    if expired > 0 {
        cap_notice::count(Outcome::Expired, expired);
        tracing::warn!(
            count = expired,
            "expired capability task-ended notices that were never delivered"
        );
    }
    Ok(())
}

/// Schedules the next attempt from the attempts made BEFORE this failure and counts the retry; returns the new
/// attempt count (0 when the row is already closed).
async fn record_failed_attempt(deps: &TurnDeps, row: &TaskRow) -> i32 {
    let delay = task::cap_notify_delay_secs(row.cap_notify_attempts);
    match task::record_capability_notify_failure(&deps.pool, row.id, delay).await {
        Ok(attempts) => {
            // 0: the row was closed meanwhile (delivered, expired or skipped elsewhere); nothing was rescheduled.
            if attempts > 0 {
                cap_notice::count(Outcome::Retried, 1);
            }
            attempts
        }
        Err(e) => {
            tracing::error!(task = %row.id.0, error = ?e, "recording a failed capability notification failed");
            0
        }
    }
}

/// Closes a row that owes no call and counts it `skipped`.
async fn close_skipped(deps: &TurnDeps, row: &TaskRow) -> anyhow::Result<bool> {
    if task::mark_capability_notified(&deps.pool, row.id).await? {
        cap_notice::count(Outcome::Skipped, 1);
    }
    Ok(false)
}

/// `Ok(true)` = notified, `Ok(false)` = nothing to tell (closed without a call, or the attempt failed and was
/// rescheduled), `Err` = the bookkeeping failed.
async fn notify_one(deps: &TurnDeps, keyring: &KeyRing, row: &TaskRow) -> anyhow::Result<bool> {
    // An erased principal's task is closed without a call and without minting an identity token for the erased user.
    if cap_notice::is_erased(row) {
        return close_skipped(deps, row).await;
    }
    let Some(cap) = registry::get_capability(&deps.pool, &row.capability).await? else {
        // The capability no longer exists: nobody to tell, and never retried forever.
        return close_skipped(deps, row).await;
    };
    // An upstream capability is never told of a task end: it cannot have started a task, and a notification would carry the
    // KubeClaw identity token the upstream is never given. Closed so the row is not retried.
    if cap.upstream.is_some() {
        return close_skipped(deps, row).await;
    }
    // A claim-free identity token for the CAPABILITY's audience, naming the task's own principal and context.
    let token = keyring.mint_identity(
        &row.principal.0.to_string(),
        &row.channel_instance,
        &row.conversation_ref,
        &row.capability,
        crate::capability::delegation_ttl(),
    )?;
    let (end_reason, actor) = cap_notice::pair_of(row);
    let sent = tokio::time::timeout(
        CAP_NOTIFY_TIMEOUT,
        deps.capabilities.notify_task_ended(
            &cap.endpoint,
            &token,
            &row.external_id,
            row.status.as_str(),
            end_reason.as_str(),
            actor.as_str(),
        ),
    )
    .await;
    match sent {
        Ok(Ok(())) => {
            // Counted only when this call closed the row (another replica or the expiry may have closed it first).
            if task::mark_capability_notified(&deps.pool, row.id).await? {
                cap_notice::count(Outcome::Delivered, 1);
            }
            Ok(true)
        }
        failed => {
            // Not closed: the row is due again after a growing pause, until the window ends.
            let attempts = record_failed_attempt(deps, row).await;
            tracing::warn!(
                capability = ?row.capability, external_id = ?row.external_id, attempts,
                timed_out = failed.is_err(),
                "a capability did not accept a task-ended notification"
            );
            Ok(false)
        }
    }
}
