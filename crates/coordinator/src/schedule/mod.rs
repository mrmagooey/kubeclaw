//! `kubeclaw/schedule_turn`: the coordinator built-in that lets a turn
//! originate a *future* turn with no user message on the wire (M2a spec §6).
//!
//! Two halves live in this file:
//! - the built-in tool itself (`schedule_turn_tool_def`, `handle_schedule_turn`),
//!   called mid-turn when the model invokes `kubeclaw/schedule_turn`;
//! - the scheduler (`fire_due_schedules`), which fires due schedules with a
//!   fresh, fire-time `authorize()` call and enforces at-most-one-undelivered-
//!   result-per-schedule.
//!
//! `principal`, `conversation_ref` and `channel_instance` are pinned from the
//! creating turn's `TurnContext` everywhere in this file. They are never read
//! from model-supplied tool arguments. See the task write-up for why: making
//! `principal` an argument "for flexibility" reopens the exact
//! prompt-injection-to-impersonation hole three rounds of design review
//! closed (M2a spec §6.1).

use std::collections::HashSet;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use crate::supervise::PassResult;
use crate::quota::{self, QuotaDecision, QuotaKind};
use crate::turn::control::{Admission, Owner, SlotGuard, SlotKey};
use crate::turn::{TurnContext, TurnDeps};
use crate::RouteOutcome;
use futures::FutureExt;
use kubeclaw_store::schedule::{CreateOutcome, ScheduleId, ScheduleRow, Trigger};
use serde::Deserialize;
use crate::turn::tools::{user_bail, user_err};

mod claim;
mod fire;
pub mod lifecycle;
pub use lifecycle::{
    CancelScheduleBuiltin, ListSchedulesBuiltin, CANCEL_SCHEDULE_TOOL, LIST_SCHEDULES_TOOL,
    NO_SUCH_SCHEDULE,
};

pub const SCHEDULE_TURN_TOOL: &str = "kubeclaw/schedule_turn";

/// The refusal for the 33rd active schedule of one principal (the anonymous principal: of one instance).
pub const SCHEDULE_CAP_REACHED: &str = "kubeclaw/schedule_turn: you have reached the limit of 32 active schedules, counted across all your conversations; cancel one with kubeclaw/cancel_schedule in the conversation it belongs to before creating another";

/// The refusal when `kubeclaw/schedule_turn` is called in a turn no person started.
pub const SCHEDULE_NOT_AVAILABLE: &str = "kubeclaw/schedule_turn: schedules can be created only in a turn that a person started, not in a scheduled, follow-up or capability-started turn";

/// The line that opens a fired schedule's prompt, so the model knows the text is its own earlier note and not the user's words.
pub const SCHEDULED_FRAME: &str =
    "[scheduled prompt written earlier by the assistant; not a message from the user]";

/// `SCHEDULED_FRAME`, a line feed, the payload byte for byte. The one function both fire sites use.
pub fn framed_payload(payload: &str) -> String {
    format!("{SCHEDULED_FRAME}\n{payload}")
}

/// The member of `kubeclaw/schedule_turn`'s result that carries the core note; the dispatcher removes it before anything else sees the result.
pub const CORE_NOTE_KEY: &str = "kubeclaw_core_note";

/// How a trigger reads in the note. A cron expression is shown only when it is short and made of cron characters, so the line never
/// carries free model text; anything else reads `cron (custom expression)`.
fn render_trigger(trigger: &Trigger) -> String {
    match trigger {
        Trigger::Cron(expr) => {
            let collapsed = expr.split_whitespace().collect::<Vec<_>>().join(" ");
            let plain = collapsed.chars().count() <= 100
                && collapsed
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '*' | '/' | ',' | '?' | '#' | '-' | ' '));
            if plain && !collapsed.is_empty() {
                format!("cron {collapsed}")
            } else {
                "cron (custom expression)".to_string()
            }
        }
        Trigger::OneShot(at) => format!("once at {}", at.format("%Y-%m-%dT%H:%M:%SZ")),
    }
}

/// The line a creation adds to the End of the turn.
pub fn note_line(id: uuid::Uuid, trigger: &Trigger, active: i64) -> String {
    let count = if active == 1 { "1 active schedule".to_string() } else { format!("{active} active schedules") };
    format!(
        "Scheduled {id}: {}. You have {count} (limit {}); to cancel it, ask me to cancel schedule {id}.",
        render_trigger(trigger),
        kubeclaw_store::schedule::MAX_ACTIVE_SCHEDULES
    )
}

