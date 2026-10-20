//! #155: redelivery of stored `OutboundEnd` frames to an `acks` session when it attaches or is promoted.
//!
//! The registry is synchronous and holds a mutex while it sends, so it cannot read the database. Instead it calls a hook
//! (set by `wire`) when an `acks` session becomes an instance's routing target; the hook spawns `redeliver_pending`, which
//! loads the instance's pending rows and sends them back through the registry, so the per-process `(turn_id, "end")`
//! dedupe covers the race with a live send of the same end.

use std::sync::Arc;

use kubeclaw_proto::channel::OutboundEnd;
use kubeclaw_proto::prost::Message;
use sqlx::PgPool;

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
