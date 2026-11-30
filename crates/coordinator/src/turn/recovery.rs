//! Restart recovery of durable turn rows (docs/specs/2026-11-30-v2-durable-turns.md T5-T8, T15).
//!
//! [`recover_pass`] claims the unfinished `turn` rows another process owned whose lease lapsed (`kubeclaw_store::turn::claim_lapsed`:
//! `FOR UPDATE SKIP LOCKED`, never this process's own) in ONE transaction and settles each:
//!
//! * `queued` inbound, young enough (`KUBECLAW_TURN_RECOVERY_MAX_AGE_SECS`): taken over (owner and lease) and, after the commit, admitted
//!   to the `TurnControl` in `created_at` order through `enter_recovered` (per-key FIFO and cap, no owner cap) and run by a detached task
//!   through the SAME function the live waiter path uses after its wait (`channel::run_recovered_inbound` -> `run_dequeued`: the three
//!   dequeue gates, then `run_accepted` under the ORIGINAL turn id). A key whose queue is full ends `expired`.
//! * `queued` older than the max age, or `0` (never resume): ended `expired`, with a coded End.
//! * `running` (any kind): ended `interrupted`, its history healed and its pending approvals cancelled, then a coded End. Scheduled and
//!   follow-up rows are never re-run (a follow-up's task is still `pending` and the delivery loop redelivers it as a new turn).
//!
//! Every End is sent only AFTER the database transaction commits, through `RegistryOutboundSink::end_recovered`, and `end_routed_at` is
//! set once the End path took it. Nothing here changes what a live turn does.

use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt;
use kubeclaw_proto::channel::Error as WireError;
use kubeclaw_store::turn::{self as store, EndReason, TurnKind, TurnRow, TurnState};

use super::control::{Admission, Entered, SlotKey};
use super::durable::{InboundTurnPayload, LEASE};
use super::metrics::note_recovered;
use super::TurnDeps;
use crate::channel::sink::RegistryOutboundSink;
use crate::channel::Dequeued;

/// The most rows one pass claims.
pub const CLAIM_LIMIT: i64 = 100;
/// How often the `turn_recovery` loop runs a pass (the startup pass runs from `serve`).
pub const PASS_EVERY: Duration = Duration::from_secs(30);

/// The wire code of every End recovery sends (a string; the proto has no enum for it).
pub const RESTARTED_CODE: &str = "coordinator_restarted";
/// Text of the End of a running turn that was cut.
pub const INTERRUPTED_MESSAGE: &str =
    "This turn was interrupted by a coordinator restart; it may have partly completed. Send it again if needed.";
/// Text of the End of a queued turn that was not resumed.
pub const EXPIRED_MESSAGE: &str =
    "This message was not started before a coordinator restart; send it again.";

/// What recovery needs. Cheap to clone.
#[derive(Clone)]
pub struct Recovery {
    pub deps: Arc<TurnDeps>,
    /// The process's shared sink (`wiring.sink`, the same value as `deps.outbound`).
    pub sink: Arc<RegistryOutboundSink>,
    /// `KUBECLAW_TURN_RECOVERY_MAX_AGE_SECS`; zero = never resume a queued turn.
    pub max_age: Duration,
}

/// What one pass settled. `released` (a resumed row whose dequeue gate failed) is decided later by the detached task, so it is only in
/// the metric, never here.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RecoveryCounts {
    pub resumed: u64,
    pub interrupted: u64,
    pub expired: u64,
}

/// A row ended by this pass whose End is still to be sent.
struct Settled {
    row: TurnRow,
    reason: EndReason,
}

fn end_error(reason: EndReason) -> WireError {
    WireError {
        code: RESTARTED_CODE.to_string(),
        message: match reason {
            EndReason::Interrupted => INTERRUPTED_MESSAGE,
            _ => EXPIRED_MESSAGE,
        }
        .to_string(),
    }
}