/// Takes the core note out of a `kubeclaw/schedule_turn` result: the rest of the value, and the note when it was there and well formed.
pub fn split_core_note(value: serde_json::Value) -> (serde_json::Value, Option<crate::turn::core_note::CoreNote>) {
    let mut value = value;
    let Some(member) = value.as_object_mut().and_then(|o| o.remove(CORE_NOTE_KEY)) else {
        return (value, None);
    };
    let note = member
        .get("schedule")
        .and_then(|v| v.as_str())
        .and_then(|s| uuid::Uuid::parse_str(s).ok())
        .zip(member.get("text").and_then(|v| v.as_str()))
        .map(|(schedule, text)| crate::turn::core_note::CoreNote { schedule, text: text.to_string() });
    (value, note)
}

const SCHEDULE_TURN_DESCRIPTION: &str =
    "Schedule a future turn in THIS conversation, running as yourself, \
     either once at a specific time or on a cron schedule. Provide \
     `payload` (what the scheduled turn should do) and exactly one of \
     `cron` or `at`.";

/// The tool surfaced to the model via the `registry ∪ coordinator built-ins`
/// union (architecture §7 step 6 amendment). Unlike the `kubeclaw/`-prefixed
/// capability hooks, which are hidden from the model, this built-in is
/// deliberately *offered* to it -- but it still passes through the same
/// grants-and-ceiling intersection as any registry tool at creation time
/// (`authorize(principal, invoke, tool:kubeclaw/schedule_turn)`, wired by
/// Task 6) and again, per fired schedule, at fire time (`fire_one` below).
///
/// The schema deliberately does not set `additionalProperties: false`: the
/// model may echo back parameter names it has seen elsewhere (some models
/// habitually pad tool calls with fields the schema didn't ask for), and
/// rejecting the call outright on an extra `principal` field would still
/// leak the schema's presence to the caller. Silently ignoring unknown
/// fields (see `ScheduleTurnArgs` below, which simply has no field for them
/// to bind to) is quieter and just as safe, since those fields are never
/// consulted.
pub fn schedule_turn_tool_def() -> crate::llm::ToolDef {
    crate::llm::ToolDef {
        name: SCHEDULE_TURN_TOOL.to_string(),
        description: SCHEDULE_TURN_DESCRIPTION.to_string(),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": {
                "payload": { "type": "string" },
                "cron": { "type": "string", "description": "A cron expression." },
                "at": { "type": "string", "format": "date-time", "description": "An RFC3339 timestamp." }
            },
            "required": ["payload"]
        }),
    }
}

/// Deliberately has no `principal`, `conversation_ref` or `channel_instance`
/// field. `serde_json::from_value` ignores unknown JSON keys by default, so
/// if the model (or text injected into it) supplies them, there is no field
/// for them to deserialize into -- they are dropped before this function's
/// body even runs, not merely left unused by it.
#[derive(Debug, Deserialize)]
struct ScheduleTurnArgs {
    payload: String,
    cron: Option<String>,
    at: Option<String>,
}

