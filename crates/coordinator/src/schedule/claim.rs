//! The schedule claim of an active-mode fire (docs/specs/2026-12-11-v2-coordinator-ha.md HA-D7): the row is locked
//! (`FOR UPDATE SKIP LOCKED`) before the running-turn check, the in-memory slot and quota, so exactly one replica fires an occurrence
//! and a replica that loses the race consumes nothing.

use super::FireOutcome;
use crate::turn::TurnDeps;
use kubeclaw_store::schedule::{claim_due, DueClaim, ScheduleRow};
use kubeclaw_store::turn_slot::{occupied, try_lock_admission};

/// A held claim: the transaction whose connection owns the row's lock, and the locked row. Every write for the fire goes on `tx`;
/// a write on any other connection waits for the lock this transaction holds and never returns.
pub(super) struct ClaimTx {
    pub tx: sqlx::Transaction<'static, sqlx::Postgres>,
    // Kept for the locked row's current columns; the fire itself reads the snapshot, which the claim's predicate proved current.
    #[allow(dead_code)]
    pub row: ScheduleRow,
}

pub(super) enum Claimed {
    Held(Box<ClaimTx>),
    Done(FireOutcome),
}

/// Logs one line per deferral episode of a schedule whose conversation is busy (spec R9).
pub(super) fn note_busy(deps: &TurnDeps, row: &ScheduleRow) {
    if deps.turn_control.note_deferred(row.id.0) {
        tracing::info!(
            schedule_id = %row.id.0,
            channel_instance = ?row.channel_instance,
            conversation_ref = ?row.conversation_ref,
            "schedule fire deferred: conversation busy"
        );
    }
}

/// Locks the snapshot's occurrence, then checks the durable running-turn row. Dropping `Held` rolls the transaction back.
pub(super) async fn claim_first(
    deps: &TurnDeps,
    snapshot: &ScheduleRow,
) -> anyhow::Result<Claimed> {
    let mut tx = deps.pool.begin().await?;
    let row = match claim_due(&mut tx, snapshot.id, snapshot.next_fire_at).await? {
        DueClaim::Claimed(row) => row,
        DueClaim::Cancelled => return Ok(Claimed::Done(FireOutcome::SkippedCancelled)),
        DueClaim::Elsewhere => {
            tracing::debug!(schedule_id = %snapshot.id.0, "schedule fire left to another replica: claimed, advanced or failed there");
            return Ok(Claimed::Done(FireOutcome::Deferred));
        }
    };
    if row.pending_delivery {
        tracing::warn!(
            schedule_id = %row.id.0,
            "suppressing schedule firing: a prior result is still pending delivery"
        );
        return Ok(Claimed::Done(FireOutcome::Suppressed));
    }
    // HA R7: the cheap early-out first, then the admission lock (try, never waits) and `occupied` (running OR queued), so a fire that
    // cannot take the slot has consumed nothing and stays due. The lock lives to the commit of the fire.
    if kubeclaw_store::turn::running_in_conversation(
        &mut *tx,
        &row.channel_instance,
        &row.conversation_ref,
    )
    .await?
    {
        note_busy(deps, &row);
        return Ok(Claimed::Done(FireOutcome::Deferred));
    }
    let locked = try_lock_admission(&mut tx, &row.channel_instance, &row.conversation_ref).await?;
    if !locked || occupied(&mut *tx, &row.channel_instance, &row.conversation_ref).await? {
        note_busy(deps, &row);
        return Ok(Claimed::Done(FireOutcome::Deferred));
    }
    Ok(Claimed::Held(Box::new(ClaimTx { tx, row })))
}
