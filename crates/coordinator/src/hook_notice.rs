//! Delivery of hook notices (docs/specs/2026-10-30-v2-hook-notices.md 4.6): capability text queued in `hook_notice` by a hook's
//! `_meta["kubeclaw/notice"]`, sent as a plain `ORIGIN_UNSOLICITED` Start + End to the conversation the hook ran for. Modelled on
//! `secrets::notice::run_notice_pass`: no LLM call, no quota; nothing is sent while the origin adapter has no live session; delivery is
//! AT LEAST ONCE (a crash between `send_end` and the `sent_at` commit can repeat one notice); rows are never deleted on send (the rate
//! limit counts them) and are pruned 24 hours after `created_at`. Each row is claimed in its own transaction with `FOR UPDATE SKIP
//! LOCKED`, so replicas never double-send and a crash repeats at most one notice.
use crate::supervise::PassResult;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt;
use kubeclaw_policy::{Decision, PolicyEngine, Verb};
use kubeclaw_store::hook_notice::{self as store, DueNotice};
use kubeclaw_store::{ChannelInstanceId, PrincipalId};
use sqlx::PgPool;

use crate::channel::registry::RouteOutcome;
use crate::turn::{OutboundRich, OutboundSink};

/// The worker's default tick; `KUBECLAW_HOOK_NOTICE_TICK_SECS` (test-only) overrides it through `spawn_hook_notice_worker`'s `every`.
pub const TICK: Duration = Duration::from_secs(10);
pub const BATCH: i64 = 50;

/// What the user sees: the capability that wrote it, a colon, the sanitised text (never markup; adapters render it as plain text).
pub fn wire_text(capability: &str, text: &str) -> String {
    format!("{capability}: {text}")
}

async fn channel_exists(pool: &PgPool, id: &str) -> anyhow::Result<bool> {
    Ok(kubeclaw_store::registry::channel_instance_exists(pool, id).await?)
}

/// The `hook` value of a row queued through the gateway by a capability the user switched notices on for.
const DIRECT_HOOK: &str = "direct";

/// Whether a `direct` row may still be sent: the user's grant names this very destination and has not expired, the user may still
/// invoke the capability at that instance, the destination and the user exist, and the capability is registered and declares
/// `uses.notices`. `Ok(false)` is a definite failure (the caller deletes the row). A database error is returned, not turned into
/// `false`: the caller then rolls back and the row waits for a later pass.
async fn direct_still_allowed(
    pool: &PgPool,
    policy: &(dyn PolicyEngine + Send + Sync),
    n: &DueNotice,
) -> anyhow::Result<bool> {
    let mut conn = pool.acquire().await?;
    if !kubeclaw_store::notice_grant::matches(&mut conn, n.principal, &n.capability, &n.channel_instance, &n.conversation_ref).await? {
        return Ok(false);
    }
    drop(conn);
    let ctx = policy.decision_context(PrincipalId(n.principal), Some(&ChannelInstanceId(n.channel_instance.clone()))).await?;
    let eval = ctx.evaluate(Verb::Invoke, &format!("capability:{}", n.capability));
    if !(eval.principal_active && matches!(eval.decision, Decision::Allow)) {
        return Ok(false);
    }
    if !channel_exists(pool, &n.channel_instance).await?
        || kubeclaw_store::conversation::load_conversation(pool, &n.channel_instance, &n.conversation_ref).await?.is_none()
    {
        return Ok(false);
    }
    if !kubeclaw_store::task::principal_is_active(pool, PrincipalId(n.principal)).await? {
        return Ok(false);
    }
    Ok(kubeclaw_store::registry::get_capability(pool, &n.capability).await?.is_some_and(|m| m.uses.notices))
}

/// One sweep; returns how many notices were sent. Prunes first (by the database clock), then serves only instances with a live
/// session so an offline adapter's backlog cannot crowd a healthy one out of the batch.
pub async fn run_hook_notice_pass(
    pool: &PgPool,
    outbound: &dyn OutboundSink,
    policy: &(dyn PolicyEngine + Send + Sync),
) -> anyhow::Result<usize> {
    store::prune(pool).await?;
    kubeclaw_store::notice_grant::prune_expired(pool).await?;
    let live = outbound.filter_session_here(store::pending_instances(pool).await?).await;
    if live.is_empty() {
        return Ok(0);
    }
    let mut sent = 0;
    for due in store::due_live(pool, &live, BATCH).await? {
        let id = due.id;
        match deliver_one(pool, outbound, policy, due).await {
            Ok(true) => sent += 1,
            Ok(false) => {}
            Err(e) => tracing::warn!(notice = %id, error = ?e, "processing a hook notice failed; it stays queued"),
        }
    }
    Ok(sent)
}