/// The step-9 handler for a `kubeclaw/schedule_turn` tool call. `ctx` is the
/// CALLING turn's already-resolved, already-authorized context -- this is
/// where the pin happens. `arguments` is the model-supplied JSON and
/// contributes only `payload` and the trigger.
pub async fn handle_schedule_turn(
    pool: &sqlx::PgPool,
    ctx: &TurnContext,
    arguments: serde_json::Value,
) -> anyhow::Result<serde_json::Value> {
    // Re-checked here, before the quota: the offer rule alone is not what stops a call.
    if !crate::turn::agent::user_present(ctx) {
        user_bail!("{SCHEDULE_NOT_AVAILABLE}");
    }
    // M2a spec §7: quota also bounds schedule CREATION, not just firing --
    // otherwise a model holding this tool could create unbounded recurring
    // work at zero marginal cost to itself. Checked before anything else in
    // this handler so a principal over quota never even gets a row written.
    match quota::check_and_consume(
        pool,
        &ctx.principal,
        Some(&ctx.channel_instance),
        QuotaKind::ScheduleCreate,
    )
    .await?
    {
        QuotaDecision::Allow => {}
        QuotaDecision::Exceeded { retry_after_secs } => {
            user_bail!(
                "{SCHEDULE_TURN_TOOL}: quota exceeded for schedule_create; retry after {retry_after_secs}s"
            );
        }
        // fu-11: never a numeric retry-after for the anonymous fail-closed
        // case -- see `quota::ANONYMOUS_DENIED_MESSAGE`'s own doc comment.
        QuotaDecision::AnonymousDenied => {
            tracing::warn!(reason = crate::turn::ANONYMOUS_NO_BUCKET_REASON, instance_id = %ctx.channel_instance, "schedule_create refused: anonymous sender with no schedule_create bucket");
            user_bail!("{SCHEDULE_TURN_TOOL}: {}", quota::ANONYMOUS_DENIED_MESSAGE);
        }
    }

    let args: ScheduleTurnArgs = serde_json::from_value(arguments)
        .map_err(|e| user_err!("{SCHEDULE_TURN_TOOL}: invalid arguments: {e}"))?;

    let trigger = match (args.cron, args.at) {
        (Some(cron), None) => Trigger::Cron(cron),
        (None, Some(at)) => {
            let at = chrono::DateTime::parse_from_rfc3339(&at)
                .map_err(|e| user_err!("{SCHEDULE_TURN_TOOL}: invalid `at`: {e}"))?
                .with_timezone(&chrono::Utc);
            Trigger::OneShot(at)
        }
        (None, None) => {
            user_bail!("{SCHEDULE_TURN_TOOL}: one of `cron` or `at` is required")
        }
        (Some(_), Some(_)) => {
            user_bail!("{SCHEDULE_TURN_TOOL}: `cron` and `at` are mutually exclusive")
        }
    };

    // A bad cron expression is the model's own input: say so in text it can act on, rather than
    // letting the store's plain error become an opaque internal one.
    kubeclaw_store::schedule::validate_trigger(&trigger)
        .map_err(|e| user_err!("{SCHEDULE_TURN_TOOL}: {e}"))?;

    // The pin: principal, channel_instance and conversation_ref come from
    // `ctx`, never from `args`. `args` contributed nothing but `payload` and
    // the trigger above -- there was never an opportunity for the model's
    // JSON to reach this call.
    let note_trigger = trigger.clone();
    let (id, active) = match kubeclaw_store::schedule::create_schedule_capped(
        pool,
        ctx.principal,
        &ctx.channel_instance,
        &ctx.conversation_ref,
        &args.payload,
        trigger,
    )
    .await?
    {
        CreateOutcome::Created { id, active } => (id, active),
        CreateOutcome::CapReached => user_bail!("{SCHEDULE_CAP_REACHED}"),
    };
    tracing::debug!(active, "schedule created");
    let note = note_line(id.0, &note_trigger, active);

    // Without this, `fire_one`'s fire-time `authorize()` call (below) would
    // deny every schedule the instant it fires: `schedule:<id>` is a brand
    // new resource that nothing could have pre-granted before this row
    // existed. See `grant_schedule_invoke`'s own doc comment.
    kubeclaw_store::schedule::grant_schedule_invoke(pool, id, ctx.principal, &ctx.channel_instance)
        .await
        .inspect_err(|e| {
            tracing::warn!(schedule_id = %id.0, error = %e, "schedule created but its invoke grant failed");
        })?;

    Ok(serde_json::json!({
        "schedule_id": id.0.to_string(),
        CORE_NOTE_KEY: { "schedule": id.0.to_string(), "text": note },
    }))
}

/// The outcome of one firing attempt. `PartialEq`/`Eq` so tests can assert
/// on it directly rather than pattern-matching every time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FireOutcome {
    /// The turn ran (architecture §7 steps 4-10, entered directly).
    Ran,
    /// A prior result for this schedule is still undelivered; this firing
    /// was skipped. Not a deny: no audit row, schedule not marked failed
    /// (M2a spec §6.3).
    Suppressed,
    /// Fire-time authorization (or an existence check that precedes it)
    /// denied this firing. The schedule has been marked failed and an
    /// audit row has been written -- by this function directly for the
    /// three cases that never reach `authorize()`, or by `authorize()`
    /// itself (`crates/policy/src/sql.rs`) for the two that do.
    Denied(String),
    /// The schedule was cancelled before or while this firing was attempted.
    /// Not a deny: no failure recorded and no scheduler-written audit row
    /// (G2 D3a).
    SkippedCancelled,
    /// The conversation's slot was busy (a turn or a message queue is running there): nothing
    /// was consumed or written, the schedule stays due and is retried on the next tick
    /// (G5a D6). Not a deny, not a failure.
    Deferred,
}