/// One recovery pass (see the module doc). `Err` only when the claim transaction itself failed; a per-row problem is logged and the
/// row is left for the next pass or the lazy heal.
pub async fn recover_pass(rec: &Recovery) -> anyhow::Result<RecoveryCounts> {
    let pool = &rec.deps.pool;
    let me = rec.deps.background.instance_id();
    let mut counts = RecoveryCounts::default();
    let mut tx = pool.begin().await?;
    let rows = store::claim_lapsed(&mut tx, me, CLAIM_LIMIT).await?;
    if rows.is_empty() {
        tx.commit().await?;
        return Ok(counts);
    }
    let now = chrono::Utc::now();
    let mut resume: Vec<(TurnRow, InboundTurnPayload)> = Vec::new();
    let mut settled: Vec<Settled> = Vec::new();
    for row in rows {
        let young = row
            .created_at
            .checked_add_signed(
                chrono::Duration::from_std(rec.max_age).unwrap_or(chrono::Duration::MAX),
            )
            .is_some_and(|deadline| deadline >= now);
        match (row.kind, row.state) {
            (TurnKind::Inbound, TurnState::Queued) if !rec.max_age.is_zero() && young => {
                let payload = row
                    .payload
                    .clone()
                    .and_then(|v| serde_json::from_value::<InboundTurnPayload>(v).ok());
                match payload {
                    Some(p) if store::take_over(&mut *tx, row.id, me, LEASE).await? => {
                        resume.push((row, p))
                    }
                    // No readable payload (cannot happen: it is nulled only with the user row or at the end): nothing to run.
                    _ => {
                        store::end(&mut *tx, row.id, EndReason::Expired).await?;
                        settled.push(Settled {
                            row,
                            reason: EndReason::Expired,
                        });
                    }
                }
            }
            (_, TurnState::Queued) => {
                store::end(&mut *tx, row.id, EndReason::Expired).await?;
                settled.push(Settled {
                    row,
                    reason: EndReason::Expired,
                });
            }
            (_, _) => {
                store::end(&mut *tx, row.id, EndReason::Interrupted).await?;
                // The turn's pending, non-parked approvals can never be decided now (no live registry holds them): at startup
                // `sweep_on_start` already cancelled every one; this is the per-turn form for the 30 s loop.
                kubeclaw_store::approval_request::cancel_pending_for_turn(
                    &mut *tx,
                    &row.id.to_string(),
                )
                .await?;
                settled.push(Settled {
                    row,
                    reason: EndReason::Interrupted,
                });
            }
        }
    }
    // Eager heal of the interrupted turns' histories, before the commit (idempotent; a failure only leaves the lazy heal of the next
    // turn). Skipped for a conversation whose slot a live turn of THIS process holds: that turn's own `tool_use` may be unanswered.
    for s in settled
        .iter()
        .filter(|s| s.reason == EndReason::Interrupted)
    {
        let Some(conv) = s.row.conversation_id else {
            continue;
        };
        let key = SlotKey::new(&s.row.channel_instance_id, &s.row.conversation_ref);
        if rec.deps.turn_control.key_busy(&key) {
            tracing::debug!(turn_id = %s.row.id, "recovery: a live turn holds the conversation; the orphan tool_use heal is left to its next turn");
            continue;
        }
        match super::heal_orphan_tool_uses(pool, kubeclaw_store::conversation::ConversationId(conv))
            .await
        {
            Ok(n) => {
                tracing::info!(turn_id = %s.row.id, synthetic_results = n, "recovery: interrupted turn's history healed")
            }
            Err(e) => {
                tracing::error!(error = ?e, turn_id = %s.row.id, "recovery: healing an interrupted turn's history failed")
            }
        }
    }
    tx.commit().await?;

    // Ends go out only now, after the commit.
    for s in settled {
        match s.reason {
            EndReason::Interrupted => {
                counts.interrupted += 1;
                note_recovered("interrupted", 1);
            }
            _ => {
                counts.expired += 1;
                note_recovered("expired", 1);
            }
        }
        send_end(rec, &s.row, s.reason).await;
    }

    // Admission is synchronous and in `created_at` order (the claim's order), before any concurrent work, so a key's FIFO is kept.
    for (row, payload) in resume {
        let key = SlotKey::new(&row.channel_instance_id, &row.conversation_ref);
        let adm = Admission {
            turn_id: row.id.to_string(),
            owner: payload.owner(),
            idempotency_key: payload.idem.clone(),
        };
        match rec.deps.turn_control.enter_recovered(key, adm) {
            Entered::Running(guard) => {
                counts.resumed += 1;
                note_recovered("resumed", 1);
                spawn_run(rec, row, Waiting::Granted(guard));
            }
            Entered::Queued(waiter) => {
                counts.resumed += 1;
                note_recovered("resumed", 1);
                spawn_run(rec, row, Waiting::Queued(waiter));
            }
            // The key's queue is full (or the same key is somehow already held): the row cannot run.
            Entered::Busy(_) | Entered::Duplicate => {
                tracing::warn!(turn_id = %row.id, "recovery: no queue room for a recovered turn; ending it expired");
                if let Err(e) = store::end(pool, row.id, EndReason::Expired).await {
                    tracing::error!(error = %e, turn_id = %row.id, "recovery: ending an over-cap turn row failed");
                    continue;
                }
                counts.expired += 1;
                note_recovered("expired", 1);
                send_end(rec, &row, EndReason::Expired).await;
            }
            // Shutting down: the row stays owned by this process and its lease is released at the end of `serve`.
            Entered::Shutdown => {
                tracing::info!(turn_id = %row.id, "recovery: shutting down; leaving a recovered turn for the next process")
            }
        }
    }
    Ok(counts)
}

