//! Delivery of parked-approval notices (docs/specs/2026-11-25-v2-parked-approval-notices.md A1, A9): the `approval_notice` outbox, sent as a
//! plain `ORIGIN_UNSOLICITED` Start + End to the conversation of the parked run. Modelled exactly on `hook_notice`: no model call, no quota,
//! nothing is sent while the origin adapter has no live session, delivery is AT LEAST ONCE (a crash between `send_end` and the commit repeats
//! the prompt, with the same code). One notice is claimed per transaction (the store locks the request row first, then the notice), the send
//! is bounded by [`SEND_BOUND`] (a timeout rolls back and the row stays queued, so a resolver waiting on the request lock is delayed at most
//! that long), and the delivery commit deletes the notice and marks the request announced. Nothing a notice says is ever logged.
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt;
use kubeclaw_store::approval_notice as store;
use sqlx::PgPool;

use crate::channel::registry::RouteOutcome;
use crate::turn::approval::{ApprovalEvent, ApprovalRegistry, ApprovalView};
use crate::turn::{OutboundRich, OutboundSink};

/// The worker's tick.
pub const TICK: Duration = Duration::from_secs(10);
/// The bound on one notice's `bind_turn` + `send_start` + `send_end` while the locks are held (A1).
pub const SEND_BOUND: Duration = Duration::from_secs(5);
/// Notices served per instance per pass.
pub const BATCH: usize = 50;

enum Step {
    /// Sent and committed.
    Sent,
    /// Dropped (its channel instance or conversation is gone) and committed.
    Dropped,
    /// Left queued (offline, timeout, failure, refusal, or nothing claimable): stop serving this instance for this pass.
    Stop,
}

/// One sweep; returns how many notices were sent. Prunes first, then serves only instances with a live session so an offline adapter's
/// backlog cannot crowd a healthy one out.
pub async fn run_parked_notice_pass(pool: &PgPool, outbound: &dyn OutboundSink, approvals: Option<&ApprovalRegistry>) -> anyhow::Result<usize> {
    store::prune(pool).await?;
    let live: Vec<String> = store::pending_instances(pool).await?.into_iter().filter(|i| outbound.has_session(i)).collect();
    let mut sent = 0;
    for instance in live {
        for _ in 0..BATCH {
            match deliver_one(pool, outbound, approvals, &instance).await {
                Ok(Step::Sent) => sent += 1,
                Ok(Step::Dropped) => {}
                Ok(Step::Stop) => break,
                Err(e) => {
                    tracing::warn!(instance = %instance, error = ?e, "processing a parked approval notice failed; it stays queued");
                    break;
                }
            }
        }
    }
    Ok(sent)
}

async fn deliver_one(pool: &PgPool, outbound: &dyn OutboundSink, approvals: Option<&ApprovalRegistry>, instance: &str) -> anyhow::Result<Step> {
    // Everything below runs on `tx`: no second pool connection is needed while the request lock is held.
    let mut tx = pool.begin().await?;
    let Some(n) = store::claim_next(&mut tx, &[instance.to_string()]).await? else {
        return Ok(Step::Stop);
    };
    // Access was lost or the conversation is gone (A9): the channel learns nothing.
    let (channel, conversation): (bool, bool) = sqlx::query_as(
        "SELECT EXISTS(SELECT 1 FROM channel_instance WHERE id = $1), \
                EXISTS(SELECT 1 FROM conversation WHERE channel_instance_id = $1 AND conversation_ref = $2)",
    )
    .bind(&n.channel_instance)
    .bind(&n.conversation_ref)
    .fetch_one(&mut *tx)
    .await?;
    if !channel || !conversation {
        store::delete(&mut tx, n.id).await?;
        tx.commit().await?;
        return Ok(Step::Dropped);
    }
    if !outbound.has_session(&n.channel_instance) {
        return Ok(Step::Stop); // went offline since the selection; the transaction rolls back and the row waits
    }
    let turn_id = uuid::Uuid::new_v4().to_string();
    let text = &n.text;
    let send = async {
        outbound.bind_turn(&turn_id, &n.channel_instance);
        outbound.send_start(&turn_id, &n.conversation_ref).await?;
        outbound.send_end(&turn_id, text, None, OutboundRich::default()).await
    };
    let sent = tokio::time::timeout(SEND_BOUND, send).await;
    match sent {
        Ok(Ok(RouteOutcome::Delivered | RouteOutcome::Buffered | RouteOutcome::Deduped)) => {
            store::commit_delivered(tx, &n).await?;
            // Live UI cards learn `announced: true`: the UI upserts by id on `approval.created`, so the full view is re-sent (best effort).
            if let (Some(approvals), store::Kind::Created) = (approvals, n.kind) {
                match kubeclaw_store::approval_request::get(pool, n.approval_id).await {
                    Ok(Some(row)) => approvals.emit(ApprovalEvent::Created(ApprovalView::from(&row))),
                    Ok(None) => {}
                    Err(e) => tracing::warn!(error = ?e, "reading an announced request to refresh the approval stream failed; the UI sees it on the next read"),
                }
            }
            Ok(Step::Sent)
        }
        Ok(Ok(other)) => {
            tracing::warn!(notice = %n.id, instance = %n.channel_instance, outcome = ?other, "a parked approval notice was not accepted by the router; it stays queued");
            outbound.release_turn(&turn_id);
            Ok(Step::Stop)
        }
        Ok(Err(e)) => {
            tracing::warn!(notice = %n.id, instance = %n.channel_instance, error = ?e, "sending a parked approval notice failed; it stays queued");
            outbound.release_turn(&turn_id);
            Ok(Step::Stop)
        }
        Err(_) => {
            tracing::warn!(notice = %n.id, instance = %n.channel_instance, "sending a parked approval notice timed out; it stays queued");
            outbound.release_turn(&turn_id);
            Ok(Step::Stop)
        }
    }
}

/// The first pass runs at once, then one every `every`; a panic inside a pass is logged and the loop continues.
pub fn spawn_parked_notice_worker(pool: PgPool, outbound: Arc<dyn OutboundSink>, approvals: Arc<crate::turn::control::TurnControl>, every: Duration) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(every);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            match AssertUnwindSafe(run_parked_notice_pass(&pool, outbound.as_ref(), Some(approvals.approvals()))).catch_unwind().await {
                Ok(Ok(_)) => {}
                Ok(Err(e)) => tracing::error!(error = ?e, "parked approval notice pass failed"),
                Err(panic) => tracing::error!(panic = %crate::panic_message(&*panic), "parked approval notice pass panicked; continuing"),
            }
        }
    })
}