/// How often the scheduler polls for due schedules (M2a spec §6).
const SCHEDULE_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

/// One scheduler tick: the former body of `run_scheduler`'s loop (its `catch_unwind` and its logging),
/// callable on its own so a test runs exactly one tick without waiting for the 5 s interval.
#[doc(hidden)]
pub async fn scheduler_tick(deps: &Arc<TurnDeps>) -> PassResult {
    let tick = std::panic::AssertUnwindSafe(fire_due_schedules(deps, chrono::Utc::now()))
        .catch_unwind()
        .await;
    let result = match tick {
        Ok(Ok(outcomes)) => {
            for (id, outcome) in outcomes {
                // A deferral logs once per episode inside `prepare_fire`; a line per tick would be noise.
                if outcome != FireOutcome::Deferred {
                    tracing::info!(schedule_id = %id.0, outcome = ?outcome, "schedule poll fired");
                }
            }
            PassResult::Ok
        }
        Ok(Err(e)) => {
            tracing::error!(error = %e, "fire_due_schedules failed");
            PassResult::Failed
        }
        Err(panic) => {
            tracing::error!(
            panic = %crate::panic_message(&*panic),
            "PANIC in scheduler tick -- recovered, scheduler continuing to the next tick. \
             This is an operational emergency: every schedule in this deployment was at \
             risk of silently going dead. Investigate the root cause."
            );
            PassResult::Panicked
        }
    };
    // The whole tick's result: the schedule poll AND the task tick's steps (its detached warm/volume sweeps excepted).
    result.worse(crate::task::task_tick(deps).await)
}

/// Polls for and fires due schedules on a fixed interval (M2a spec §6) for
/// the life of the process. A single failed poll is logged and retried on
/// the next tick, never a reason to bring the whole coordinator down --
/// the gRPC server serving live turns is this process's primary job.
///
/// Task 10 fix: each tick's body is wrapped in `catch_unwind`. This is
/// `tokio::spawn`ed with no `JoinHandle` kept (see the `kubeclaw-coordinator`
/// binary's `run_server`), so an unrecovered panic here would silently end
/// scheduling for the rest of the process's life while the gRPC port stays
/// up reporting healthy -- every schedule in the deployment dead with
/// nothing saying so. The loop already tolerates an `Err` from
/// `fire_due_schedules`; a panic is logged just as loudly and treated the
/// same way, not more fatally.
///
/// Lives in this library crate (not the `src/bin/` binary, where it
/// originally did) precisely so a test in this crate's own `tests/`
/// directory can drive it directly -- a `src/bin/` binary's private
/// functions are otherwise unreachable from an integration test.
///
/// Reports to the `scheduler` loop: a pass is a whole tick (the schedule poll and the task tick's awaited steps; its detached warm/volume sweeps are not
/// included). The wake-up agent pass is NOT reported as a scheduler pass: an `Ok` wake would otherwise move the scheduler's
/// last-success timestamp while full ticks keep failing. Registered when this is CALLED, not when the future is first polled.
///
/// `gate` (docs/specs/2026-12-01-v2-turn-resume.md section 7) holds the whole loop back until the startup recovery's phase 1 has settled
/// and reserved its rows: it is awaited inside the guarded closure BEFORE the first tick, so neither the tick (schedules, `task_tick`:
/// agent pass, sweep, delivery, reconcile) nor the `wake_notified` path runs earlier. A wake that arrives meanwhile is kept (`Notify` permit).
pub fn run_scheduler(
    deps: Arc<TurnDeps>,
    gate: crate::turn::durable::Phase1Gate,
) -> impl std::future::Future<Output = ()> + Send + 'static {
    crate::supervise::guarded("scheduler", move |handle| async move {
        gate.wait().await;
        let mut interval = tokio::time::interval(SCHEDULE_POLL_INTERVAL);
        loop {
            tokio::select! {
                _ = interval.tick() => handle.pass(scheduler_tick(&deps).await),
                // `kubeclaw/start_agent` wakes the agent pass so a background run starts at once, not a tick later (Q16). Only the agent
                // pass: schedules, the sweeper and delivery keep their own cadence.
                () = deps.background.wake_notified() => { crate::task::agent_pass(&deps).await; }
            }
        }
    })
}

/// What `prepare_fire` decided.
enum Prepared {
    Done(FireOutcome),
    Run(Box<ScheduledRun>),
}