/// What a detached run waits on.
enum Waiting {
    Granted(super::control::SlotGuard),
    Queued(super::control::Waiter),
}

/// Runs one resumed row on a detached task: waits for the slot, then the shared gates-and-run function. A panic ends the row `failed`.
fn spawn_run(rec: &Recovery, row: TurnRow, waiting: Waiting) {
    let deps = rec.deps.clone();
    let sink = rec.sink.clone();
    let id = row.id;
    tokio::spawn(async move {
        let run = async {
            let grant = match waiting {
                Waiting::Granted(g) => Ok(g),
                Waiting::Queued(w) => w.wait().await,
            };
            crate::channel::run_recovered_inbound(&deps, &sink, row, grant).await
        };
        match AssertUnwindSafe(run).catch_unwind().await {
            // `resumed` was counted at admission; a gate that refused the row is the `released` outcome.
            Ok(Dequeued::Released) => note_recovered("released", 1),
            Ok(_) => {}
            Err(panic) => {
                tracing::error!(
                    turn_id = %id,
                    panic = %crate::panic_message(&*panic),
                    "PANIC while running a recovered turn -- recovered; investigate the root cause."
                );
                super::durable::end_row(&deps.pool, &id.to_string(), EndReason::Failed).await;
                sink.forget_turn(&id.to_string());
            }
        }
    });
}

/// Sends the coded End of an ended row and records that the End path took it. A scheduled turn's pending delivery is cleared when its End
/// was delivered or cannot be redelivered (a non-acks instance buffers in memory only), so a lost End never wedges the schedule.
async fn send_end(rec: &Recovery, row: &TurnRow, reason: EndReason) {
    let turn_id = row.id.to_string();
    let outcome = rec
        .sink
        .end_recovered(
            &row.channel_instance_id,
            &turn_id,
            &row.conversation_ref,
            end_error(reason),
        )
        .await;
    use crate::channel::registry::RouteOutcome;
    if outcome == RouteOutcome::UnknownInstance {
        tracing::warn!(turn_id = %turn_id, instance_id = %row.channel_instance_id, "recovery: the End of a recovered turn found no instance; leaving end_routed_at unset");
        return;
    }
    if row.kind == TurnKind::Scheduled
        && reason == EndReason::Interrupted
        && (outcome == RouteOutcome::Delivered || !rec.sink.instance_acks(&row.channel_instance_id))
    {
        if let Err(e) = kubeclaw_store::schedule::clear_pending_delivery_by_last_turn_id(
            &rec.deps.pool,
            &turn_id,
        )
        .await
        {
            tracing::error!(error = %e, turn_id = %turn_id, "recovery: clearing a scheduled turn's pending_delivery failed");
        }
    }
    if let Err(e) = store::set_end_routed(&rec.deps.pool, row.id).await {
        tracing::warn!(error = %e, turn_id = %turn_id, "recovery: recording end_routed_at failed");
    }
}

/// The `turn_recovery` loop: a pass every [`PASS_EVERY`] (the first one a period after start; the startup pass is `serve`'s own). It
/// ends on the shutdown signal.
pub fn spawn_recovery_loop(
    rec: Recovery,
    shutdown: kubeclaw_broker::shutdown::Shutdown,
) -> tokio::task::JoinHandle<()> {
    use crate::supervise::{self, FailureEpisode, PassResult, Transition};
    supervise::spawn_loop("turn_recovery", move |handle| async move {
        let mut interval =
            tokio::time::interval_at(tokio::time::Instant::now() + PASS_EVERY, PASS_EVERY);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let stop = shutdown.wait();
        tokio::pin!(stop);
        let mut episode = FailureEpisode::default();
        loop {
            tokio::select! {
                biased;
                () = &mut stop => return,
                _ = interval.tick() => {}
            }
            let result = AssertUnwindSafe(recover_pass(&rec)).catch_unwind().await;
            let failed = !matches!(result, Ok(Ok(_)));
            match episode.observe(failed) {
                Transition::Failed => {
                    tracing::warn!(result = ?result.as_ref().map(|r| r.as_ref().err()), "turn recovery pass failed; retrying at the next tick")
                }
                Transition::Recovered => tracing::info!("turn recovery recovered"),
                Transition::Unchanged => {}
            }
            handle.pass(match result {
                Ok(Ok(c)) => {
                    if c != RecoveryCounts::default() {
                        tracing::info!(?c, "turn recovery pass settled rows");
                    }
                    PassResult::Ok
                }
                Ok(Err(_)) => PassResult::Failed,
                Err(_) => PassResult::Panicked,
            });
        }
    })
}
