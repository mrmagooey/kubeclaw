//! The owner's side of a durable admin cancel (HA R6, HA-D10). Any replica's admin cancel flags the `turn` row
//! ([`kubeclaw_store::turn::request_cancel`]) and notifies `kc_cancel`; the replica that owns the row finds its own flagged turns and
//! cancels them in its [`TurnControl`]. A notify only makes the pass early: the poll finds the flag when the notify was lost, and the
//! pass never writes. A flagged row with no live turn here (one whose owner died) is left for the resume gate (R7); a flagged `queued`
//! row is left to its waiter in active mode ([`super::db_slots::DbSlots::wait`] ends it).

use std::sync::Arc;
use std::time::Duration;

use kubeclaw_broker::shutdown::Shutdown;
use kubeclaw_store::turn::TurnState;
use kubeclaw_store::PrincipalId;
use sqlx::PgPool;
use uuid::Uuid;

use super::control::{TurnCancel, TurnControl};
use super::db_slots::canceller_of;
use crate::signal_bus::{CancelTopic, SignalBus, Subscription};
use crate::supervise::{FailureEpisode, PassResult, Transition};

/// Rows read per page of a pass.
const BATCH: i64 = 64;

/// One pass: cancels each of this replica's flagged unfinished turns that is live in `turns`, paging by `(cancel_requested_at, id)` until
/// a short page so stale flagged rows (queued, or owned by a dead run) cannot hide a newer live one. Returns how many it newly cancelled.
pub async fn pass(pool: &PgPool, instance: Uuid, turns: &TurnControl) -> anyhow::Result<usize> {
    let mut cancelled = 0;
    let mut after = None;
    loop {
        let rows =
            kubeclaw_store::turn::list_cancel_requested(pool, instance, after, BATCH).await?;
        for row in &rows {
            // Active mode: a queued row waits in its admitter's slot waiter, which ends it `cancelled` itself. (Single mode queues in
            // memory, where this pass is the only cross-replica cancel path of the flag.)
            if row.state == TurnState::Queued && turns.db_slots().is_some() {
                continue;
            }
            // The turn's own principal (an owner's `/stop` on another replica) is audited as the owner, anyone else as an admin, and a
            // flag with no requester (a conversation delete or an erase) as its channel instance.
            let by = canceller_of(
                row.cancel_requested_by,
                PrincipalId(row.principal_id),
                &row.channel_instance_id,
            );
            match turns.cancel_turn(&row.id.to_string(), by) {
                TurnCancel::Running | TurnCancel::Queued => cancelled += 1,
                // Already cancelling, or not live here (queued and not in memory, or already ending): nothing to do.
                TurnCancel::AlreadyCancelling | TurnCancel::NotFound => {}
            }
        }
        match rows.last() {
            Some(last) if rows.len() as i64 == BATCH => {
                after = Some((last.cancel_requested_at, last.id))
            }
            _ => return Ok(cancelled),
        }
    }
}

/// Starts the supervised `turn_cancel_poll` loop: a pass now, then one per `kc_cancel` signal, bus (re)connect or `poll`, until
/// `shutdown`. The subscription is made before the first pass, so a notify between the two is not lost.
pub fn spawn(
    pool: PgPool,
    instance: Uuid,
    turns: Arc<TurnControl>,
    bus: &Arc<SignalBus>,
    poll: Duration,
    shutdown: Shutdown,
) {
    let mut sub = bus.subscribe::<CancelTopic>();
    crate::supervise::spawn_loop("turn_cancel_poll", move |handle| async move {
        let mut stop = Box::pin(shutdown.wait());
        let mut episode = FailureEpisode::default();
        loop {
            let result = pass(&pool, instance, &turns).await;
            report(&handle, &mut episode, result);
            if !rest(&mut sub, poll, &mut stop).await {
                handle.finish();
                break;
            }
        }
    });
}

/// Records a pass and logs an outage once (ERROR at the start, WARN while it lasts).
fn report(
    handle: &crate::supervise::LoopHandle,
    episode: &mut FailureEpisode,
    result: anyhow::Result<usize>,
) {
    match result {
        Ok(n) => {
            if n > 0 {
                tracing::info!(cancelled = n, "cancelled turns flagged by an admin cancel");
            }
            if episode.observe(false) == Transition::Recovered {
                tracing::info!("turn cancel poll recovered");
            }
            handle.pass(PassResult::Ok);
        }
        Err(e) => {
            handle.pass(PassResult::Failed);
            if episode.observe(true) == Transition::Failed {
                tracing::error!(error = %e, "turn cancel poll failed; admin cancels of this replica's turns wait for it to recover");
            } else {
                tracing::warn!(error = %e, "turn cancel poll still failing");
            }
        }
    }
}

