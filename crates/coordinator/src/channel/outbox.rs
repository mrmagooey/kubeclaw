//! #155: redelivery of stored `OutboundEnd` frames to an `acks` session when it attaches or is promoted.
//!
//! The registry is synchronous and holds a mutex while it sends, so it cannot read the database. Instead it calls a hook
//! (set by `wire`) when an `acks` session becomes an instance's routing target; the hook spawns `redeliver_pending`, which
//! loads the instance's pending rows and sends them back through the registry, so the per-process `(turn_id, "end")`
//! dedupe covers the race with a live send of the same end.

use std::collections::HashSet;
use crate::supervise::PassResult;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use futures::future::BoxFuture;
use futures::FutureExt;
use kubeclaw_proto::channel::{Ack, OutboundEnd};
use kubeclaw_proto::prost::Message;
use sqlx::PgPool;

use super::outbound_route::ActiveOutbound;
use super::registry::{ConnectionRegistry, SessionId, StoredSend};

/// How many pending rows one redelivery pass loads. Rows past it wait for the resend worker.
pub const REDELIVER_BATCH: i64 = 1000;

/// Installs the attach/promote hook on `registry`. The hook holds only a weak reference, so it does not keep the
/// registry alive, and does nothing outside a tokio runtime.
pub fn wire(registry: &Arc<ConnectionRegistry>, pool: PgPool) {
    let weak = Arc::downgrade(registry);
    registry.set_on_acks_session(Arc::new(move |instance_id: &str, session: SessionId| {
        let Some(registry) = weak.upgrade() else {
            return;
        };
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let pool = pool.clone();
        let instance_id = instance_id.to_string();
        handle.spawn(async move {
            if let Err(e) = redeliver_pending(&pool, &registry, &instance_id, session).await {
                tracing::warn!(error = %e, instance_id = %instance_id, "redelivering stored channel ends failed");
            }
        });
    }));
}

/// Sends the instance's pending rows, in `id` order, to `session`, recording each send (`mark_sent`). Stops at a full
/// channel or when the session is gone; the resend worker continues later. A row already delivered by this process (a
/// live send won the race) is skipped. Returns how many rows were sent.
pub async fn redeliver_pending(
    pool: &PgPool,
    registry: &ConnectionRegistry,
    instance_id: &str,
    session: SessionId,
) -> anyhow::Result<usize> {
    let rows =
        kubeclaw_store::channel_outbound::pending_for_instance(pool, instance_id, REDELIVER_BATCH)
            .await?;
    let mut sent = 0;
    for row in rows {
        let end = match OutboundEnd::decode(row.end_frame.as_slice()) {
            Ok(end) => end,
            Err(e) => {
                tracing::warn!(error = %e, instance_id, turn_id = %row.turn_id, "stored channel end does not decode; skipping it");
                continue;
            }
        };
        match registry.redeliver_stored_end(instance_id, session, end) {
            StoredSend::Sent => {
                sent += 1;
                if let Err(e) = kubeclaw_store::channel_outbound::mark_sent(pool, row.id).await {
                    tracing::warn!(error = %e, instance_id, turn_id = %row.turn_id, "recording a stored end send failed");
                }
            }
            StoredSend::Deduped => {}
            StoredSend::Full | StoredSend::NoAcksSession | StoredSend::UnknownInstance => break,
        }
    }
    Ok(sent)
}

/// The resend worker's tick.
pub const WORKER_TICK: Duration = Duration::from_secs(15);

/// A pending row older than this is expired (its reply is no longer worth delivering).
pub const EXPIRE_AFTER: chrono::Duration = chrono::Duration::days(7);

/// `failed`/`expired` rows are deleted this long after `done_at`.
pub const PRUNE_AFTER: chrono::Duration = chrono::Duration::days(7);

/// The audit resource-prefix and reason prefix of a recorded rendering failure.
pub const FAILED_AUDIT: &str = "channel_delivery_failed";

/// An adapter-supplied failure code, kept only when it is a slug (`^[a-z0-9_]{1,64}$`); anything else is `invalid`.
pub fn sanitise_code(code: &str) -> String {
    let ok = !code.is_empty()
        && code.chars().count() <= 64
        && code
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    if ok {
        code.to_string()
    } else {
        "invalid".to_string()
    }
}

/// An adapter-supplied failure message: control and Unicode format characters (bidi, zero-width) removed, at most 512 characters (on a char boundary).
pub fn sanitise_message(message: &str) -> String {
    message
        .chars()
        .filter(|c| !c.is_control() && !crate::turn::rich::is_format_char(*c))
        .take(512)
        .collect()
}

