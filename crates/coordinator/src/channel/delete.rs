//! The `DeleteConversation` rpc: an adapter erases one of ITS OWN conversations (issue #50;
//! docs/specs/2026-10-14-v2-conversation-deletion.md).
//!
//! Authenticated exactly like `History` (channel credential + instance header). Scope is `(instance, conversation_ref)`; a
//! conversation of another instance answers NOT_FOUND exactly like a missing one. Running and queued turns of the
//! conversation are cancelled and the erase runs while THIS request holds the conversation's turn slot, so no turn can
//! write into, or recreate, the conversation mid-erase.

// `tonic::Status` is large, same allow as the rest of this module's rpc surface.
#![allow(clippy::result_large_err)]

use std::sync::Arc;
use std::time::Duration;

use kubeclaw_proto::channel::{DeleteConversationRequest, DeleteConversationResponse};
use tonic::{Request, Response, Status};

use super::history;
use crate::turn::control::{Canceller, SlotKey, TurnControl};
use crate::turn::maintenance::{self, MaintenanceSlot};
use crate::turn::TurnDeps;

/// How long a delete waits for the conversation's turn slot before answering ABORTED.
pub const DEFAULT_BUSY_WAIT: Duration = Duration::from_secs(10);
/// Pause between cancel/try_start passes.
pub const BUSY_POLL: Duration = Duration::from_millis(100);

/// How long the row flags of one `acquire_slot` pass may take (the local cancel stands whatever they do).
const FLAG_BOUND: Duration = Duration::from_secs(2);

/// Flags every unfinished turn of `key`, on every replica, as cancel-requested by `by` (HA-D10), in one transaction bounded at
/// [`FLAG_BOUND`]. Single mode writes the flags too (one code path). A failed or timed-out write is logged: the local cancel stands.
async fn flag_conversation(pool: &sqlx::PgPool, key: &SlotKey, by: &Canceller) {
    let scope = kubeclaw_store::turn_slot::CancelScope::Conversation {
        instance: &key.channel_instance,
        conversation_ref: &key.conversation_ref,
    };
    let by = by.principal().map(|p| p.0);
    let flagged = async {
        let mut tx = pool.begin().await?;
        kubeclaw_store::turn_slot::request_cancel_scope(&mut tx, scope, by).await?;
        tx.commit().await
    };
    match tokio::time::timeout(FLAG_BOUND, flagged).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => tracing::warn!(error = %e, instance_id = %key.channel_instance, "flagging the conversation's turns failed; the local cancel stands"),
        Err(_) => tracing::warn!(instance_id = %key.channel_instance, "flagging the conversation's turns timed out; the local cancel stands"),
    }
}

/// Cancels everything on `key` and takes its slot for `holder`, retrying until `busy_wait` elapses (a new inbound can enqueue between
/// passes, so each pass cancels again). Every pass cancels the local turns and flags the rows of every replica (the pool of the
/// control's slot waiter, or `pool`); in active mode the slot is then a maintenance row that needs the key empty, so a flagged queued
/// row is ended by its waiter, and its End sent, before the erase deletes it. The guard is the existing "conversation lock" idiom.
/// `None` = the slot could not be taken in time (also what a shut-down `TurnControl` yields: the process is stopping).
pub async fn acquire_slot(
    control: &Arc<TurnControl>,
    pool: &sqlx::PgPool,
    key: &SlotKey,
    by: Canceller,
    holder: &'static str,
    busy_wait: Duration,
    poll: Duration,
) -> Option<MaintenanceSlot> {
    let flag = || flag_conversation(pool, key, &by);
    acquire_with(control, key, &by, holder, busy_wait, poll, flag).await
}

/// [`acquire_slot`] with the row flagging as a parameter (the unit tests have no database).
async fn acquire_with<F, Fut>(
    control: &Arc<TurnControl>,
    key: &SlotKey,
    by: &Canceller,
    holder: &'static str,
    busy_wait: Duration,
    poll: Duration,
    flag: F,
) -> Option<MaintenanceSlot>
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let deadline = tokio::time::Instant::now() + busy_wait;
    loop {
        control.cancel_key(key, by.clone());
        flag().await;
        if let Some(slot) = maintenance::acquire(control, key, holder, true).await {
            return Some(slot);
        }
        if tokio::time::Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(poll).await;
    }
}

