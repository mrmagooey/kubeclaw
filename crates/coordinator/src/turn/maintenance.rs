//! Maintenance slots (docs/specs/2026-12-11-v2-coordinator-ha.md HA-D9; R7): the holders that take a conversation's slot without a
//! turn (conversation delete, principal erase, retention, orphan heal) hold the in-memory slot as before and, in active mode, a
//! `running` row of kind `maintenance` as well, so a message admitted on another replica queues behind them and a peer's holder
//! sees the key as taken. The row id is the in-memory turn id (the orphan sweep sees the row live), its principal is the anonymous
//! one as for the synthetic holders before, and `source_ref` names the holder. Single mode writes no row.

use std::sync::Arc;

use kubeclaw_store::turn::{self as store, EndReason, NewTurn, TurnKind};
use kubeclaw_store::turn_slot::acquire_maintenance;
use kubeclaw_store::{PrincipalId, ANONYMOUS_PRINCIPAL};
use sqlx::PgPool;
use uuid::Uuid;

use super::control::{Admission, Owner, SlotGuard, SlotKey, TurnControl};
use super::durable::LEASE;

/// The row a holder owns in active mode.
struct HeldRow {
    pool: PgPool,
    id: Uuid,
    owner: Uuid,
}

impl HeldRow {
    async fn end(&self) {
        match store::end_if_owned(&self.pool, self.id, self.owner, EndReason::Completed).await {
            Ok(_) => {}
            Err(e) => {
                tracing::warn!(error = ?e, turn_id = %self.id, "ending the maintenance row failed; the orphan sweep will end it")
            }
        }
    }
}

/// A held conversation slot of a maintenance holder: the in-memory guard and, in active mode, the row. Ending the row comes before the
/// release of the in-memory slot: a queued message the end promotes enters through `enter_granted`, which queues behind the held guard
/// and takes the in-memory slot the moment the guard drops, so the two halves never disagree about who holds the key.
pub struct MaintenanceSlot {
    guard: Option<SlotGuard>,
    row: Option<HeldRow>,
}

impl MaintenanceSlot {
    /// The id of the holder's row (`None` in single mode); tests read it.
    pub fn row_id(&self) -> Option<Uuid> {
        self.row.as_ref().map(|r| r.id)
    }

    /// Ends the row (if any) and releases the slot. The erase deletes the row with the conversation, so for a delete this is a harmless
    /// zero-row write.
    pub async fn finish(mut self) {
        if let Some(row) = self.row.take() {
            row.end().await;
        }
        self.guard.take();
    }
}

impl Drop for MaintenanceSlot {
    fn drop(&mut self) {
        let (guard, row) = (self.guard.take(), self.row.take());
        let Some(row) = row else { return };
        // `Drop` never awaits: the end is a spawned best-effort write that keeps the guard until it is done. Without a runtime (or
        // after the process stopped) the row stays `running` and recovery ends it `interrupted`.
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        rt.spawn(async move {
            row.end().await;
            drop(guard);
        });
    }
}

fn holder_row(id: Uuid, owner: Uuid, key: &SlotKey, holder: &'static str) -> NewTurn {
    NewTurn {
        id,
        kind: TurnKind::Maintenance,
        channel_instance_id: key.channel_instance.clone(),
        conversation_ref: key.conversation_ref.clone(),
        principal_id: ANONYMOUS_PRINCIPAL,
        conversation_id: None,
        source_ref: Some(holder.to_string()),
        payload: None,
        owner,
        lease: LEASE,
        resume: None,
        admitted_by: None,
        owner_subject: None,
    }
}

/// Takes `key`'s slot for `holder` (`delete`, `erase`, `retention` or `heal`) without waiting: the in-memory slot first, then in
/// active mode the maintenance row under the admission lock (`require_empty`: no `queued` row waits either; otherwise only a `running`
/// row refuses). `None` = busy (either half refusing releases the other) or the database failed (fail closed).
pub async fn acquire(
    control: &Arc<TurnControl>,
    key: &SlotKey,
    holder: &'static str,
    require_empty: bool,
) -> Option<MaintenanceSlot> {
    // A draining replica starts no maintenance (HA-D22): busy, so the caller retries or skips.
    if control.is_draining() {
        return None;
    }
    let id = Uuid::new_v4();
    let active = control.db_slots().zip(control.instance_id());
    let admission = Admission {
        turn_id: if active.is_some() {
            id.to_string()
        } else {
            format!("{holder}-{id}")
        },
        owner: Owner::new(PrincipalId(ANONYMOUS_PRINCIPAL), ""),
        idempotency_key: None,
    };
    let guard = control.try_start(key.clone(), admission)?;
    let Some((slots, owner)) = active else {
        return Some(MaintenanceSlot {
            guard: Some(guard),
            row: None,
        });
    };
    let pool = slots.pool().clone();
    let row = holder_row(id, owner, key, holder);
    match insert(&pool, &row, require_empty).await {
        Ok(true) => Some(MaintenanceSlot {
            guard: Some(guard),
            row: Some(HeldRow { pool, id, owner }),
        }),
        Ok(false) => None,
        Err(e) => {
            tracing::warn!(error = %e, holder, "taking the conversation's maintenance slot failed; treated as busy");
            None
        }
    }
}

/// One short transaction: try the admission lock, check, insert, commit. A refusal ends the transaction at once (it keeps the lock).
async fn insert(pool: &PgPool, row: &NewTurn, require_empty: bool) -> Result<bool, sqlx::Error> {
    let mut tx = pool.begin().await?;
    if !acquire_maintenance(&mut tx, row, require_empty).await? {
        tx.rollback().await?;
        return Ok(false);
    }
    tx.commit().await?;
    Ok(true)
}
