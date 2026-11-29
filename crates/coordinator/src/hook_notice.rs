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
use kubeclaw_store::hook_notice::{self as store, DueNotice};
use kubeclaw_store::PrincipalId;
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
    Ok(sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM channel_instance WHERE id = $1)").bind(id).fetch_one(pool).await?)
}

/// One sweep; returns how many notices were sent. Prunes first (by the database clock), then serves only instances with a live
/// session so an offline adapter's backlog cannot crowd a healthy one out of the batch.
pub async fn run_hook_notice_pass(pool: &PgPool, outbound: &dyn OutboundSink) -> anyhow::Result<usize> {
    store::prune(pool).await?;
    let live: Vec<String> = store::pending_instances(pool).await?.into_iter().filter(|i| outbound.has_session(i)).collect();
    if live.is_empty() {
        return Ok(0);
    }
    let mut sent = 0;
    for due in store::due_live(pool, &live, BATCH).await? {
        let id = due.id;
        match deliver_one(pool, outbound, due).await {
            Ok(true) => sent += 1,
            Ok(false) => {}
            Err(e) => tracing::warn!(notice = %id, error = ?e, "processing a hook notice failed; it stays queued"),
        }
    }
    Ok(sent)
}

/// `Ok(true)` = sent and marked; `Ok(false)` = dropped, skipped or left for a later pass.
async fn deliver_one(pool: &PgPool, outbound: &dyn OutboundSink, due: DueNotice) -> anyhow::Result<bool> {
    let mut tx = pool.begin().await?;
    // the pool queries below run while `tx` holds a connection: this needs a second pool connection
    let Some(n) = store::claim(&mut *tx, due.id).await? else {
        return Ok(false); // another replica holds it, or it was sent meanwhile
    };
    // Access was lost or the conversation is gone: the channel learns nothing.
    let gone = !channel_exists(pool, &n.channel_instance).await?
        || kubeclaw_store::conversation::load_conversation(pool, &n.channel_instance, &n.conversation_ref).await?.is_none()
        || !kubeclaw_store::task::principal_is_active(pool, PrincipalId(n.principal)).await?;
    if gone {
        store::delete(&mut *tx, n.id).await?;
        tx.commit().await?;
        return Ok(false);
    }
    if !outbound.has_session(&n.channel_instance) {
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
pub fn spawn_hook_notice_worker(pool: PgPool, outbound: Arc<dyn OutboundSink>, every: Duration) -> tokio::task::JoinHandle<()> {
    crate::supervise::spawn_loop("hook_notice", move |handle| async move {
        let mut tick = tokio::time::interval(every);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            match AssertUnwindSafe(run_hook_notice_pass(&pool, outbound.as_ref())).catch_unwind().await {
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