pub async fn delete_conversation(
    deps: &TurnDeps,
    busy_wait: Duration,
    request: Request<DeleteConversationRequest>,
) -> Result<Response<DeleteConversationResponse>, Status> {
    let instance = history::authenticate(&deps.pool, &request, "DeleteConversation").await?;
    let req = request.into_inner();
    if req.conversation_ref.is_empty() {
        return Err(Status::invalid_argument("conversation_ref is required"));
    }
    let key = SlotKey::new(&instance, &req.conversation_ref);
    let Some(slot) = acquire_slot(
        &deps.turn_control,
        &deps.pool,
        &key,
        Canceller::Channel(instance.to_string()),
        "delete",
        busy_wait,
        BUSY_POLL,
    ).await
    else {
        tracing::warn!(instance_id = ?instance, "DeleteConversation: the conversation's turn slot was not released in time");
        return Err(Status::aborted("conversation busy, retry"));
    };
    let erased = kubeclaw_store::conversation::erase(&deps.pool, &instance, &req.conversation_ref).await;
    let reply = match erased {
        Ok(Some(c)) => {
            crate::turn::approval_row::announce_erased_approvals(&deps.pool, &deps.turn_control, &c.cancelled_approvals).await;
            crate::turn::warm::delete_pods(deps.jobs.as_ref(), &c.warm_pods).await;
            crate::turn::volume::delete_pvcs(deps.jobs.as_ref(), &c.volumes_pending).await;
            // The erased conversation's roster members lose their activity access now, not at the next keepalive.
            deps.turn_control.activity().notify_roster_changed(c.conversation_id);
            tracing::info!(
                instance_id = ?instance, conversation_id = %c.conversation_id, messages = c.messages,
                attachments = c.attachments, blobs = c.blobs, tasks_scrubbed = c.tasks_scrubbed,
                schedules_cancelled = c.schedules_cancelled, task_groups_removed = c.task_groups_removed,
                conversation_members_removed = c.conversation_members_removed,
                rationale_scrubbed = c.rationale_scrubbed,
                "conversation erased"
            );
            Ok(Response::new(DeleteConversationResponse {}))
        }
        Ok(None) => Err(Status::not_found("no such conversation")),
        Err(e) => {
            tracing::error!(error = %e, instance_id = ?instance, "DeleteConversation failed; nothing was erased");
            Err(Status::internal("conversation deletion failed"))
        }
    };
    // The slot is released after the commit: a message that queued meanwhile now runs and creates a fresh conversation.
    slot.finish().await;
    reply
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::turn::control::{Admission, Denied, Entered, Owner};
    use kubeclaw_store::PrincipalId;

    fn key() -> SlotKey {
        SlotKey::new("chan", "conv")
    }
    fn adm(id: &str) -> Admission {
        Admission {
            turn_id: id.to_string(),
            owner: Owner::new(PrincipalId(uuid::Uuid::from_u128(1)), ""),
            idempotency_key: None,
        }
    }
    const POLL: Duration = Duration::from_millis(10);
    async fn noflag() {}

    #[tokio::test]
    async fn an_idle_key_is_acquired_at_once() {
        let c = Arc::new(TurnControl::default());
        let g = acquire_with(&c, &key(), &Canceller::Channel("chan".into()), "delete", Duration::from_secs(1), POLL, noflag).await;
        assert!(g.is_some());
        // While held, nobody else can start on the key.
        assert!(c.try_start(key(), adm("other")).is_none());
    }

    #[tokio::test]
    async fn a_running_turn_is_cancelled_and_the_slot_is_taken_when_its_guard_drops() {
        let c = Arc::new(TurnControl::default());
        let Entered::Running(g1) = c.enter(key(), adm("t1")) else {
            panic!()
        };
        let token = c.running_token("t1").unwrap();
        // Stand-in for run_turn: ends (drops the guard) shortly after it observes the cancel.
        tokio::spawn(async move {
            token.cancelled().await;
            tokio::time::sleep(Duration::from_millis(50)).await;
            drop(g1);
        });
        let g = acquire_with(&c, &key(), &Canceller::Channel("chan".into()), "delete", Duration::from_secs(2), POLL, noflag).await;
        assert!(
            g.is_some(),
            "slot acquired after the cancelled turn released it"
        );
    }

    #[tokio::test]
    async fn a_slot_that_never_frees_times_out_with_none() {
        let c = Arc::new(TurnControl::default());
        let Entered::Running(_g1) = c.enter(key(), adm("t1")) else {
            panic!()
        };
        let started = std::time::Instant::now();
        let g = acquire_with(&c, &key(), &Canceller::Channel("chan".into()), "delete", Duration::from_millis(150), POLL, noflag).await;
        assert!(g.is_none());
        assert!(started.elapsed() >= Duration::from_millis(150));
    }

    // Paused virtual time: the 80ms gap vs the 10ms poll is exact, not subject to host load.
    #[tokio::test(start_paused = true)]
    async fn a_message_that_queues_between_passes_is_cancelled_by_a_later_pass() {
        let c = Arc::new(TurnControl::default());
        let Entered::Running(g1) = c.enter(key(), adm("t1")) else { panic!() };
        let token = c.running_token("t1").unwrap();
        let c2 = c.clone();
        let queued = tokio::spawn(async move {
            token.cancelled().await;
            // A new inbound slips into the queue AFTER the first cancel_key pass, while t1 still holds the slot.
            let Entered::Queued(w) = c2.enter(key(), adm("t2")) else { panic!("expected to queue") };
            tokio::time::sleep(Duration::from_millis(80)).await;
            drop(g1);
            w
        });
        let g = acquire_with(&c, &key(), &Canceller::Channel("chan".into()), "delete", Duration::from_secs(2), POLL, noflag).await;
        assert!(g.is_some());
        // Only a repeated cancel_key pass cancels t2; otherwise releasing t1 would have granted t2 the slot.
        let w = queued.await.unwrap();
        assert!(matches!(w.wait().await, Err(Denied::Cancelled(Canceller::Channel(i))) if i == "chan"));
    }
    /// The canceller handed to `acquire_slot` is the one recorded on the cancelled turn (audit text differs per caller).
    #[tokio::test]
    async fn the_given_canceller_is_recorded_on_the_cancelled_turn() {
        use crate::turn::control::EndDecision;
        for by in [
            Canceller::Admin(PrincipalId(uuid::Uuid::from_u128(7))),
            Canceller::Channel("chan".into()),
        ] {
            let c = Arc::new(TurnControl::default());
            let Entered::Running(g1) = c.enter(key(), adm("t1")) else { panic!() };
            let token = c.running_token("t1").unwrap();
            let c2 = c.clone();
            let seen = tokio::spawn(async move {
                token.cancelled().await;
                let d = c2.begin_end("t1");
                drop(g1);
                d
            });
            let g = acquire_with(&c, &key(), &by, "delete", Duration::from_secs(2), POLL, noflag).await;
            assert!(g.is_some());
            match seen.await.unwrap() {
                EndDecision::Cancelled(got) => assert_eq!(got, by),
                other => panic!("expected Cancelled({by:?}), got {other:?}"),
            }
        }
    }
}