/// Handles one `Ack` from a session of `instance_id` that declared `acks` (the caller checks that; an `Ack` from any other
/// session never reaches here and so causes no database call). Scoped to `instance_id`, never to anything in the frame.
/// Without `error` the row is deleted; with `error` it becomes `failed` and ONE audit row is written, in the same
/// transaction, carrying the instance, turn and sanitised code only (the message stays in the table). An unknown,
/// repeated or already-finished turn is a no-op without audit. `keep_tombstone` (active mode) keeps the acked row as a tombstone so a
/// second End of the turn still dedupes; single mode deletes it.
pub async fn handle_ack(
    pool: &PgPool,
    registry: &ConnectionRegistry,
    instance_id: &str,
    ack: Ack,
    keep_tombstone: bool,
) -> anyhow::Result<bool> {
    let turn_id = ack.turn_id;
    let changed = match ack.error {
        None if keep_tombstone => kubeclaw_store::channel_outbound::ack_keep(pool, instance_id, &turn_id).await?,
        None => kubeclaw_store::channel_outbound::ack(pool, instance_id, &turn_id).await?,
        Some(err) => {
            let code = sanitise_code(&err.code);
            let message = sanitise_message(&err.message);
            let mut tx = pool.begin().await?;
            let changed = kubeclaw_store::channel_outbound::fail(
                &mut *tx,
                instance_id,
                &turn_id,
                &code,
                &message,
            )
            .await?;
            if changed {
                kubeclaw_store::audit::insert_system_audit(
                    &mut *tx,
                    &format!("channel:{instance_id}"),
                    &format!("{FAILED_AUDIT} instance={instance_id} turn={turn_id} code={code}"),
                    Some("channel_delivery"),
                )
                .await?;
            }
            tx.commit().await?;
            if changed {
                crate::outbox_metrics::note_gave_up("channel_outbound", 1);
                tracing::warn!(instance_id, turn_id = %turn_id, code = %code, "adapter reported a terminal channel delivery failure");
            }
            changed
        }
    };
    if changed {
        registry.forget_stored_sends(instance_id, &turn_id);
    }
    Ok(changed)
}

/// What one resend pass did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ResendReport {
    pub resent: usize,
}

/// Resends the pending rows due at `now` to their instance's most recent live `acks` session, bypassing the per-process
/// dedupe (the adapter did not ack the earlier send). An instance with no live `acks` session, or whose channel is full,
/// is skipped for this pass.
pub async fn resend_pass(
    pool: &PgPool,
    registry: &ConnectionRegistry,
    now: DateTime<Utc>,
) -> anyhow::Result<ResendReport> {
    // Only instances with a live acks session are queried (each with its own batch), so an offline instance's rows can
    // neither fill a batch nor starve the others.
    let mut instances = registry.acks_session_instances();
    instances.sort();
    let mut skip: HashSet<String> = HashSet::new();
    let mut report = ResendReport::default();
    let mut rows = Vec::new();
    for instance in &instances {
        rows.extend(
            kubeclaw_store::channel_outbound::due_resends_for(
                pool,
                std::slice::from_ref(instance),
                now,
                REDELIVER_BATCH,
            )
            .await?,
        );
    }
    for row in rows {
        let instance = row.channel_instance_id.as_str();
        if skip.contains(instance) {
            continue;
        }
        if !registry.has_acks_session(instance) {
            skip.insert(instance.to_string());
            continue;
        }
        let end = match OutboundEnd::decode(row.end_frame.as_slice()) {
            Ok(end) => end,
            Err(e) => {
                // Fail it once rather than WARN on every tick.
                tracing::warn!(error = %e, instance_id = instance, turn_id = %row.turn_id, "stored channel end does not decode; marking it failed");
                match kubeclaw_store::channel_outbound::fail(pool, instance, &row.turn_id, "undecodable", "").await {
                    Ok(true) => crate::outbox_metrics::note_gave_up("channel_outbound", 1),
                    Ok(false) => {}
                    Err(e) => tracing::warn!(error = %e, instance_id = instance, "recording an undecodable stored end failed"),
                }
                registry.forget_stored_sends(instance, &row.turn_id);
                continue;
            }
        };
        match registry.resend_stored_end(instance, end) {
            StoredSend::Sent => {
                report.resent += 1;
                if let Err(e) = kubeclaw_store::channel_outbound::mark_sent(pool, row.id).await {
                    tracing::warn!(error = %e, instance_id = instance, turn_id = %row.turn_id, "recording a stored end resend failed");
                }
            }
            StoredSend::Deduped => {}
            StoredSend::Full | StoredSend::NoAcksSession | StoredSend::UnknownInstance => {
                skip.insert(instance.to_string());
            }
        }
    }
    Ok(report)
}

/// One worker pass: expire pending rows older than `EXPIRE_AFTER` (WARN with instance and turn; no audit), prune finished
/// rows older than `PRUNE_AFTER`, then resend what is due at `now`.
pub async fn sweep(
    pool: &PgPool,
    registry: &ConnectionRegistry,
    now: DateTime<Utc>,
) -> anyhow::Result<ResendReport> {
    expire_and_prune(pool, registry).await;
    let report = resend_pass(pool, registry, now).await?;
    Ok(report)
}

/// The active replica's worker pass: the same expiry and prune, then a resend of the Ends that were sent and not acked and are due at `now`,
/// for the instances whose current session is on this replica only (`ActiveOutbound::resend_due`). Never-sent rows are the drain's.
pub async fn sweep_active(
    pool: &PgPool,
    active: &ActiveOutbound,
    registry: &ConnectionRegistry,
    now: DateTime<Utc>,
) -> anyhow::Result<ResendReport> {
    expire_and_prune(pool, registry).await;
    Ok(ResendReport {
        resent: active.resend_due(now).await?,
    })
}