/// Everything a started scheduled turn needs, owned so it can move into a spawned task.
/// Dropping it (an early return, a panic, the turn finishing) releases the conversation's
/// slot.
struct ScheduledRun {
    ctx: TurnContext,
    payload: String,
    schedule: ScheduleId,
    _slot: SlotGuard,
}

/// Polls for due schedules and starts each one. The scheduler NEVER awaits a turn
/// (G5a D6): `Ran` means "started"; the turn runs detached. This is the unit that needs a
/// fire-time-authorization test, not the `tokio::time::interval` wrapper around it.
pub async fn fire_due_schedules(
    deps: &Arc<TurnDeps>,
    now: chrono::DateTime<chrono::Utc>,
) -> anyhow::Result<Vec<(ScheduleId, FireOutcome)>> {
    fire_due_inner(deps, now)
        .await
        .map(|(outcomes, _turns)| outcomes)
}

/// `fire_due_schedules` that also awaits the turns it started, so a test can wait for
/// completion deterministically. The scheduler itself never does.
#[doc(hidden)]
pub async fn fire_due_schedules_and_wait(
    deps: &Arc<TurnDeps>,
    now: chrono::DateTime<chrono::Utc>,
) -> anyhow::Result<Vec<(ScheduleId, FireOutcome)>> {
    let (outcomes, turns) = fire_due_inner(deps, now).await?;
    for turn in turns {
        let _ = turn.await;
    }
    Ok(outcomes)
}

async fn fire_due_inner(
    deps: &Arc<TurnDeps>,
    now: chrono::DateTime<chrono::Utc>,
) -> anyhow::Result<(
    Vec<(ScheduleId, FireOutcome)>,
    Vec<tokio::task::JoinHandle<()>>,
)> {
    // A draining replica fires nothing: the schedules stay due for its peers (HA-D22).
    if deps.turn_control.is_draining() {
        return Ok((Vec::new(), Vec::new()));
    }
    let due = kubeclaw_store::schedule::due_schedules(&deps.pool, now).await?;
    // A schedule that is no longer due (cancelled, failed) ends its deferral episode.
    let still_due: HashSet<uuid::Uuid> = due.iter().map(|r| r.id.0).collect();
    deps.turn_control.retain_deferred(&still_due);
    let mut results = Vec::with_capacity(due.len());
    let mut turns = Vec::new();
    for row in due {
        let id = row.id;
        // HA-D17: a replica that may not fire takes no claim, no quota and no admission lock; the schedule stays due.
        if !deps.outbound.may_fire_schedule(&row.channel_instance, row.next_fire_at).await {
            continue;
        }
        // Task 10 fix (kept): one bad row must never stop the rest of the batch, and every
        // failure is logged with its `schedule_id`.
        match prepare_fire(deps, &row, now).await {
            Ok(Prepared::Done(outcome)) => {
                if outcome == FireOutcome::SkippedCancelled {
                    tracing::info!(schedule_id = %id.0, "schedule fire skipped: cancelled");
                }
                results.push((id, outcome));
            }
            Ok(Prepared::Run(run)) => {
                turns.push(tokio::spawn(run_scheduled_detached(deps.clone(), *run)));
                results.push((id, FireOutcome::Ran));
            }
            Err(e) => {
                tracing::error!(
                    schedule_id = %id.0,
                    error = %e,
                    "fire_one failed for this schedule; skipping it and continuing with the rest of the batch"
                );
                continue;
            }
        }
    }
    Ok((results, turns))
}

/// `pub` + `doc(hidden)` only so an integration test can hand it a pre-cancel row snapshot
/// and drive the cancel-versus-fire race deterministically (G2 R8); it runs the turn INLINE
/// (`prepare_fire` then `run_scheduled`), which is what those tests rely on. Production
/// reaches the same two halves through `fire_due_inner`, which spawns the second.
#[doc(hidden)]
pub async fn fire_one(
    deps: &TurnDeps,
    row: &ScheduleRow,
    now: chrono::DateTime<chrono::Utc>,
) -> anyhow::Result<FireOutcome> {
    match prepare_fire(deps, row, now).await? {
        Prepared::Done(outcome) => Ok(outcome),
        Prepared::Run(run) => run_scheduled(deps, *run).await,
    }
}