/// `Ok(true)` = sent and marked; `Ok(false)` = dropped, skipped or left for a later pass.
async fn deliver_one(
    pool: &PgPool,
    outbound: &dyn OutboundSink,
    policy: &(dyn PolicyEngine + Send + Sync),
    due: DueNotice,
) -> anyhow::Result<bool> {
    let mut tx = pool.begin().await?;
    // the pool queries below run while `tx` holds a connection: this needs a second pool connection
    let Some(n) = store::claim(&mut *tx, due.id).await? else {
        return Ok(false); // another replica holds it, or it was sent meanwhile
    };
    if n.hook == DIRECT_HOOK && !direct_still_allowed(pool, policy, &n).await? {
        store::delete(&mut *tx, n.id).await?;
        tx.commit().await?;
        return Ok(false);
    }
    // Access was lost or the conversation is gone: the channel learns nothing.
    let gone = !channel_exists(pool, &n.channel_instance).await?
        || kubeclaw_store::conversation::load_conversation(pool, &n.channel_instance, &n.conversation_ref).await?.is_none()
        || !kubeclaw_store::task::principal_is_active(pool, PrincipalId(n.principal)).await?;
    if gone {
        store::delete(&mut *tx, n.id).await?;
        tx.commit().await?;
        return Ok(false);
    }
    if !outbound.session_here(&n.channel_instance).await {
        return Ok(false); // went offline since the selection; the transaction rolls back and the row waits
    }
    let turn_id = uuid::Uuid::new_v4().to_string();
    outbound.bind_turn(&turn_id, &n.channel_instance);
    if let Err(e) = outbound.send_start(&turn_id, &n.conversation_ref).await {
        tracing::warn!(notice = %n.id, instance = %n.channel_instance, error = ?e, "sending a hook notice failed; it stays queued");
        outbound.release_turn(&turn_id); // `send_end` never ran, so nothing else releases the binding
        return Ok(false);
    }
    match outbound.send_end(&turn_id, &wire_text(&n.capability, &n.text), None, OutboundRich::default()).await {
        Ok(RouteOutcome::Delivered | RouteOutcome::Buffered | RouteOutcome::Deduped) => {
            store::mark_sent(&mut *tx, n.id).await?;
            tx.commit().await?;
            Ok(true)
        }
        Ok(other) => {
            tracing::warn!(notice = %n.id, instance = %n.channel_instance, outcome = ?other, "a hook notice was not accepted by the router; it stays queued");
            Ok(false)
        }
        Err(e) => {
            tracing::warn!(notice = %n.id, instance = %n.channel_instance, error = ?e, "sending a hook notice failed; it stays queued");
            Ok(false)
        }
    }
}

/// The first pass runs at once, then one every `every` (`TICK` unless configured); a panic inside a pass is logged and the loop
/// continues.
pub fn spawn_hook_notice_worker(
    pool: PgPool,
    outbound: Arc<dyn OutboundSink>,
    policy: Arc<dyn PolicyEngine + Send + Sync>,
    every: Duration,
) -> tokio::task::JoinHandle<()> {
    crate::supervise::spawn_loop("hook_notice", move |handle| async move {
        let mut tick = tokio::time::interval(every);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            match AssertUnwindSafe(run_hook_notice_pass(&pool, outbound.as_ref(), policy.as_ref())).catch_unwind().await {
                Ok(Ok(_)) => handle.pass(PassResult::Ok),
                Ok(Err(e)) => {
                    handle.pass(PassResult::Failed);
                    tracing::error!(error = ?e, "hook notice pass failed")
                }
                Err(panic) => {
                    handle.pass(PassResult::Panicked);
                    tracing::error!(panic = %crate::panic_message(&*panic), "hook notice pass panicked; continuing")
                }
            }
        }
    })
}
