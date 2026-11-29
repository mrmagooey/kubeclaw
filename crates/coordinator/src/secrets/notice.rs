//! Coordinator-authored decision notices for dynamic services (secret backends spec 5.6).
//!
//! The existing task-result delivery (`task::delivery`) is LLM-turn delivery for task rows and cannot carry a fixed text, so this is its
//! own small worker with the same defer rules: nothing is sent while the origin adapter has no live session (a coordinator restart whose
//! adapters have not re-attached), the notice row is deleted only AFTER a successful send, so delivery is at least once (a crash between send and delete
//! can repeat a notice), and anything older than 24 h is dropped. No LLM call, no quota.

use crate::supervise::PassResult;
use std::sync::Arc;
use std::time::Duration;

use kubeclaw_store::service::{self, ServiceRow};
use kubeclaw_store::service_notice::{self, NoticeOutcome};
use sqlx::PgPool;

use super::chat::user_is_enabled_human;
use crate::channel::registry::RouteOutcome;
use crate::turn::{OutboundRich, OutboundSink};

pub const NOTICE_MAX_AGE: chrono::Duration = chrono::Duration::hours(24);
const BATCH: i64 = 50;
const TICK: Duration = Duration::from_secs(10);

pub fn notice_text(outcome: NoticeOutcome, name: &str, host: &str) -> String {
    match outcome {
        NoticeOutcome::Approved => format!(
            "Your service **{name}** ({host}) was approved. Send `/secret {name}` in this direct chat to add your key."
        ),
        NoticeOutcome::Rejected => {
            format!("Your service **{name}** ({host}) was rejected by an administrator.")
        }
    }
}

async fn channel_exists(pool: &PgPool, id: &str) -> anyhow::Result<bool> {
    Ok(
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM channel_instance WHERE id = $1)")
            .bind(id)
            .fetch_one(pool)
            .await?,
    )
}

fn origin(svc: &ServiceRow) -> Option<(&str, &str)> {
    Some((
        svc.origin_instance.as_deref()?,
        svc.origin_conversation.as_deref()?,
    ))
}

/// One sweep. Returns how many notices were delivered. Delivery is AT LEAST ONCE: the row is deleted only after a successful send, so a
/// send error (or an `UnknownInstance` / `Dropped` routing outcome) leaves it, with its original `created_at`, for the next pass. A
/// failure between `send_end` succeeding and the delete could repeat a notice; that is the price of never losing one.
/// Every drop (too old by the DATABASE clock, service gone, no origin, channel gone, owner disabled) removes the row. Notices for an
/// adapter with no live session are not even selected, so they cannot crowd healthy adapters out of the batch.
pub async fn run_notice_pass(pool: &PgPool, outbound: &dyn OutboundSink) -> anyhow::Result<usize> {
    let live: Vec<String> = service_notice::origin_instances(pool)
        .await?
        .into_iter()
        .filter(|i| outbound.has_session(i))
        .collect();
    let mut sent = 0;
    for n in service_notice::due_live(pool, &live, NOTICE_MAX_AGE.num_seconds(), BATCH).await? {
        if n.age_secs > NOTICE_MAX_AGE.num_seconds() {
            service_notice::claim(pool, n.service_id).await?;
            continue;
        }
        let Some(svc) = service::get_service(pool, n.service_id).await? else {
            service_notice::claim(pool, n.service_id).await?;
            continue;
        };
        let (Some((instance, conversation)), Some(owner)) = (origin(&svc), svc.owner_user_id)
        else {
            service_notice::claim(pool, n.service_id).await?;
            continue;
        };
        // Access was lost or the conversation is gone: the channel learns nothing (as task delivery's D8).
        if !channel_exists(pool, instance).await? || !user_is_enabled_human(pool, owner).await? {
            service_notice::claim(pool, n.service_id).await?;
            continue;
        }
        if !outbound.has_session(instance) {
            continue; // went offline since the selection: retried on a later pass
        }
        let turn_id = uuid::Uuid::new_v4().to_string();
        outbound.bind_turn(&turn_id, instance);
        if let Err(e) = outbound.send_start(&turn_id, conversation).await {
            tracing::warn!(service = %svc.id, error = ?e, "sending a service notice failed; it stays queued");
            continue;
        }
        let text = notice_text(n.outcome, &svc.name, &svc.host);
        match outbound
            .send_end(&turn_id, &text, None, OutboundRich::default())
            .await
        {
            Ok(RouteOutcome::UnknownInstance) => {
                tracing::warn!(service = %svc.id, instance, "service notice routed to an unknown channel instance; it stays queued");
            }
            Ok(RouteOutcome::Dropped) => {
                tracing::warn!(service = %svc.id, instance, "service notice was dropped by the router; it stays queued");
            }
            Ok(_) => {
                service_notice::claim(pool, n.service_id).await?;
                sent += 1;
            }
            Err(e) => {
                tracing::warn!(service = %svc.id, error = ?e, "sending a service notice failed; it stays queued")
            }
        }
    }
    Ok(sent)
}

pub fn spawn_service_notice_worker(
    pool: PgPool,
    outbound: Arc<dyn OutboundSink>,
) -> tokio::task::JoinHandle<()> {
    crate::supervise::spawn_loop("service_notice", move |handle| async move {
        let mut tick = tokio::time::interval(TICK);
        loop {
            tick.tick().await;
            match run_notice_pass(&pool, outbound.as_ref()).await {
                Ok(_) => handle.pass(PassResult::Ok),
                Err(e) => {
                    handle.pass(PassResult::Failed);
                    tracing::error!(error = ?e, "service notice pass failed");
                }
            }
        }
    })
}