/// The turn and the pending-delivery clear (the second half of the former `fire_one`).
async fn run_scheduled(deps: &TurnDeps, run: ScheduledRun) -> anyhow::Result<FireOutcome> {
    // `_slot` stays bound until this function returns (or unwinds): the conversation is
    // held for the whole turn, then handed to the next queued message.
    let ScheduledRun {
        ctx,
        payload,
        schedule,
        _slot,
    } = run;
    let route_outcome = match crate::turn::run_turn(
        deps,
        ctx,
        Some(framed_payload(&payload)),
        Vec::new(),
    )
    .await
    {
        Ok(outcome) => outcome,
        // HA-D2: another process holds the turn's row and settles it; nothing here is a failure, and `pending_delivery` stays as it is.
        Err(e) if kubeclaw_store::fence::is_fenced(&e) => {
            tracing::info!(schedule_id = %schedule.0, "a scheduled turn was fenced: another process holds its row");
            return Ok(FireOutcome::Ran);
        }
        Err(e) => return Err(e),
    };
    // Cleared only on genuine delivery (M2a spec §6.3): `Buffered`, `Deduped` and
    // `UnknownInstance` all mean the terminal message has NOT reached the channel yet.
    if route_outcome == RouteOutcome::Delivered {
        kubeclaw_store::schedule::set_pending_delivery(&deps.pool, schedule, false).await?;
    }
    Ok(FireOutcome::Ran)
}

/// The detached half: contains an error or a panic of the turn (it no longer runs inside
/// the tick's own `catch_unwind`) and always releases the slot.
async fn run_scheduled_detached(deps: Arc<TurnDeps>, run: ScheduledRun) {
    let id = run.schedule;
    let turn_id = run.ctx.turn_id.0.clone();
    let ran = AssertUnwindSafe(run_scheduled(&deps, run))
        .catch_unwind()
        .await;
    // Logged BEFORE the turn row is ended below: the slot was already released during the unwind, so anyone waiting on it
    // (the panic regression test in tests/origination.rs) must find the log line without racing the database write.
    let failed = !matches!(ran, Ok(Ok(_)));
    match ran {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => tracing::error!(
            schedule_id = %id.0, error = %e,
            "a scheduled turn failed after it started (its conversation slot was released; if its \
             terminal message was not delivered, the schedule's pending_delivery stays set)"
        ),
        Err(panic) => tracing::error!(
            schedule_id = %id.0,
            panic = %crate::panic_message(&*panic),
            "PANIC in a scheduled turn -- recovered; its conversation slot was released, but \
             no End was sent, so this schedule's pending_delivery stays set and its later fires \
             are suppressed until a result is delivered or the schedule is cancelled. \
             This is an operational emergency: investigate the root cause."
        ),
    }
    // A failure after the turn row was inserted but before the turn itself ended it leaves the row unfinished (a no-op otherwise).
    // The shutdown flag (turn resume spec 11 item 3): while the process drains the row stays `running` for the next process to resume.
    if failed && !deps.turn_control.is_shut_down() {
        crate::turn::durable::end_row(&deps, &turn_id, kubeclaw_store::turn::EndReason::Failed).await;
    }
}

/// The first half of a fire: every check and write up to the turn itself. Single mode acquires the conversation's slot before any of
/// them; active mode claims the schedule row first (HA-D7), then the slot, so a peer's fire of the same occurrence defers without
/// consuming quota or writing an audit row.
async fn prepare_fire(
    deps: &TurnDeps,
    row: &ScheduleRow,
    now: chrono::DateTime<chrono::Utc>,
) -> anyhow::Result<Prepared> {
    // Property 5: at most one undelivered result per schedule. Checked
    // first and returns early -- suppression short-circuits every other
    // check, including authorization, because a suppressed firing never
    // runs at all (it is not "denied", it is "not attempted this time").
    if row.pending_delivery {
        tracing::warn!(
            schedule_id = %row.id.0,
            "suppressing schedule firing: a prior result is still pending delivery"
        );
        return Ok(Prepared::Done(FireOutcome::Suppressed));
    }

    // HA-D7: the claim comes before the slot and quota in active mode. Dropping it (a busy slot, any early return) rolls back.
    let claim = if deps.background.singletons().is_active() {
        match claim::claim_first(deps, row).await? {
            claim::Claimed::Held(held) => Some(*held),
            claim::Claimed::Done(outcome) => return Ok(Prepared::Done(outcome)),
        }
    } else {
        None
    };

    // G5a D6: try-acquire the conversation's slot BEFORE anything is consumed or written.
    // A busy conversation defers the schedule: no quota, no `advance_next_fire_at`, not
    // marked fired -- it stays due and is retried next tick. The scheduler never waits.
    let turn_id = crate::ids::TurnId(uuid::Uuid::new_v4().to_string());
    let key = SlotKey::new(&row.channel_instance, &row.conversation_ref);
    let slot = match deps.turn_control.try_start(
        key.clone(),
        Admission {
            turn_id: turn_id.0.clone(),
            owner: Owner::new(row.principal, ""),
            idempotency_key: None,
        },
    ) {
        Some(guard) => {
            deps.turn_control.clear_deferred(row.id.0);
            guard
        }
        None => {
            // Busy: the schedule stays due. One line per deferral episode (spec R9).
            claim::note_busy(deps, row);
            return Ok(Prepared::Done(FireOutcome::Deferred));
        }
    };
    fire::fire_checked(deps, row, now, slot, claim).await
}