/// Waits for the next pass; `false` once `stop` resolves.
async fn rest(
    sub: &mut Subscription<CancelTopic>,
    poll: Duration,
    stop: &mut std::pin::Pin<Box<impl std::future::Future<Output = ()>>>,
) -> bool {
    tokio::select! {
        _ = stop => false,
        _ = sub.wait(poll) => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::turn::control::{Admission, Canceller, Entered, Owner, SlotGuard, SlotKey};
    use kubeclaw_store::turn::{
        admit_inbound_turn, end_if_owned, request_cancel, EndReason, NewTurn, TurnKind,
    };
    use kubeclaw_test_support::fixtures::{insert_channel, insert_user};

    const OWN: Uuid = Uuid::from_u128(11);
    const OTHER: Uuid = Uuid::from_u128(12);

    struct World {
        pool: PgPool,
        _g: kubeclaw_test_support::Guard,
        user: Uuid,
        admin: Uuid,
        turns: Arc<TurnControl>,
    }

    async fn world() -> World {
        let (pool, g) = kubeclaw_test_support::fresh_db().await;
        insert_channel(&pool, "c1", "none").await;
        let user = insert_user(&pool, "alice", None, "active").await;
        let admin = insert_user(&pool, "root", None, "active").await;
        World {
            pool,
            _g: g,
            user,
            admin,
            turns: Arc::new(TurnControl::default()),
        }
    }

    /// A running turn row owned by `owner`; when `live`, also held in `w.turns`.
    async fn running(w: &World, key: &str, owner: Uuid, live: bool) -> (Uuid, Option<SlotGuard>) {
        let t = NewTurn {
            id: Uuid::new_v4(),
            kind: TurnKind::Inbound,
            channel_instance_id: "c1".into(),
            conversation_ref: key.into(),
            principal_id: w.user,
            conversation_id: None,
            source_ref: None,
            payload: None,
            owner,
            lease: Duration::from_secs(60),
            resume: None,
            admitted_by: None,
            owner_subject: None,
        };
        let mut tx = w.pool.begin().await.unwrap();
        admit_inbound_turn(&mut tx, "c1", Some(key), &t, true)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        let guard = live.then(|| {
            let adm = Admission {
                turn_id: t.id.to_string(),
                owner: Owner::new(PrincipalId(w.user), ""),
                idempotency_key: None,
            };
            match w.turns.enter(SlotKey::new("c1", key), adm) {
                Entered::Running(g) => g,
                _ => panic!("expected an idle key"),
            }
        });
        (t.id, guard)
    }

    fn cancelled(w: &World, id: Uuid) -> bool {
        w.turns
            .running_token(&id.to_string())
            .is_some_and(|t| t.is_cancelled())
    }

    #[tokio::test]
    async fn a_pass_cancels_each_flagged_own_turn_once() {
        let w = world().await;
        let (flagged, _g1) = running(&w, "k1", OWN, true).await;
        let (plain, _g2) = running(&w, "k2", OWN, true).await;
        request_cancel(&w.pool, flagged, w.admin).await.unwrap();
        assert_eq!(pass(&w.pool, OWN, &w.turns).await.unwrap(), 1);
        assert!(cancelled(&w, flagged));
        assert!(!cancelled(&w, plain));
        assert_eq!(
            pass(&w.pool, OWN, &w.turns).await.unwrap(),
            0,
            "already cancelling"
        );
    }

    #[tokio::test]
    async fn a_pass_ignores_flagged_turns_of_other_owners_and_ended_rows() {
        let w = world().await;
        let (foreign, _g1) = running(&w, "k1", OTHER, true).await;
        let (ended, _g2) = running(&w, "k2", OWN, true).await;
        request_cancel(&w.pool, foreign, w.admin).await.unwrap();
        request_cancel(&w.pool, ended, w.admin).await.unwrap();
        end_if_owned(&w.pool, ended, OWN, EndReason::Completed)
            .await
            .unwrap();
        assert_eq!(pass(&w.pool, OWN, &w.turns).await.unwrap(), 0);
        assert!(!cancelled(&w, foreign));
        assert!(!cancelled(&w, ended));
    }

    #[tokio::test]
    async fn stale_flagged_rows_cannot_starve_a_newer_live_one() {
        let w = world().await;
        let mut guards = Vec::new();
        for n in 0..70 {
            let (id, g) = running(&w, &format!("stale{n}"), OWN, false).await;
            guards.push(g);
            request_cancel(&w.pool, id, w.admin).await.unwrap();
        }
        let (live, _g) = running(&w, "live", OWN, true).await;
        request_cancel(&w.pool, live, w.admin).await.unwrap();
        assert_eq!(pass(&w.pool, OWN, &w.turns).await.unwrap(), 1);
        assert!(cancelled(&w, live));
    }

    #[tokio::test]
    async fn a_flagged_row_with_no_live_turn_is_left_alone() {
        let w = world().await;
        let (id, _) = running(&w, "k1", OWN, false).await;
        request_cancel(&w.pool, id, w.admin).await.unwrap();
        assert_eq!(pass(&w.pool, OWN, &w.turns).await.unwrap(), 0);
        let row = kubeclaw_store::turn::get(&w.pool, id)
            .await
            .unwrap()
            .unwrap();
        assert!(
            row.cancel_requested_at.is_some(),
            "the flag stays for the resume gate"
        );
        assert_eq!(row.state, kubeclaw_store::turn::TurnState::Running);
    }

    #[tokio::test]
    async fn a_flagged_queued_row_is_left_to_its_waiter() {
        let mut w = world().await;
        // Active mode: queued rows wait in their rows (this test also parks one in memory, which the pass must not touch).
        let bus = crate::signal_bus::SignalBus::new();
        w.turns = Arc::new(TurnControl::default().with_db_slots(
            crate::turn::db_slots::DbSlots::unstarted(
                w.pool.clone(),
                &bus,
                Duration::from_secs(3600),
            ),
            Uuid::new_v4(),
        ));
        let (_running, _g) = running(&w, "k1", OWN, true).await;
        // A second message of the key: its row is `queued` and its turn waits in the control's queue.
        let id = Uuid::new_v4();
        let t = NewTurn {
            id,
            kind: TurnKind::Inbound,
            channel_instance_id: "c1".into(),
            conversation_ref: "k1".into(),
            principal_id: w.user,
            conversation_id: None,
            source_ref: None,
            payload: None,
            owner: OWN,
            lease: Duration::from_secs(60),
            resume: None,
            admitted_by: None,
            owner_subject: None,
        };
        let mut tx = w.pool.begin().await.unwrap();
        admit_inbound_turn(&mut tx, "c1", Some("q1"), &t, false)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        let adm = Admission {
            turn_id: id.to_string(),
            owner: Owner::new(PrincipalId(w.user), ""),
            idempotency_key: None,
        };
        let waiter = match w.turns.enter(SlotKey::new("c1", "k1"), adm) {
            Entered::Queued(waiter) => waiter,
            _ => panic!("expected a busy key"),
        };
        request_cancel(&w.pool, id, w.admin).await.unwrap();
        assert_eq!(pass(&w.pool, OWN, &w.turns).await.unwrap(), 0);
        assert_eq!(
            w.turns.counts().queued,
            1,
            "the queued turn was not cancelled"
        );
        drop(waiter);
    }

    #[tokio::test]
    async fn a_null_requester_cancels_as_its_channel_instance_not_as_the_owner() {
        let w = world().await;
        let (id, _g) = running(&w, "k1", OWN, true).await;
        sqlx::query("UPDATE turn SET cancel_requested_at = now() WHERE id = $1")
            .bind(id)
            .execute(&w.pool)
            .await
            .unwrap();
        assert_eq!(pass(&w.pool, OWN, &w.turns).await.unwrap(), 1);
        assert!(cancelled(&w, id));
        match w.turns.begin_end(&id.to_string()) {
            crate::turn::control::EndDecision::Cancelled(by) => {
                assert_eq!(by, Canceller::Channel("c1".to_string()))
            }
            other => panic!("expected a cancelled end, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn the_owners_own_flag_is_audited_as_the_owner_and_another_requesters_as_an_admin() {
        let w = world().await;
        let (own, _g1) = running(&w, "k1", OWN, true).await;
        let (other, _g2) = running(&w, "k2", OWN, true).await;
        request_cancel(&w.pool, own, w.user).await.unwrap();
        request_cancel(&w.pool, other, w.admin).await.unwrap();
        assert_eq!(pass(&w.pool, OWN, &w.turns).await.unwrap(), 2);
        let decided = |id: Uuid| match w.turns.begin_end(&id.to_string()) {
            crate::turn::control::EndDecision::Cancelled(by) => by,
            other => panic!("expected a cancelled end, got {other:?}"),
        };
        assert_eq!(decided(own), Canceller::Principal(PrincipalId(w.user)));
        assert_eq!(decided(other), Canceller::Admin(PrincipalId(w.admin)));
    }
}