/// Expires pending rows older than `EXPIRE_AFTER` and prunes finished ones; a failure is logged and never stops the resend that follows.
async fn expire_and_prune(pool: &PgPool, registry: &ConnectionRegistry) {
    // Expire first, so an expired row is never resent. A failure here or in the prune must not starve resends: log and
    // carry on to the resend pass.
    match kubeclaw_store::channel_outbound::expire_older_than(pool, EXPIRE_AFTER).await {
        Ok(expired) => {
            // Every kind expires, but only End rows count in the `channel_outbound` series (its gauges see Ends only); a Start,
            // approval or redact frame that expired unsent counts in its own series and is logged as what it was.
            let ends = expired.iter().filter(|(_, _, kind)| kind == "end").count();
            crate::outbox_metrics::note_gave_up("channel_outbound", ends as u64);
            crate::outbox_metrics::note_gave_up("channel_frame", (expired.len() - ends) as u64);
            for (instance, turn, kind) in expired {
                if kind == "end" {
                    tracing::warn!(instance_id = %instance, turn_id = %turn, "a stored channel end expired unacknowledged");
                } else {
                    tracing::warn!(instance_id = %instance, turn_id = %turn, kind = %kind, "a stored channel frame expired unsent");
                }
                registry.forget_stored_sends(&instance, &turn);
            }
        }
        Err(e) => tracing::warn!(error = %e, "expiring old stored channel ends failed; continuing"),
    }
    if let Err(e) = kubeclaw_store::channel_outbound::prune_done_older_than(pool, PRUNE_AFTER).await
    {
        tracing::warn!(error = %e, "pruning finished stored channel ends failed; continuing");
    }
}

/// Spawns the worker: a sweep at once (startup), then one every `every`. A failed or panicking pass is logged and the loop
/// continues.
pub fn spawn_worker(
    pool: PgPool,
    registry: Arc<ConnectionRegistry>,
    every: Duration,
) -> tokio::task::JoinHandle<()> {
    spawn_sweeper(every, move |now| {
        let (pool, registry) = (pool.clone(), registry.clone());
        async move { sweep(&pool, &registry, now).await }.boxed()
    })
}

/// [`spawn_worker`] for an active replica: the same loop (`channel_outbox`) with [`sweep_active`] as its pass.
pub fn spawn_active_worker(
    pool: PgPool,
    active: Arc<ActiveOutbound>,
    registry: Arc<ConnectionRegistry>,
    every: Duration,
) -> tokio::task::JoinHandle<()> {
    spawn_sweeper(every, move |now| {
        let (pool, active, registry) = (pool.clone(), active.clone(), registry.clone());
        async move { sweep_active(&pool, &active, &registry, now).await }.boxed()
    })
}

fn spawn_sweeper(
    every: Duration,
    pass: impl Fn(DateTime<Utc>) -> BoxFuture<'static, anyhow::Result<ResendReport>> + Send + 'static,
) -> tokio::task::JoinHandle<()> {
    crate::supervise::spawn_loop("channel_outbox", move |handle| async move {
        let mut tick = tokio::time::interval(every);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            match AssertUnwindSafe(pass(Utc::now())).catch_unwind().await {
                Ok(Ok(report)) => {
                    handle.pass(PassResult::Ok);
                    if report.resent > 0 {
                        tracing::info!(resent = report.resent, "channel delivery resend pass");
                    }
                }
                Ok(Err(e)) => {
                    handle.pass(PassResult::Failed);
                    tracing::error!(error = %e, "channel delivery sweep failed")
                }
                Err(panic) => {
                    handle.pass(PassResult::Panicked);
                    tracing::error!(
                        panic = %crate::panic_message(&*panic),
                        "channel delivery sweep panicked; continuing"
                    )
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_failure_code_must_be_a_lowercase_slug_of_at_most_64_chars() {
        assert_eq!(sanitise_code("recipient_gone"), "recipient_gone");
        assert_eq!(sanitise_code("e2"), "e2");
        assert_eq!(sanitise_code(&"a".repeat(64)), "a".repeat(64));
        for bad in [
            "",
            "Upper",
            "has space",
            "dash-ed",
            "new\nline",
            "é",
            &"a".repeat(65),
        ] {
            assert_eq!(sanitise_code(bad), "invalid", "{bad:?}");
        }
    }

    #[test]
    fn the_failure_message_loses_control_chars_and_is_cut_on_a_char_boundary() {
        assert_eq!(sanitise_message("a\u{0}b\nc\u{1b}[31m"), "abc[31m");
        let cut = sanitise_message(&"€".repeat(600));
        assert_eq!(cut.chars().count(), 512);
        assert_eq!(sanitise_message("a\u{202e}b\u{200b}c\u{feff}d"), "abcd");
        assert_eq!(sanitise_message(""), "");
    }
}
