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
use kubeclaw_store::{PrincipalId, ANONYMOUS_PRINCIPAL};
use tonic::{Request, Response, Status};

use super::history;
use crate::turn::control::{Admission, Canceller, Owner, SlotGuard, SlotKey, TurnControl};
use crate::turn::TurnDeps;

/// How long a delete waits for the conversation's turn slot before answering ABORTED.
pub const DEFAULT_BUSY_WAIT: Duration = Duration::from_secs(10);
/// Pause between cancel/try_start passes.
pub const BUSY_POLL: Duration = Duration::from_millis(100);

/// Cancels everything on `key` and takes its running slot, retrying until `busy_wait` elapses (a new inbound can enqueue
/// between passes, so each pass cancels again). The guard is the existing "conversation lock" idiom (schedule fire, task
/// delivery). Each `try_start` needs a fresh turn id. `None` = the slot could not be taken in time (also what a shut-down
/// `TurnControl` yields: the process is stopping).
pub(crate) async fn acquire_slot(
    control: &Arc<TurnControl>,
    key: &SlotKey,
    by: Canceller,
    busy_wait: Duration,
    poll: Duration,
) -> Option<SlotGuard> {
    let deadline = tokio::time::Instant::now() + busy_wait;
    loop {
        control.cancel_key(key, by.clone());
        let admission = Admission {
            turn_id: format!("delete-{}", uuid::Uuid::new_v4()),
            owner: Owner::new(PrincipalId(ANONYMOUS_PRINCIPAL), ""),
            idempotency_key: None,
        };
        if let Some(guard) = control.try_start(key.clone(), admission) {
            return Some(guard);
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
    let Some(_slot) = acquire_slot(
        &deps.turn_control,
        &key,
        Canceller::Channel(instance.to_string()),
        busy_wait,
        BUSY_POLL,
    ).await
    else {
        tracing::warn!(instance_id = ?instance, "DeleteConversation: the conversation's turn slot was not released in time");
        return Err(Status::aborted("conversation busy, retry"));
    };
    match kubeclaw_store::conversation::erase(&deps.pool, &instance, &req.conversation_ref).await {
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
    }
    // `_slot` drops here, after the commit: a message that queued meanwhile now runs and creates a fresh conversation.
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

    #[tokio::test]
    async fn an_idle_key_is_acquired_at_once() {
        let c = Arc::new(TurnControl::default());
        let g = acquire_slot(&c, &key(), Canceller::Channel("chan".into()), Duration::from_secs(1), POLL).await;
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
        let g = acquire_slot(&c, &key(), Canceller::Channel("chan".into()), Duration::from_secs(2), POLL).await;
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
        let g = acquire_slot(&c, &key(), Canceller::Channel("chan".into()), Duration::from_millis(150), POLL).await;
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
        let g = acquire_slot(&c, &key(), Canceller::Channel("chan".into()), Duration::from_secs(2), POLL).await;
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
            let g = acquire_slot(&c, &key(), by.clone(), Duration::from_secs(2), POLL).await;
            assert!(g.is_some());
            match seen.await.unwrap() {
                EndDecision::Cancelled(got) => assert_eq!(got, by),
                other => panic!("expected Cancelled({by:?}), got {other:?}"),
            }
        }
    }
}
