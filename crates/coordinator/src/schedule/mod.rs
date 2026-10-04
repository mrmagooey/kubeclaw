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

use std::sync::Arc;

use crate::quota::{self, QuotaDecision, QuotaKind};
use crate::turn::{TurnContext, TurnDeps};
use crate::RouteOutcome;
use futures::FutureExt;
use kubeclaw_policy::{AuthzRequest, Decision, ResourceRef, Verb};
use kubeclaw_store::conversation::load_conversation;
use kubeclaw_store::schedule::{ScheduleId, ScheduleRow, Trigger};
use kubeclaw_store::ChannelInstanceId;
use serde::Deserialize;

pub mod lifecycle;
pub use lifecycle::{
    CancelScheduleBuiltin, ListSchedulesBuiltin, CANCEL_SCHEDULE_TOOL, LIST_SCHEDULES_TOOL,
    NO_SUCH_SCHEDULE,
};

pub const SCHEDULE_TURN_TOOL: &str = "kubeclaw/schedule_turn";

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
            anyhow::bail!(
                "{SCHEDULE_TURN_TOOL}: quota exceeded for schedule_create; retry after {retry_after_secs}s"
            );
        }
        // fu-11: never a numeric retry-after for the anonymous fail-closed
        // case -- see `quota::ANONYMOUS_DENIED_MESSAGE`'s own doc comment.
        QuotaDecision::AnonymousDenied => {
            anyhow::bail!("{SCHEDULE_TURN_TOOL}: {}", quota::ANONYMOUS_DENIED_MESSAGE);
        }
    }

    let args: ScheduleTurnArgs = serde_json::from_value(arguments)
        .map_err(|e| anyhow::anyhow!("{SCHEDULE_TURN_TOOL}: invalid arguments: {e}"))?;

    let trigger = match (args.cron, args.at) {
        (Some(cron), None) => Trigger::Cron(cron),
        (None, Some(at)) => {
            let at = chrono::DateTime::parse_from_rfc3339(&at)
                .map_err(|e| anyhow::anyhow!("{SCHEDULE_TURN_TOOL}: invalid `at`: {e}"))?
                .with_timezone(&chrono::Utc);
            Trigger::OneShot(at)
        }
        (None, None) => {
            anyhow::bail!("{SCHEDULE_TURN_TOOL}: one of `cron` or `at` is required")
        }
        (Some(_), Some(_)) => {
            anyhow::bail!("{SCHEDULE_TURN_TOOL}: `cron` and `at` are mutually exclusive")
        }
    };

    // The pin: principal, channel_instance and conversation_ref come from
    // `ctx`, never from `args`. `args` contributed nothing but `payload` and
    // the trigger above -- there was never an opportunity for the model's
    // JSON to reach this call.
    let id = kubeclaw_store::schedule::create_schedule(
        pool,
        ctx.principal,
        &ctx.channel_instance,
        &ctx.conversation_ref,
        &args.payload,
        trigger,
    )
    .await?;

    // Without this, `fire_one`'s fire-time `authorize()` call (below) would
    // deny every schedule the instant it fires: `schedule:<id>` is a brand
    // new resource that nothing could have pre-granted before this row
    // existed. See `grant_schedule_invoke`'s own doc comment.
    kubeclaw_store::schedule::grant_schedule_invoke(pool, id, ctx.principal, &ctx.channel_instance)
        .await?;

    Ok(serde_json::json!({ "schedule_id": id.0.to_string() }))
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
}

/// How often the scheduler polls for due schedules (M2a spec §6).
const SCHEDULE_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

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
pub async fn run_scheduler(deps: Arc<TurnDeps>) {
    let mut interval = tokio::time::interval(SCHEDULE_POLL_INTERVAL);
    loop {
        interval.tick().await;
        let tick = std::panic::AssertUnwindSafe(fire_due_schedules(&deps, chrono::Utc::now()))
            .catch_unwind()
            .await;
        match tick {
            Ok(Ok(outcomes)) => {
                for (id, outcome) in outcomes {
                    tracing::info!(schedule_id = %id.0, outcome = ?outcome, "schedule poll fired");
                }
            }
            Ok(Err(e)) => tracing::error!(error = %e, "fire_due_schedules failed"),
            Err(panic) => tracing::error!(
                panic = %crate::panic_message(&*panic),
                "PANIC in scheduler tick -- recovered, scheduler continuing to the next tick. \
                 This is an operational emergency: every schedule in this deployment was at \
                 risk of silently going dead. Investigate the root cause."
            ),
        }
    }
}