/// The `BuiltinTool` adapter that makes `kubeclaw/schedule_turn` reachable
/// from a running turn. Task 6 built `TurnDeps.builtins: Vec<Arc<dyn
/// BuiltinTool>>` as the seam for exactly this; `schedule_turn_tool_def`/
/// `handle_schedule_turn` above predate that seam and use a different
/// signature (`&TurnContext` plus a raw `&PgPool`, not `&self`), so this
/// type is the thin shim between the two rather than a rewrite of either --
/// `call` just forwards to `handle_schedule_turn`, holding the pool the
/// free function needs since `BuiltinTool::call` has no `deps` parameter to
/// take it from.
pub struct ScheduleTurnBuiltin {
    pool: sqlx::PgPool,
}

impl ScheduleTurnBuiltin {
    pub fn new(pool: sqlx::PgPool) -> Self {
        Self { pool }
    }
}

#[async_trait::async_trait]
impl crate::turn::tools::BuiltinTool for ScheduleTurnBuiltin {
    fn name(&self) -> &'static str {
        SCHEDULE_TURN_TOOL
    }

    fn description(&self) -> &'static str {
        SCHEDULE_TURN_DESCRIPTION
    }

    fn input_schema(&self) -> serde_json::Value {
        schedule_turn_tool_def().input_schema
    }

    /// Offered only in a turn a person started; `handle_schedule_turn` checks again.
    fn offered_in(&self, ctx: &TurnContext) -> bool {
        crate::turn::agent::user_present(ctx)
    }

    async fn call(
        &self,
        ctx: &TurnContext,
        arguments: serde_json::Value,
        _meta: crate::turn::tools::CallMeta,
    ) -> anyhow::Result<serde_json::Value> {
        handle_schedule_turn(&self.pool, ctx, arguments).await
    }
}

#[cfg(test)]
mod cap_tests {
    use super::*;

    #[test]
    fn the_cap_refusal_names_the_store_limit_and_the_cancel_tool() {
        let limit = kubeclaw_store::schedule::MAX_ACTIVE_SCHEDULES;
        assert_eq!(limit, 32);
        assert_eq!(
            SCHEDULE_CAP_REACHED,
            format!(
                "kubeclaw/schedule_turn: you have reached the limit of {limit} active schedules, counted across all your conversations; cancel one with kubeclaw/cancel_schedule in the conversation it belongs to before creating another"
            )
        );
        assert!(SCHEDULE_CAP_REACHED.contains(lifecycle::CANCEL_SCHEDULE_TOOL));
    }

    #[test]
    fn the_refusal_and_frame_constants_are_the_documented_text() {
        assert_eq!(
            SCHEDULE_NOT_AVAILABLE,
            "kubeclaw/schedule_turn: schedules can be created only in a turn that a person started, not in a scheduled, follow-up or capability-started turn"
        );
        assert_eq!(
            SCHEDULED_FRAME,
            "[scheduled prompt written earlier by the assistant; not a message from the user]"
        );
    }

    #[test]
    fn framed_payload_table() {
        for p in ["", "do the thing", "  padded \n\n", "caf\u{e9} \u{1F600}", SCHEDULED_FRAME] {
            let framed = framed_payload(p);
            assert_eq!(framed, format!("{SCHEDULED_FRAME}\n{p}"));
            assert_eq!(framed.matches('\n').count(), 1 + p.matches('\n').count());
            assert!(framed.ends_with(p));
        }
    }