/// Polls for due schedules and fires each one. This is the scheduler half of
/// this module; the built-in tool above is how schedules get created in the
/// first place. Called on an interval by `run_scheduler` just above; this
/// function only implements the per-poll pass, not the interval-loop
/// plumbing, since the per-poll pass is the unit that needs a
/// fire-time-authorization test, not the `tokio::time::interval` wrapper
/// around it.
pub async fn fire_due_schedules(
    deps: &TurnDeps,
    now: chrono::DateTime<chrono::Utc>,
) -> anyhow::Result<Vec<(ScheduleId, FireOutcome)>> {
    let due = kubeclaw_store::schedule::due_schedules(&deps.pool, now).await?;
    let mut results = Vec::with_capacity(due.len());
    for row in due {
        let id = row.id;
        // Task 10 fix: one bad row must never stop the rest of the batch.
        // `due_schedules` orders by `next_fire_at ASC`, so a row that fails
        // here -- before `advance_next_fire_at` has run for it -- is still
        // first in the queue on the very next poll; propagating the error
        // with `?` would abort every row ordered after it too, forever.
        // Logged loudly (with `schedule_id`) rather than swallowed, per
        // "never a silent drop" -- but the batch keeps going.
        match fire_one(deps, &row, now).await {
            Ok(outcome) => {
                if outcome == FireOutcome::SkippedCancelled {
                    tracing::info!(schedule_id = %id.0, "schedule fire skipped: cancelled");
                }
                results.push((id, outcome));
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
    Ok(results)
}

/// `pub` + `doc(hidden)` only so an integration test can hand it a pre-cancel
/// row snapshot and drive the cancel-versus-fire race deterministically
/// (G2 R8). Production code reaches it only through `fire_due_schedules`.
#[doc(hidden)]
pub async fn fire_one(
    deps: &TurnDeps,
    row: &ScheduleRow,
    now: chrono::DateTime<chrono::Utc>,
) -> anyhow::Result<FireOutcome> {
    // Property 5: at most one undelivered result per schedule. Checked
    // first and returns early -- suppression short-circuits every other
    // check, including authorization, because a suppressed firing never
    // runs at all (it is not "denied", it is "not attempted this time").
    if row.pending_delivery {
        tracing::warn!(
            schedule_id = %row.id.0,
            "suppressing schedule firing: a prior result is still pending delivery"
        );
        return Ok(FireOutcome::Suppressed);
    }

    // M2a spec §7: quota also bounds schedule FIRING -- this is the control
    // that stops a recurring schedule from generating unbounded spend once
    // it exists. Checked before conversation load/authorize, same position
    // `run_turn_body` gives its own per-turn quota check. Unlike the deny
    // cases below, a quota-exceeded firing never reaches `authorize()`, so
    // it is audited directly here via `deny`, exactly like the other three
    // deny cases that never call `authorize()`.
    match quota::check_and_consume(
        &deps.pool,
        &row.principal,
        Some(&row.channel_instance),
        QuotaKind::ScheduleFire,
    )
    .await?
    {
        QuotaDecision::Allow => {}
        QuotaDecision::Exceeded { retry_after_secs } => {
            return deny(
                deps,
                row,
                &format!("quota exceeded for schedule_fire; retry after {retry_after_secs}s"),
            )
            .await;
        }
        // fu-11: never a numeric retry-after for the anonymous fail-closed
        // case -- see `quota::ANONYMOUS_DENIED_MESSAGE`'s own doc comment.
        QuotaDecision::AnonymousDenied => {
            return deny(deps, row, quota::ANONYMOUS_DENIED_MESSAGE).await;
        }
    }

    // Property 4: an originated turn has no wire payload -- there is no
    // `Inbound`, so architecture §7 steps 2-3 (signature verification,
    // identity resolution) are meaningless and are skipped entirely, not
    // faked. The conversation is loaded, never created: for an originated
    // turn it is the premise, and `load_conversation` (unlike
    // `load_or_create_conversation`) returns `None` rather than silently
    // manufacturing a fresh, history-free one (M2a spec §6.2).
    let Some(conversation) =
        load_conversation(&deps.pool, &row.channel_instance, &row.conversation_ref).await?
    else {
        return deny(deps, row, "conversation was deleted or garbage-collected").await;
    };

    // Deny case: deactivated principal. `authorize()` only evaluates
    // grants, never `user.status` -- this task checks status explicitly
    // because nothing else in the call graph does.
    let active: Option<bool> =
        sqlx::query_scalar(r#"SELECT status = 'active' FROM "user" WHERE id = $1"#)
            .bind(row.principal.0)
            .fetch_optional(&deps.pool)
            .await?;
    match active {
        Some(true) => {}
        Some(false) => return deny(deps, row, "principal was deactivated").await,
        None => return deny(deps, row, "principal no longer exists").await,
    }

    // Deny case: deleted channel instance. Must run BEFORE `authorize()`,
    // not after: `role_binding` rows ceilinging a channel are not foreign-
    // keyed to `channel_instance` (crates/store/migrations/0002_rbac.sql),
    // so a deleted channel instance's stale ceiling grants would otherwise
    // let `authorize()` say `Allow`.
    let channel_exists: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM channel_instance WHERE id = $1)")
            .bind(&row.channel_instance)
            .fetch_one(&deps.pool)
            .await?;
    if !channel_exists {
        return deny(deps, row, "channel instance was deleted").await;
    }

    // Property 2: a FRESH authorize() against current state -- never a
    // decision captured when the schedule was created (M2a spec §6.2;
    // architecture §7 step 9 sets this precedent for inline tool calls).
    // Covers deny cases "revoked grant" and "narrowed ceiling" in one call;
    // `SqlPolicyEngine` writes its own audit row for both allow and deny,
    // so this task does not audit this branch itself.
    let resource = format!("schedule:{}", row.id.0);
    let decision = deps
        .policy
        .authorize(&AuthzRequest {
            principal: row.principal,
            verb: Verb::Invoke,
            resource: ResourceRef(resource),
            channel: Some(ChannelInstanceId(row.channel_instance.clone())),
            via: None,
        })
        .await?;
    if let Decision::Deny { reason } = decision {
        return match kubeclaw_store::schedule::mark_schedule_failed(&deps.pool, row.id, &reason)
            .await?
        {
            kubeclaw_store::schedule::ScheduleWrite::SkippedCancelled => {
                Ok(FireOutcome::SkippedCancelled)
            }
            // `Missing`: deleted underneath us; the deny stands.
            _ => Ok(FireOutcome::Denied(reason)),
        };
    }

    // Property 4 (continued): the turn enters at architecture §7 step 4
    // onward, built directly from the schedule row -- no `Inbound` is
    // synthesized anywhere in this path.
    let ctx = TurnContext {
        conversation,
        principal: row.principal,
        channel_instance: row.channel_instance.clone(),
        conversation_ref: row.conversation_ref.clone(),
        turn_id: crate::ids::TurnId(uuid::Uuid::new_v4().to_string()),
    };

    // G2 R7: advance FIRST. A cancel that landed between the authorize()
    // above and here makes this UPDATE match no row (its SQL predicate is
    // `cancelled_at IS NULL`); we then stop before ANY side effect -- no
    // bind_turn, no last_turn_id, no pending flag, no turn. The reasoning
    // below about advancing before the turn still holds (at most one
    // attempt per due occurrence; a crash loses one firing, accepted).
    // Advanced BEFORE the turn runs, not after (Task 10's second fix, same
    // reasoning as `pending_delivery` immediately below): the guarantee is
    // "at most one attempt per due occurrence", and this occurrence stops
    // being due the moment this turn starts, not once it finishes.
    // Advancing only on success would mean a schedule whose turn keeps
    // hitting an internal error (not a *deny* -- every deny case above
    // already returned) re-fires on every single poll forever, which is
    // this very task's original wedge bug wearing a different coat. The
    // tradeoff: a crash between this line and `run_turn` completing loses
    // that one firing. Accepted -- the alternative is an unbounded retry
    // storm of paid LLM/Job cost, which is strictly worse than skipping one
    // occurrence.
    match kubeclaw_store::schedule::advance_next_fire_at(&deps.pool, row.id, &row.trigger, now)
        .await?
    {
        kubeclaw_store::schedule::ScheduleWrite::Applied => {}
        kubeclaw_store::schedule::ScheduleWrite::SkippedCancelled => {
            return Ok(FireOutcome::SkippedCancelled);
        }
        kubeclaw_store::schedule::ScheduleWrite::Missing => {
            anyhow::bail!("schedule {} vanished while firing", row.id.0);
        }
    }

    // Bind before `run_turn`'s first `send_*`: an originated turn never
    // passes through `channel::mod`'s `handle_inbound` (the only other
    // `bind_turn` caller), so without this call `send_end` below has no
    // `instance_id` to route through, `RouteOutcome::Delivered` could never
    // happen for a fired schedule, and `pending_delivery` would wedge
    // forever by a different path than the one this task fixes.
    deps.outbound
        .bind_turn(&ctx.turn_id.0, &row.channel_instance);

    // Fix A (final review round): records the turn_id -> schedule mapping
    // that `ConnectionRegistry`'s redelivery hook (wired in
    // `kubeclaw-coordinator`'s `run_server`) needs to clear
    // `pending_delivery` when a buffered result set below is later
    // redelivered on reconnect -- a transition the immediate
    // `RouteOutcome::Delivered` check further down can only ever catch for
    // a connection that was already live when this turn ran.
    kubeclaw_store::schedule::set_last_turn_id(&deps.pool, row.id, &ctx.turn_id.0).await?;

    // Marked pending BEFORE the turn runs, not after: the guarantee is "at
    // most one undelivered result", and the result becomes undelivered the
    // moment this turn starts producing one, not once it finishes.
    kubeclaw_store::schedule::set_pending_delivery(&deps.pool, row.id, true).await?;
    let route_outcome =
        crate::turn::run_turn(deps, ctx, Some(row.payload.clone()), Vec::new()).await?;

    // Cleared only on genuine delivery (M2a spec §6.3): `Buffered`,
    // `Deduped` and `UnknownInstance` all mean the terminal message has NOT
    // reached the channel yet, so the next firing must stay suppressed --
    // that suppression is exactly what stops a disconnected channel from
    // accruing LLM and Job cost nobody receives. This covers the failure
    // paths too: `run_turn` calls `send_end` on *every* exit, including a
    // turn that ended in error, so an errored turn that genuinely reached
    // the channel still clears the flag, and one that didn't still leaves
    // it set for the next poll to retry delivery against.
    if route_outcome == RouteOutcome::Delivered {
        kubeclaw_store::schedule::set_pending_delivery(&deps.pool, row.id, false).await?;
    }
    Ok(FireOutcome::Ran)
}

/// Writes an audit row directly into `authz_audit`
/// (`crates/store/migrations/0004_audit_quota.sql`) and marks the schedule
/// failed (first; if the schedule is cancelled nothing is written, G2 R6).
/// Used only for the deny cases that never call `authorize()`
/// (quota exceeded, deactivated principal, deleted channel instance, deleted
/// conversation) -- the two that do call `authorize()` (revoked grant,
/// narrowed ceiling) get their audit row from `SqlPolicyEngine` itself and
/// must not double-audit by also calling this. "Never a silent drop" (M2a
/// spec §6.2) applies to every deny case equally; it would be a real gap if
/// only the `authorize()`-routed cases were audited and the rest no longer
/// wrote anything the moment their checks moved out of the `authorize()`
/// call path.
async fn deny(deps: &TurnDeps, row: &ScheduleRow, reason: &str) -> anyhow::Result<FireOutcome> {
    use kubeclaw_store::schedule::ScheduleWrite;
    // Cancelled wins (G2 D3a): a cancelled schedule is neither failed nor
    // audited as a failure by the scheduler. The audit row is written after
    // the mark; if that INSERT fails the error is logged by
    // `fire_due_schedules` and the schedule stays failed (accepted, spec 5.3).
    if kubeclaw_store::schedule::mark_schedule_failed(&deps.pool, row.id, reason).await?
        == ScheduleWrite::SkippedCancelled
    {
        return Ok(FireOutcome::SkippedCancelled);
    }
    sqlx::query(
        r#"
        INSERT INTO authz_audit (principal, verb, resource, verdict, reason, created_at)
        VALUES ($1, 'invoke', $2, 'deny', $3, now())
        "#,
    )
    .bind(row.principal.0)
    .bind(format!("schedule:{}", row.id.0))
    .bind(reason)
    .execute(&deps.pool)
    .await?;

    Ok(FireOutcome::Denied(reason.to_string()))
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

    async fn call(
        &self,
        ctx: &TurnContext,
        arguments: serde_json::Value,
        _meta: crate::turn::tools::CallMeta,
    ) -> anyhow::Result<serde_json::Value> {
        handle_schedule_turn(&self.pool, ctx, arguments).await
    }
}