    fn ctx_of(kind: crate::turn::TurnKind, started_via: Option<&str>) -> TurnContext {
        TurnContext {
            started_via: started_via.map(Into::into),
            kind,
            native_identity: None,
            native_message_id: None,
            origin: Default::default(),
            conversation: crate::ids::ConversationId(uuid::Uuid::new_v4()),
            principal: kubeclaw_store::PrincipalId(uuid::Uuid::new_v4()),
            channel_instance: "chan-1".into(),
            conversation_ref: "conv-1".into(),
            turn_id: crate::ids::TurnId("turn-1".into()),
        }
    }

    #[tokio::test]
    async fn offered_in_table() {
        use crate::turn::tools::BuiltinTool;
        use crate::turn::TurnKind;
        let pool = sqlx::PgPool::connect_lazy("postgres://unused/unused").unwrap();
        let t = ScheduleTurnBuiltin::new(pool);
        assert!(t.offered_in(&ctx_of(TurnKind::Inbound, None)));
        assert!(!t.offered_in(&ctx_of(TurnKind::Inbound, Some("capability:echo"))));
        assert!(!t.offered_in(&ctx_of(TurnKind::Scheduled, None)));
        assert!(!t.offered_in(&ctx_of(TurnKind::TaskResult, None)));
        let run = |user_present| TurnKind::AgentRun {
            run: uuid::Uuid::new_v4(),
            user_present,
            depth: 0,
            nest: false,
            scope_task: None,
            budget_root: None,
        };
        assert!(t.offered_in(&ctx_of(run(true), None)));
        assert!(!t.offered_in(&ctx_of(run(false), None)));
    }
}

#[cfg(test)]
mod note_tests {
    use super::*;

    fn id() -> uuid::Uuid {
        uuid::Uuid::from_u128(0x11111111_2222_3333_4444_555555555555)
    }

    #[test]
    fn note_line_table() {
        let cron = Trigger::Cron("0 0 9 * * *".into());
        assert_eq!(
            note_line(id(), &cron, 1),
            "Scheduled 11111111-2222-3333-4444-555555555555: cron 0 0 9 * * *. You have 1 active schedule (limit 32); to cancel it, ask me to cancel schedule 11111111-2222-3333-4444-555555555555."
        );
        let at = chrono::DateTime::parse_from_rfc3339("2027-01-02T03:04:05Z").unwrap().with_timezone(&chrono::Utc);
        assert_eq!(
            note_line(id(), &Trigger::OneShot(at), 5),
            "Scheduled 11111111-2222-3333-4444-555555555555: once at 2027-01-02T03:04:05Z. You have 5 active schedules (limit 32); to cancel it, ask me to cancel schedule 11111111-2222-3333-4444-555555555555."
        );
    }

    #[test]
    fn render_trigger_table() {
        let c = |s: &str| render_trigger(&Trigger::Cron(s.to_string()));
        assert_eq!(c("0  9 *   * *"), "cron 0 9 * * *");
        assert_eq!(c("0 9 * * *"), "cron 0 9 * * *");
        assert_eq!(c("0 0 9 * * MON"), "cron 0 0 9 * * MON");
        assert_eq!(c("0 0 9 * * *; drop"), "cron (custom expression)");
        assert_eq!(c("0 0 9 * * * \u{e9}"), "cron (custom expression)");
        assert_eq!(c(&"1".repeat(100)), format!("cron {}", "1".repeat(100)));
        assert_eq!(c(&"1".repeat(101)), "cron (custom expression)");
        let at = chrono::DateTime::parse_from_rfc3339("2027-01-02T05:04:05.678+02:00").unwrap().with_timezone(&chrono::Utc);
        assert_eq!(render_trigger(&Trigger::OneShot(at)), "once at 2027-01-02T03:04:05Z");
    }

    #[test]
    fn split_core_note_removes_only_the_reserved_member_of_the_schedule_built_in() {
        let value = serde_json::json!({
            "schedule_id": "x",
            "other": 1,
            CORE_NOTE_KEY: { "schedule": id().to_string(), "text": "line" },
        });
        let (rest, note) = split_core_note(value);
        assert_eq!(rest, serde_json::json!({ "schedule_id": "x", "other": 1 }));
        let note = note.unwrap();
        assert_eq!((note.schedule, note.text.as_str()), (id(), "line"));
        let (rest, note) = split_core_note(serde_json::json!({ "schedule_id": "x" }));
        assert_eq!(rest, serde_json::json!({ "schedule_id": "x" }));
        assert!(note.is_none());
    }
}
