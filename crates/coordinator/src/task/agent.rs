//! Background subagent runs (docs/specs/2026-11-21-v2-subagents.md 4.5, Q16, Q17, R1-R5, P3).
//!
//! `kubeclaw/start_agent` only creates the task row and a `pending` `agent_run` row (see `turn::agent::dispatch_background`). The agent
//! pass here, called FIRST by every task tick and by the scheduler's wake signal, claims the pending rows and `tokio::spawn`s each run.
//! It never awaits a run. A spawned run holds its `LiveTurnGuard` (so its delegations die with it), races the run loop against a
//! watcher that re-reads the task row and the principal every `poll_interval`, and completes the task through the ordinary
//! `complete_task` path, so delivery, `on_task_complete`, groups and `join_tasks` are the existing ones.

use super::store_result;
use super::background::{RegisterRefused, RunHandle, RunStopped, AGENT_ATTEMPT_TIMEOUT};
use crate::turn::agent::{effective_tools, nests, EffectiveRules, finish_preview, profile_from_snapshot, result_block, run_metrics, run_with, AgentAdmission, Background, ParkedOutcome, ResumeParked, RunOutcome, RunRowGuard};
use crate::turn::tools::visible_tool_list_with_agent_models;
use crate::turn::{TurnContext, TurnDeps, TurnKind};
use futures::FutureExt;
use kubeclaw_store::agent_run::{self, RunCounts, RunRow, RunStatus, StartedBy};
use kubeclaw_store::conversation::ConversationId;
use kubeclaw_store::task::{self, CompleteOutcome, TaskId, TaskStatus};
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

/// Runs claimed per statement; the pass repeats until none remain (one `Notify` permit coalesces many wakes, R1).
pub const CLAIM_BATCH: i64 = 20;
/// The first `n` characters of the task text in the start text and the task description.
pub const TASK_SUMMARY_CHARS: usize = 120;

/// The fixed refusals of the start (the capacity text is the spec's; the others mirror the background Job texts).
pub const AGENT_CAPACITY_TEXT: &str = "too many subagents are running; try later";
pub const AGENT_QUOTA_TEXT: &str = "subagent could not be started: quota exceeded for task_create";
/// The refusal of a subagent start past the per-user running-task limit.
pub fn agent_limit_text(limit: i64) -> String {
    format!("subagent could not be started: too many running background tasks (limit {limit})")
}
pub const AGENT_ANONYMOUS_TEXT: &str = "subagent could not be started: this identity may not start background tasks";
pub const AGENT_REGISTRATION_FAILED_TEXT: &str = "subagent could not be started";
/// What the task of a run whose owner stopped (a crash, a restart, a lost lease) completes with: lease recovery writes it (Q17).
pub const RESTART_TEXT: &str = "coordinator_restarted";
/// What the task of a run that could not even begin completes with.
pub const RUN_FAILED_TEXT: &str = "the subagent could not be run";
/// What a task-bound direct tool call ends with when the capability task it was bound to is no longer running, or its user is no longer
/// active (docs/specs/2027-01-01-v2-task-bound-tool-calls.md D3): at its start, on resume after an approval, or when its watcher sees it.
pub const BOUND_TASK_ENDED_TEXT: &str = "the task this call was bound to is no longer running";
/// A panic inside a run.
pub const RUN_PANIC_TEXT: &str = "the subagent stopped unexpectedly";

/// The task text as a single clean line: forbidden description characters become spaces, then the first 120 characters.
pub fn task_summary(task: &str) -> String {
    task.chars()
        .map(|c| if task::is_forbidden_description_char(c) { ' ' } else { c })
        .take(TASK_SUMMARY_CHARS)
        .collect::<String>()
        .trim()
        .to_string()
}

/// The task row's description: `subagent <profile>: <task, first 120 chars>` (at most 200 characters by construction).
pub fn agent_description(profile: &str, task: &str) -> String {
    let summary = task_summary(task);
    if summary.is_empty() {
        format!("subagent {profile}")
    } else {
        format!("subagent {profile}: {summary}")
    }
}

/// What the model reads the moment a background run starts (spec 4.5).
pub fn agent_started(task_id: &str, profile: &str, task: &str) -> String {
    format!("task {task_id} started: {}{}", agent_description(profile, task), super::JOIN_HINT)
}

/// Q8: the context of a background run: the row's conversation and principal, a FRESH turn id (registered in `LiveTurns` only), an origin
/// that is not direct (so no per-user service credential is ever minted) and no native identity. `kind = AgentRun`.
///
/// N3: `nest` (whether the run is offered `run_agent`) is computed by the caller from the profile snapshot and the CURRENT maximum depth;
/// the run's own depth is the row's.
pub(crate) fn background_context(row: &RunRow, nest: bool, scope_task: Option<Uuid>, budget_root: Option<Uuid>) -> TurnContext {
    TurnContext {
        started_via: row.started_via.as_deref().map(Arc::from),
        kind: TurnKind::AgentRun { run: row.id, user_present: false, depth: row.run_depth, nest, scope_task, budget_root },
        native_identity: None,
        native_message_id: None,
        origin: crate::secrets::resolve::TurnOrigin::not_direct(),
        conversation: ConversationId(row.conversation_id),
        principal: PrincipalId(row.principal),
        channel_instance: row.channel_instance_id.clone(),
        conversation_ref: row.conversation_ref.clone(),
        turn_id: crate::TurnId(Uuid::new_v4().to_string()),
    }
}

/// The task the run's task-scoped resources belong to (the parent task of a child run, else its own task) and the root of its budgeted
/// task tree (that scope task when it carries a ceiling), resolved once per execution in ONE read. A store error or a vanished task is
/// logged and gives `None`.
///
/// A failure here ENDS the run (the caller fails it): the run's task may carry a target scope that its calls must then keep, and a
/// context without a scope task reads as unscoped (docs/specs/2026-12-24-v2-task-target-scope.md), so continuing would fail open.
/// The same holds for the budget root: a context without it would escape the ceiling, so it is never built with `None` on an error.
async fn resolve_scope_task(deps: &TurnDeps, run: Uuid, task_id: TaskId) -> Option<(Uuid, Option<Uuid>)> {
    match kubeclaw_store::task_budget::scope_and_budget_root_of(&deps.pool, task_id.0).await {
        Ok(Some(found)) => Some(found),
        Ok(None) => {
            tracing::warn!(run = %run, task = %task_id.0, "a background run's task is gone: the run is ended");
            None
        }
        Err(error) => {
            tracing::error!(?error, run = %run, task = %task_id.0, "resolving a background run's scope task failed: the run is ended");
            None
        }
    }
}

/// The run's turn context, or `None` after ending the run as failed: a run whose scope task cannot be resolved must not go on (see
/// [`resolve_scope_task`]), nor a task-bound direct tool call whose bound task stopped or whose subject is no longer active (a pending call
/// claimed late, a parked call resumed after its approval); a store error on that read ends it too (fail closed).
async fn run_context_or_end(deps: &TurnDeps, row: &RunRow, nest: bool, (owner, task_id): (Uuid, TaskId), guard: &mut RunRowGuard) -> Option<TurnContext> {
    if let Some((bound, subject)) = row.binding() {
        let text = match task::task_live_and_principal_active(&deps.pool, TaskId(bound), PrincipalId(subject)).await {
            Ok(true) => None,
            Ok(false) => Some(BOUND_TASK_ENDED_TEXT),
            Err(error) => {
                tracing::error!(?error, run = %row.id, "reading the bound task of a direct tool call failed: the run is ended");
                Some(RUN_FAILED_TEXT)
            }
        };
        if let Some(text) = text {
            end_failed(deps, row.id, owner, task_id, &row.profile, text, guard).await;
            return None;
        }
    }
    match resolve_scope_task(deps, row.id, task_id).await {
        Some((scope_task, budget_root)) => Some(background_context(row, nest, Some(scope_task), budget_root)),
        None => {
            end_failed(deps, row.id, owner, task_id, &row.profile, RUN_FAILED_TEXT, guard).await;
            None
        }
    }
}

/// Whether a restarted run counts as scoped: its task row carries a target scope, or the lookup failed (a restart only narrows).
async fn restart_scoped(deps: &TurnDeps, ctx: &TurnContext) -> bool {
    match crate::turn::scope::scope_claim_for(deps, ctx).await {
        crate::turn::scope::ScopeLookup::Claim(claim) => crate::turn::scope::is_scoped(&claim),
        crate::turn::scope::ScopeLookup::Failed => true,
    }
}

/// The `started_by` metric label of a stored `agent_run.started_by` (the column's CHECK keeps it to a known value).
fn started_by_label(started_by: &str) -> &'static str {
    StartedBy::ALL.iter().map(|s| s.as_str()).find(|s| *s == started_by).unwrap_or(StartedBy::Model.as_str())
}

fn mode_label(mode: &str) -> &'static str {
    if mode == "foreground" {
        "foreground"
    } else {
        "background"
    }
}

/// Recovery claims at most this many expired rows per pass (and the sweep as many tasks).
const RECOVERY_LIMIT: i64 = 20;
/// Timeouts or errors after which recovery and the task sweep stop for the pass (see `recover_dead_runs`).
const RECOVERY_MAX_FAILURES: usize = 3;
/// What the task of a run whose result was lost completes with (L6 sweep, a row that did not end by recovery).
pub const RESULT_LOST_TEXT: &str = "the subagent's result was lost";

/// The agent pass of a task tick, run by EVERY process on every tick: recovers the runs whose owner stopped (lease lapsed), sweeps
/// the tasks left running under an ended run, finishes pending rows whose task has ended, then claims pending rows in batches and spawns
/// each. Returns how many runs it started. It only claims and spawns: a run never blocks it. There is no startup reconcile: a run is
/// failed only when its lease lapsed, so a second process never fails another's live runs (spec L1, L6).
pub async fn start_pending(deps: &Arc<TurnDeps>) -> anyhow::Result<usize> {
    // Held to the end of the pass: `shutdown_agents` waits for it before its final lease release (a claim cannot commit after it).
    let _pass = deps.background.agent_pass_gate().await;
    if deps.background.is_stopping() {
        return Ok(0);
    }
    if let Err(error) = recover_dead_runs(deps).await {
        tracing::error!(?error, "recovering the subagent runs of a stopped process failed; the next pass tries again");
    }
    // A task that ended under a pending or WAITING run ends the run and, in the same transaction, cancels its parked request. This also
    // covers a park whose transaction committed but whose caller saw an error (the attempt timeout firing after the commit ended the TASK
    // failed): the row is left `waiting` with a pending request, and the task's end is what reaches them here.
    let (ended, cancelled_requests) = agent_run::finish_pending_of_ended_tasks_detailed(&deps.pool).await?;
    for row in ended {
        let status = RunStatus::parse(&row.status).unwrap_or(RunStatus::Cancelled);
        run_metrics::record_run(&row.profile, mode_label(&row.mode), status.as_str(), started_by_label(&row.started_by), 0, 0, 0);
    }
    for id in cancelled_requests {
        crate::turn::approval_row::announce_parked_resolution(&deps.pool, &deps.turn_control, id, "cancelled").await;
    }
    // Parked requests past `expires_at` expire (their run goes back to `pending` and is claimed below, in this very pass); orphans are
    // cancelled. Each is announced and counted once, by the transaction that resolved it.
    match kubeclaw_store::approval_request::expire_parked_detailed(&deps.pool, RECOVERY_LIMIT).await {
        Ok((resolved, errors)) => {
            if errors > 0 {
                tracing::error!(errors, "some parked approvals failed to resolve and were skipped; the rest of the batch was resolved");
            }
            for (id, state) in resolved {
                let outcome = if state == "expired" { "expired" } else { "cancelled" };
                crate::turn::approval_row::announce_parked_resolution(&deps.pool, &deps.turn_control, id, outcome).await;
            }
        }
        Err(error) => tracing::error!(?error, "expiring parked approvals failed; the next pass tries again"),
    }
    // T3 backstop: transcript rows of runs that ended more than one lease ago (only a path that forgot its own delete leaves any).
    if let Err(error) = agent_run::sweep_ended_transcripts(&deps.pool, deps.background.agent_lease()).await {
        tracing::warn!(?error, "sweeping the transcripts of ended subagent runs failed; the next pass tries again");
    }
    let (owner, lease) = (deps.background.instance_id(), deps.background.agent_lease());
    let mut started = 0;
    // The runs this pass handed back (an older execution of each is still alive here): never claimed again by this pass, which would
    // only be refused and handed back again for as long as that execution lives.
    let mut handed_back: Vec<Uuid> = Vec::new();
    loop {
        // Taken BEFORE the statement: the lease the claim grants runs from the statement's `now()`, which is no earlier than this.
        if deps.background.is_stopping() {
            return Ok(started);
        }
        let claimed_at = tokio::time::Instant::now();
        let rows = agent_run::claim_pending_excluding(&deps.pool, CLAIM_BATCH, owner, lease, &handed_back).await?;
        if rows.is_empty() {
            return Ok(started);
        }
        for row in rows {
            match spawn_run(deps, row, claimed_at) {
                Spawn::Started => started += 1,
                Spawn::NotStarted => {}
                Spawn::Refused { id, execution } => {
                    hand_back(deps, id, owner, execution).await;
                    handed_back.push(id);
                }
            }
        }
    }
}

/// L6 recovery, in order: (1) ONE statement ends up to `RECOVERY_LIMIT` expired `running` rows `failed` and returns them (the only place
/// their metrics are recorded, once each); (2) AFTER that committed, separate statements complete the task of each recovered background
/// row with `coordinator_restarted` (lock order task -> agent_run: the row transaction never holds a task); (3) the state-keyed sweep
/// completes the task of any ended background row older than one lease whose task is still `running` (a crash between the two writes, or
/// a single attempt that failed: steps 2 and 3 make ONE attempt per row, no backoff, and stop for the pass after `RECOVERY_MAX_FAILURES` timeouts or errors, so a failing database cannot stall the pass for more than a few attempts while one row that keeps failing cannot starve the rows behind it), with `coordinator_restarted` for a recovered row and `RESULT_LOST_TEXT` otherwise. `AlreadyCompleted` and
/// `NotRunning` are fine everywhere: the deadline sweeper remains the backstop.
async fn recover_dead_runs(deps: &Arc<TurnDeps>) -> anyhow::Result<()> {
    let agent_run::Recovered { requeued, failed: recovered } = agent_run::recover_expired(&deps.pool, RECOVERY_LIMIT, deps.background.agent_max_resumes()).await?;
    // T6: a requeued row is not a run end (no `kubeclaw_agent_runs_total`) and its task is NOT completed; it goes back to the claim.
    for row in &requeued {
        run_metrics::record_resume(&row.profile);
        tracing::warn!(run = %row.id, mode = %row.mode, resume_count = row.resume_count, "a subagent run whose owner stopped was re-queued");
    }
    for row in &recovered {
        run_metrics::record_run(&row.profile, mode_label(&row.mode), "failed", started_by_label(&row.started_by), 0, row.input_tokens, row.output_tokens);
        tracing::warn!(run = %row.id, mode = %row.mode, "a subagent run whose owner stopped was recovered (failed)");
    }
    // A timeout or database error usually means the database is unwell, so the rest of this pass would only repeat it up to
    // `RECOVERY_LIMIT` times at `AGENT_ATTEMPT_TIMEOUT` each. After `RECOVERY_MAX_FAILURES` failures the pass stops; the next pass's
    // sweep retries the rest. Allowing more than one failure keeps a single row that keeps failing from starving the rows behind it.
    let mut failures = 0usize;
    for row in recovered.iter().filter(|r| r.mode == "background") {
        let Some(task_id) = row.task_id else { continue };
        if complete_task_once(deps, &row.profile, row.id, RESTART_TEXT).await.is_none() {
            failures += 1;
            tracing::error!(run = %row.id, task = %task_id, "could not complete the task of a recovered subagent run; the sweep retries it");
            if failures >= RECOVERY_MAX_FAILURES {
                tracing::error!("subagent recovery stopped for this pass after repeated failures");
                return Ok(());
            }
        }
    }
    for open in agent_run::ended_runs_with_running_task(&deps.pool, deps.background.agent_lease(), RECOVERY_LIMIT).await? {
        let text = if open.recovered { RESTART_TEXT } else { RESULT_LOST_TEXT };
        match complete_task_once(deps, &open.profile, open.run_id, text).await {
            Some(CompleteOutcome::Completed(_)) => tracing::warn!(run = %open.run_id, task = %open.task_id, "the task left running under an ended subagent run was completed by the sweep"),
            Some(_) => {}
            None => {
                // Same reasoning as above: the failures of the whole pass are counted together.
                failures += 1;
                tracing::error!(run = %open.run_id, task = %open.task_id, "the sweep could not complete a task left running; the next pass retries");
                if failures >= RECOVERY_MAX_FAILURES {
                    tracing::error!("the subagent task sweep stopped for this pass after repeated failures");
                    break;
                }
            }
        }
    }
    Ok(())
}

/// Hands a duplicate claim back to `pending` (owner and lease cleared; conditional on this owner and execution), before the pass goes on:
/// when the pass ends the row is `pending` again. A failure leaves the row `running` and owned, which the lease expiry recovers as before.
async fn hand_back(deps: &TurnDeps, id: Uuid, owner: Uuid, execution: i32) {
    if let Err(error) = agent_run::unclaim(&deps.pool, id, owner, execution).await {
        tracing::warn!(?error, run = %id, "handing a duplicate claim back failed; the lease expiry recovers the run");
    }
}

/// What [`spawn_run`] did with a claimed row.
enum Spawn {
    /// The run was spawned.
    Started,
    /// Nothing runs and nothing is to be handed back (the task is gone, or the process is shutting down).
    NotStarted,
    /// An older execution of the run is still alive in this process: the caller hands the claim back.
    Refused { id: Uuid, execution: i32 },
}

/// Registers the run in the in-flight set and spawns it. A panic is caught and ends the run failed.
fn spawn_run(deps: &Arc<TurnDeps>, row: RunRow, claimed_at: tokio::time::Instant) -> Spawn {
    let owner = deps.background.instance_id();
    let Some(task_id) = row.task_id.map(TaskId) else {
        // A claimed row always has its task (the claim joins it); a SET NULL since then means the task was erased.
        let (pool, id, execution) = (deps.pool.clone(), row.id, row.execution);
        tokio::spawn(async move {
            let _ = agent_run::finish_pooled(&pool, id, owner, execution, RunStatus::Cancelled, &RunCounts::default(), "the task of this run no longer exists").await;
        });
        return Spawn::NotStarted;
    };
    // T14 belt: an older execution of this run still alive in this process (a frozen process whose lease lapsed, recovered and re-claimed
    // by this same instance) holds the task's in-flight slot and the run registry. Both registrations refuse atomically (neither
    // overwrites), and a refusal ends nothing: ending the row here would fail the NEW claim. The caller hands the claim back instead
    // (`pending`, no owner, no lease) and skips the row for the rest of its pass, so the next pass takes the row; the old execution is
    // fenced by its next execution-conditional write. The window is real: a self-refused park leaves the row `pending` while its execution is still winding down, and a fast approval
    // decision after a normal park does the same.
    let Some(inflight) = deps.background.register_agent(task_id) else {
        tracing::warn!(run = %row.id, task = %task_id.0, execution = row.execution, "a claimed subagent run was refused as a duplicate: an older execution of it is still in flight in this process; the claim is handed back");
        return Spawn::Refused { id: row.id, execution: row.execution };
    };
    // L5: the stop handle and the lease clock of this run; registered here, before the spawn, so a heartbeat in between sees it. Refused
    // once the process is shutting down: the row stays `running` and owned, `shutdown_agents` releases its lease and the next process
    // recovers it.
    let stop = match deps.background.try_register_run(row.id, claimed_at) {
        Ok(stop) => stop,
        Err(RegisterRefused::Stopping) => {
            tracing::warn!(run = %row.id, "a claimed subagent run was not started: the process is shutting down; its lease is released with the rest");
            return Spawn::NotStarted;
        }
        Err(RegisterRefused::Present) => {
            tracing::warn!(run = %row.id, task = %task_id.0, execution = row.execution, "a claimed subagent run was refused as a duplicate: an older execution of it is still registered; the claim is handed back");
            return Spawn::Refused { id: row.id, execution: row.execution };
        }
    };
    let deps = deps.clone();
    tokio::spawn(async move {
        let (run_id, profile) = (row.id, row.profile.clone());
        let mut guard = RunRowGuard::new(&deps.pool, run_id, owner, &profile, "background", started_by_label(&row.started_by), row.execution);
        let ran = AssertUnwindSafe(execute(&deps, row, owner, task_id, &mut guard, stop)).catch_unwind().await;
        if let Err(panic) = ran {
            tracing::error!(task = %task_id.0, run = %run_id, panic = %crate::panic_message(&*panic), "PANIC in a background subagent run -- recovered; the run ends failed");
            end_failed(&deps, run_id, owner, task_id, &profile, RUN_PANIC_TEXT, &mut guard).await;
        }
        drop(guard);
        drop(inflight); // after the final writes: nothing can see "not in flight, still running" mid-finish
    });
    Spawn::Started
}

/// How a watched run ended.
enum Ended {
    Done(Box<RunOutcome>),
    /// The run's batch parked on an approval; `outcome.parked` holds what the park transaction writes. Nothing was written yet.
    Parked(Box<RunOutcome>),
    /// The task row ended (cancel, deadline, conversation deleted) or the principal was disabled: the run future was dropped.
    Stopped,
    /// The lease machinery stopped the run (L5): fenced, shutting down, or no heartbeat confirmed in time. The run future was dropped.
    Lease(RunStopped),
}

/// Returns once, at a poll (`poll_interval`), the task row is no longer running (or is past its deadline) or the principal is not
/// active, or (a task-bound direct tool call, `bound = Some((task, subject))`) the bound task is no longer running or its subject is not
/// active: ONE query per poll. A database error decides nothing (the run goes on; it is retried next poll).
async fn watch(deps: &TurnDeps, task_id: TaskId, principal: PrincipalId, bound: Option<(Uuid, Uuid)>) {
    loop {
        tokio::time::sleep(deps.background.config.poll_interval).await;
        match task::bound_call_live(&deps.pool, task_id, principal, bound).await {
            Ok(false) => return,
            Ok(true) => {}
            Err(error) => tracing::warn!(?error, task = %task_id.0, "reading a background subagent's task row failed; retrying"),
        }
    }
}

/// The ending of a run whose task row ended under it: `timed_out` when the row says so (or is running past its deadline), else `cancelled`.
async fn stopped_status(deps: &TurnDeps, task_id: TaskId) -> RunStatus {
    match task::get_task(&deps.pool, task_id).await {
        Ok(Some(t)) if t.status == TaskStatus::TimedOut || (t.status == TaskStatus::Running && t.deadline_at <= chrono::Utc::now()) => RunStatus::TimedOut,
        _ => RunStatus::Cancelled,
    }
}

/// The chain depth a background run registers its live turn with: its row's depth (the depth of the turn that started it), saturating.
fn run_live_depth(row: &RunRow) -> u32 {
    u32::try_from(row.chain_depth).unwrap_or(0)
}

/// The run's `parked_call` with how its request was decided, and its declined (`denied` / `expired`) requests. A request that
/// is gone, still pending (a claim never happens then) or `cancelled` reads as a refusal: the call is never run on anything but an
/// `approved` request.
async fn load_resume_approvals(deps: &TurnDeps, row: &RunRow) -> anyhow::Result<(Option<ResumeParked>, Vec<kubeclaw_store::approval_request::DeclinedRequest>)> {
    use kubeclaw_store::approval_request;
    let declined = approval_request::declined_of_run(&deps.pool, row.id).await?;
    let Some(call) = agent_run::parked_call_of(&deps.pool, row.id).await? else {
        return Ok((None, declined));
    };
    let text = |k: &str| call.get(k).and_then(Value::as_str).map(str::to_string);
    let (Some(id), Some(tool_use_id), Some(tool), Some(digest)) = (text("approval_id").and_then(|s| Uuid::parse_str(&s).ok()), text("tool_use_id"), text("tool"), text("arguments_sha256")) else {
        anyhow::bail!("the stored parked_call of run {} is malformed", row.id);
    };
    let request = approval_request::get(&deps.pool, id).await?;
    // The call is dispatched only on a request that is THIS run's, for THIS principal, tool and digest. Any disagreement between the
    // stored `parked_call` and the request row fails closed: a refusal result (which also clears `parked_call`), never the call. Logged
    // without content (ids and which field only).
    let consistent = request.as_ref().map(|r| {
        let checks = [
            ("agent_run_id", r.agent_run_id == Some(row.id)),
            ("arguments_sha256", r.arguments_sha256 == digest),
            ("principal", r.principal == row.principal),
            ("tool", r.tool == tool),
        ];
        checks.iter().filter(|(_, ok)| !ok).map(|(f, _)| *f).collect::<Vec<_>>()
    });
    if let Some(bad) = consistent.as_ref().filter(|b| !b.is_empty()) {
        tracing::error!(run = %row.id, approval = %id, fields = ?bad, "a parked call disagrees with its approval request; refusing it");
    }
    let mismatch = consistent.is_some_and(|b| !b.is_empty());
    let decision = match request.as_ref().map(|r| (r.state.as_str(), r.resolution.as_deref())) {
        _ if mismatch => ParkedOutcome::Refused(crate::turn::approval::Refusal::Inconsistent),
        Some(("approved", _)) => ParkedOutcome::Approved,
        Some((state, resolution)) => ParkedOutcome::Refused(crate::turn::approval::Refusal::of_decided(state, resolution)),
        None => ParkedOutcome::Refused(crate::turn::approval::Refusal::Expired),
    };
    let pre_approval = crate::turn::PreApproval { tool, arguments_sha256: digest, reasons: call.get("reasons").cloned().unwrap_or(Value::Null), rewritten_by: text("rewritten_by") };
    Ok((Some(ResumeParked { approval_id: id, tool_use_id, pre_approval, decision }), declined))
}

/// Whether the run was started by a capability, from the stored `agent_run.started_by` (never the manifest or the request): the gate
/// pre-check and the sibling load apply to such runs only.
fn started_by_capability(row: &RunRow) -> bool {
    row.started_by == StartedBy::Capability.as_str()
}

/// C7 (i): the parked call and declined set of `load_resume_approvals`, plus (for a capability run only) the denials of its sibling
/// runs under the same parent task. A load error ends the run, as for the run's own.
async fn load_background_approvals(deps: &TurnDeps, row: &RunRow) -> anyhow::Result<(Option<ResumeParked>, Vec<kubeclaw_store::approval_request::DeclinedRequest>, Vec<kubeclaw_store::approval_request::DeclinedRequest>)> {
    let (parked, declined) = load_resume_approvals(deps, row).await?;
    let siblings = if started_by_capability(row) { kubeclaw_store::approval_request::sibling_denied_of_run(&deps.pool, row.id).await? } else { Vec::new() };
    Ok((parked, declined, siblings))
}

/// HA R11 decision 11: the activity entry id of a run is a fresh random turn id no `turn` row holds, so the run row records it for the
/// activity routes of the other replicas to find this one. Written in both modes and for background and capability-started runs; a stale
/// execution or a lost lease leaves it unwritten.
pub(crate) async fn record_activity_turn_id(pool: &sqlx::PgPool, run: Uuid, owner: Uuid, execution: i32, entry_id: &str) {
    match agent_run::set_activity_turn_id(pool, run, owner, i64::from(execution), entry_id).await {
        Ok(true) => {}
        Ok(false) => tracing::debug!(run = %run, "the run no longer holds its execution; its activity owner is not recorded"),
        Err(error) => tracing::warn!(?error, run = %run, "recording the activity entry id of a subagent run failed"),
    }
}

/// The run's own activity entry (key: this execution's turn id) with its id recorded on the run row ([`record_activity_turn_id`]).
async fn open_recorded_run_entry(deps: &TurnDeps, ctx: &TurnContext, row: &RunRow, owner: Uuid, label: crate::activity::RunLabel) -> crate::activity::RunEntry {
    let entry = crate::activity::open_run_entry(deps, ctx, ctx.turn_id.0.clone(), &row.parent_turn_id, label).await;
    record_activity_turn_id(&deps.pool, row.id, owner, row.execution, &ctx.turn_id.0).await;
    entry
}

/// One run, from claim to its last write. Every exit drops the `LiveTurnGuard` (the run's delegations die with it).
async fn execute(deps: &Arc<TurnDeps>, row: RunRow, owner: Uuid, task_id: TaskId, guard: &mut RunRowGuard, mut stop: RunHandle) {
    // T7: the shared counters start from the row (a resumed run's earlier executions), BEFORE anything can finish the row: every ending
    // writes these, and `finish` must never write smaller counters than the row holds.
    let base = RunCounts { iterations: row.iterations, tool_calls: row.tool_calls, model_calls: row.model_calls, input_tokens: row.input_tokens, output_tokens: row.output_tokens };
    *guard.counts().lock().unwrap_or_else(|p| p.into_inner()) = base;
    // N3: the snapshot is parsed BEFORE the context is built (`nest` needs the profile and the current maximum), and `nest` is recomputed
    // at every start, so lowering `KUBECLAW_AGENT_MAX_RUN_DEPTH` narrows a resumed run.
    let Some(profile) = profile_from_snapshot(&row.profile_snapshot) else {
        tracing::error!(run = %row.id, "a background subagent run's profile snapshot is unreadable");
        return end_failed(deps, row.id, owner, task_id, &row.profile, RUN_FAILED_TEXT, guard).await;
    };
    // Only a model-started run nests (a capability's has `started_via`, an API run has neither and must not satisfy the old test).
    let nest = nests(&profile.tools, row.started_by == "model", row.run_depth, deps.turn_control.agent_run_limits().max_run_depth);
    let Some(ctx) = run_context_or_end(deps, &row, nest, (owner, task_id), guard).await else { return };
    let _live = match deps.live_turns.register(&ctx.turn_id.0, ctx.principal, run_live_depth(&row), deps.turn_control.tool_concurrency()) {
        Ok(g) => g,
        Err(_) => {
            tracing::error!(run = %row.id, "a fresh background turn id was already live");
            return end_failed(deps, row.id, owner, task_id, &row.profile, RUN_FAILED_TEXT, guard).await;
        }
    };
    // The run's own activity entry (spec 4.2): a fresh key (this execution's turn id), the starting turn as its parent. A resumed execution
    // opens another one. Dropped without `end` it closes as cancelled; the failure paths below end it `failed`.
    let label = crate::activity::RunLabel { id: row.id, profile: row.profile.clone(), mode: "background".to_string() };
    let act = open_recorded_run_entry(deps, &ctx, &row, owner, label).await;
    let live = match task::running_task(&deps.pool, task_id).await {
        Ok(Some(t)) => t,
        Ok(None) => {
            // Ended between the claim and now (a sweep, a cancel): nothing to complete.
            let status = stopped_status(deps, task_id).await;
            act.end(status, &guard.current_counts());
            return end_stopped(deps, row.id, owner, status, guard).await;
        }
        Err(error) => {
            tracing::error!(?error, run = %row.id, "reading a background subagent's task row failed");
            act.end(RunStatus::Failed, &guard.current_counts());
            return end_failed(deps, row.id, owner, task_id, &row.profile, RUN_FAILED_TEXT, guard).await;
        }
    };
    // The tool list is re-evaluated for THIS context now, then narrowed to the names stored at admission and to what the profile
    // snapshot still selects: a tool removed or no longer authorized since admission is absent; nothing is ever added.
    let visible = match visible_tool_list_with_agent_models(
        &deps.pool,
        deps.policy.as_ref(),
        &ctx,
        &deps.builtins,
        deps.capabilities.as_ref(),
        deps.keyring.as_ref(),
        deps.capability_token_ttl,
        &deps.health,
        None,
        // The restart re-lists with the reachability decided at admission, never a fresh one: it only narrows.
        Some(crate::turn::sandbox::SandboxOffer { enabled: deps.turn_control.sandbox_exec(), warm: deps.turn_control.sandbox_warm(), exports: deps.turn_control.exports().is_some(), approval_reachable: row.approval_reachable, jobs: deps.jobs.as_ref(), volumes: crate::turn::volume::available(deps), scope_task: None }),
    )
    .await
    {
        Ok(v) => v.tools,
        Err(error) => {
            tracing::error!(?error, run = %row.id, "listing the tools of a background subagent run failed");
            act.end(RunStatus::Failed, &guard.current_counts());
            return end_failed(deps, row.id, owner, task_id, &row.profile, RUN_FAILED_TEXT, guard).await;
        }
    };
    let stored: Vec<&str> = row.effective_tools.as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    // Re-evaluated with the stored `approval_reachable` (decided ONCE at admission, never recomputed) and narrowed to the stored names,
    // so a restart can only drop tools, never add a gated one a user-less start did not store.
    let effective: Vec<String> = effective_tools(&visible, deps.jobs.as_ref(), &profile, EffectiveRules { approval_reachable: row.approval_reachable, nest, inline_background: true, scoped: restart_scoped(deps, &ctx).await }).into_iter().filter(|n| stored.contains(&n.as_str())).collect();
    let remaining = (live.deadline_at - chrono::Utc::now()).to_std().unwrap_or(Duration::ZERO);
    let deadline = tokio::time::Instant::now() + remaining;
    // A stored value that does not parse is never run without its attachments: fail the run with the fixed internal text.
    let attachments = match serde_json::from_value(row.attachments.clone()) {
        Ok(a) => a,
        Err(error) => {
            tracing::error!(?error, run = %row.id, "the stored attachments of a background subagent run are unreadable: run failed");
            act.end(RunStatus::Failed, &guard.current_counts());
            return end_failed(deps, row.id, owner, task_id, &row.profile, RUN_FAILED_TEXT, guard).await;
        }
    };
    // T7: the stored summary and rows (none on a first start). A transcript that cannot be read is never replaced by a fresh start: the
    // stored rows would collide with the new ones and the model would lose its history.
    let (summary, through, stored_rows) = match agent_run::load_transcript(&deps.pool, row.id).await {
        Ok(t) => t,
        Err(error) => {
            tracing::error!(?error, run = %row.id, "loading a background subagent run's transcript failed");
            act.end(RunStatus::Failed, &guard.current_counts());
            return end_failed(deps, row.id, owner, task_id, &row.profile, RUN_FAILED_TEXT, guard).await;
        }
    };
    // The parked call this execution answers (if any) and the requests this run has had declined. Neither is ever guessed: a
    // store error ends the run, as an unreadable transcript does.
    let (parked, declined, siblings) = match load_background_approvals(deps, &row).await {
        Ok(v) => v,
        Err(error) => {
            tracing::error!(?error, run = %row.id, "loading a background subagent run's parked call failed");
            act.end(RunStatus::Failed, &guard.current_counts());
            return end_failed(deps, row.id, owner, task_id, &row.profile, RUN_FAILED_TEXT, guard).await;
        }
    };
    let mut bg = Background { execution: row.execution, base, compactions: row.compactions, summary, through, rows: stored_rows, approvals: row.approvals, approval_reachable: row.approval_reachable, parked, declined, siblings, started_by_capability: started_by_capability(&row) };
    let adm = AgentAdmission {
        owner,
        run_id: row.id,
        profile,
        effective,
        task: row.task_text.clone(),
        deadline: None,
        guard: None,
        tool_use_id: row.parent_tool_use_id.clone(),
        attachments,
        run_depth: row.run_depth,
    };
    // D6: the guard owns the counters, so the watcher's stop path and a dropped future finish the row with what the run spent.
    let counts = guard.counts();
    let ended = tokio::select! {
        outcome = run_with(deps, &ctx, &visible, &adm, deadline, &counts, Some(&mut bg), act.tap()) => {
            if outcome.fenced {
                Ended::Lease(RunStopped::Fenced)
            } else if outcome.parked.is_some() {
                Ended::Parked(Box::new(outcome))
            } else {
                Ended::Done(Box::new(outcome))
            }
        }
        () = watch(deps, task_id, ctx.principal, row.binding()) => Ended::Stopped,
        why = stop.stopped() => Ended::Lease(why),
    };
    // The run stays registered (so the heartbeat keeps renewing its row) until its final write returned: `complete_run` retries for up to
    // about 13.75 s, longer than the 2/3 of a 15 s lease (10 s) that may remain after the last renewal. A fencing cancel that arrives meanwhile is
    // harmless (nothing awaits `stop` any more, and every write is owner-conditional); `finishing` tells the heartbeat not to log the
    // row, once it is ended, as lost.
    stop.finishing();
    match ended {
        // Fenced (another process recovered the row and owns the task's ending), shutting down (the next process recovers it) or its
        // lease heartbeat lost (the run stopped itself): this process writes nothing more, so the guard is settled without a write or a
        // count. A lost-heartbeat row stays `running` with its transcript and is deregistered below, so it lapses and lease recovery
        // decides: it re-queues the run when eligible, else fails the row and completes the task with the restart text.
        Ended::Lease(why @ (RunStopped::Fenced | RunStopped::Shutdown | RunStopped::LeaseLost)) => {
            tracing::warn!(run = %row.id, task = %task_id.0, ?why, "a background subagent run was stopped; it writes nothing more");
            act.end(RunStatus::Cancelled, &guard.current_counts());
            guard.settle(false, "", 0, 0, 0);
        }
        // Stopped: the run future (and the trail holding its inner notices) was dropped, so they are lost (see the Done arm).
        Ended::Stopped => end_watched_stop(deps, &row, owner, task_id, act, guard).await,
        Ended::Parked(mut outcome) => {
            let counts = outcome.counts;
            // The pending approval is announced inside `park`, into this entry (the run is registered): the entry ends after it (E6).
            match park(deps, &row, owner, task_id, &ctx, &adm.profile.name, live.deadline_at, &mut outcome, guard).await {
                None => act.wait(&counts),
                Some(status) => act.end(status, &counts),
            }
        }
        Ended::Done(mut outcome) => {
            // D7 (documented limit): a run that is watcher-stopped, panics or is dropped never reaches this arm, and its inner notices are
            // lost with the future (the trail lives inside it). Only a run that ends normally enqueues them.
            // D7: the run's guard notices go out under its own (unique) turn id; no End exists for a background run to precede (documented).
            let buffer = crate::turn::notice::NoticeBuffer::default();
            for n in std::mem::take(&mut outcome.notices) {
                buffer.add_at(n, (0, 0));
            }
            crate::turn::notice::enqueue_buffered(deps, &ctx, &buffer).await;
            let mut block = result_block(row.id, &adm.profile.name, &outcome);
            // A5: only a run that ended `completed` carries deliveries (the run drops them otherwise).
            let deliveries = std::mem::take(&mut outcome.deliveries);
            if outcome.status == RunStatus::Completed && !deliveries.is_empty() {
                append_files(&mut block, &deliveries, crate::turn::rich::MAX_RESULT_DECODED_BYTES);
            }
            // Free the forwarded files as soon as their content is built, and MOVE the content out of the block (no second copy of up to 10 MiB).
            drop(deliveries);
            let is_error = block.get("isError").and_then(Value::as_bool).unwrap_or(true);
            let content = block.get_mut("content").map_or_else(|| json!([]), std::mem::take);
            drop(block);
            // The output rules scan the result HERE, before the transaction opens: the scan never holds a row lock, and the retries of
            // `complete_run` reuse this one pass. A scan that cannot run stores nothing: the guard stays armed and the sweep completes the task.
            let writer = start_agent_writer(&adm.profile.name, row.id);
            let prepared = store_result::prepare(deps.turn_control.output_rules(), &writer, &content, is_error).await;
            drop(content);
            // L6: the row decides. One transaction: lock the task, finish the row (the run's own ending if the task is still running and
            // inside its deadline, else `stopped_status`), and only if that wrote, complete the task. A fenced owner writes nothing.
            let ending = Ending { status: outcome.status, counts: &outcome.counts, preview: finish_preview(&outcome) };
            let millis = u64::try_from(guard.elapsed().as_millis()).unwrap_or(u64::MAX);
            // Every attempt errored (`false`): the guard stays armed and its drop closes the row; the state-keyed sweep completes the task.
            let completion = match &prepared {
                Ok(prepared) => {
                    let end = RunEnd { task_id, profile: &adm.profile.name, run_id: row.id, owner, execution: row.execution, ending: &ending, prepared };
                    complete_run(deps, &end).await
                }
                Err(error) => {
                    tracing::error!(?error, run = %row.id, task = %task_id.0, "filtering a background subagent's result failed; nothing was stored");
                    Completion::Errored
                }
            };
            // The row decides (L6): a task that ended meanwhile gives the run its `stopped_status`; a fenced owner wrote nothing.
            let status = match &completion {
                Completion::Wrote(status) => *status,
                Completion::Fenced => RunStatus::Cancelled,
                Completion::Errored => outcome.status,
            };
            act.end(status, &outcome.counts);
            completion.settle(guard, millis, outcome.counts.input_tokens, outcome.counts.output_tokens);
        }
    }
    // Deregister only now, after the final writes: a run that is still writing is a live run.
    drop(stop);
}

/// The capability a run was started by, for the parked-approval notice: only a `capability:<name>` via whose name passes the
/// capability-name check; anything else (a model-started or API run, a malformed value) is `None` and the notice is unchanged.
fn notice_capability(started_via: Option<&str>) -> Option<&str> {
    started_via?.strip_prefix("capability:").filter(|name| crate::agent_names::valid_capability_name(name))
}

/// The predicate of `park_run`'s sibling-denial check: a stored denial matches when its `ApprovalKey` equals this request's.
fn sibling_matcher(request: &kubeclaw_store::approval_request::NewParkedApproval) -> impl Fn(&str, &Value) -> bool + Sync {
    let tool = request.tool.clone();
    let key = crate::turn::approval::ApprovalKey::stored(&request.tool, &request.arguments_sha256, &request.reasons);
    move |digest, reasons| crate::turn::approval::ApprovalKey::stored(&tool, digest, reasons) == key
}

/// D7: the notices of the part of the run that did execute go out under this execution's own turn id, as for any ended execution; only once
/// the park committed (a fenced, ended or failed park writes nothing, and its run does not announce them).
async fn flush_park_notices(deps: &Arc<TurnDeps>, ctx: &TurnContext, outcome: &mut RunOutcome) {
    let buffer = crate::turn::notice::NoticeBuffer::default();
    for n in std::mem::take(&mut outcome.notices) {
        buffer.add_at(n, (0, 0));
    }
    crate::turn::notice::enqueue_buffered(deps, ctx, &buffer).await;
}

/// A12: how many times a colliding channel code is regenerated before the request parks without a notice.
const PARK_CODE_RETRIES: u32 = 3;

/// One parked batch. ONE `park_run` transaction (the rows of the batch, the pending request, `waiting`), bounded like any other
/// write. Parked: the guard is settled WITHOUT finishing the row or completing the task, no run end is recorded, and the request is
/// announced on the approvals stream; the caller then returns, which releases the in-flight slot, the run's registration and its live turn
/// (the run waits in the database, owned by nobody). Fenced: stop like a fencing cancel. The task ended meanwhile: end the run as
/// `complete_run` would (no request was written). Any other error ends the run `failed` through the armed guard.
/// Returns `None` when the run is waiting on its request, else the status the run ended with (for its activity entry).
#[allow(clippy::too_many_arguments)]
async fn park(deps: &Arc<TurnDeps>, row: &RunRow, owner: Uuid, task_id: TaskId, ctx: &TurnContext, profile: &str, task_deadline: chrono::DateTime<chrono::Utc>, outcome: &mut RunOutcome, guard: &mut RunRowGuard) -> Option<RunStatus> {
    use agent_run::Park;
    let Some(parked) = outcome.parked.take() else {
        end_failed(deps, row.id, owner, task_id, profile, RUN_FAILED_TEXT, guard).await;
        return Some(RunStatus::Failed);
    };
    let crate::turn::agent::ParkOutcome { rows_from_seq, rows, call } = parked;
    let mut request = call.request.clone();
    // The store clamps it to the task's deadline.
    let ttl = chrono::Duration::from_std(deps.turn_control.agent_run_approval()).unwrap_or_else(|_| chrono::Duration::hours(1));
    request.expires_at = (chrono::Utc::now() + ttl).min(task_deadline);
    let approval_id = request.id;
    let stored = call.stored();
    let sibling_match = sibling_matcher(&request);
    let batch: Vec<(&str, &Value, Option<i32>)> = rows.iter().map(|(role, content, tokens)| (role.as_str(), content, *tokens)).collect();
    // A1, A3, A4, A12: with notices enabled the park carries a code (stored only as its SHA-256), the rendered `created` text and whether
    // `/approve` may decide it. A collision with another pending request of the conversation regenerates the code up to 3 times; then the
    // request parks without a notice (decided in the approval UI). The plaintext code is never logged.
    let settings = deps.turn_control.parked_notices();
    let mut collisions = 0u32;
    let written = loop {
        // No adapter can show a notice of the system API channel: the owner decides on `/v1/approvals` (spec 10.3).
        let api_run = row.channel_instance_id == kubeclaw_store::registry::API_CHANNEL_INSTANCE;
        let notice = (settings.enabled && !api_run && collisions <= PARK_CODE_RETRIES).then(|| {
            let code = deps.turn_control.generate_code();
            let (text, channel_approve) = crate::turn::approval::render_parked_notice(
                settings,
                &crate::turn::approval::ParkedNoticeInput {
                    approval_id,
                    tool: &request.tool,
                    profile,
                    canonical_args: &call.canonical_args,
                    arguments_sha256: &request.arguments_sha256,
                    code: &code,
                    expires_at: request.expires_at,
                    max_args_bytes: deps.turn_control.approval_max_args_bytes(),
                    started_by_capability: notice_capability(row.started_via.as_deref()),
                },
            );
            kubeclaw_store::approval_notice::ParkNotice { text, code_hash: crate::turn::approval::code_hash(&code), channel_approve }
        });
        let result = tokio::time::timeout(AGENT_ATTEMPT_TIMEOUT, agent_run::park_run(&deps.pool, row.id, owner, row.execution, rows_from_seq, &batch, &outcome.counts, request.clone(), notice, stored.clone(), crate::turn::agent::MAX_RUN_APPROVALS, &sibling_match, &deps.turn_control.agent_run_limits().capability_park_limits()))
            .await
            .unwrap_or_else(|_| Err(anyhow::anyhow!("the park transaction timed out")));
        if matches!(result, Ok(Park::CodeCollision)) {
            collisions += 1;
            if collisions > PARK_CODE_RETRIES {
                tracing::warn!(run = %row.id, approval = %approval_id, "a parked request's channel code kept colliding; it parks without a channel notice");
            }
            continue;
        }
        break result;
    };
    match written {
        Ok(Park::Parked) => {
            flush_park_notices(deps, ctx, outcome).await;
            tracing::info!(run = %row.id, task = %task_id.0, approval = %approval_id, "a background subagent run parked on an approval");
            guard.settle(false, "", 0, 0, 0);
            // The stored row is the source of truth for the announcement (expiry clamped, the run's label from the join).
            match kubeclaw_store::approval_request::get(&deps.pool, approval_id).await {
                Ok(Some(stored)) => deps.turn_control.approvals().emit(crate::turn::approval::ApprovalEvent::Created(crate::turn::approval::ApprovalView::from(&stored))),
                Ok(None) => tracing::warn!(approval = %approval_id, "a parked request was not found to announce it"),
                Err(error) => tracing::warn!(?error, approval = %approval_id, "reading a parked request to announce it failed; it is listed on the next read"),
            }
            None
        }
        // Spec 5.4: a capability run's park failed the authoritative check. The run is `pending` with its `parked_call` and the request is stored
        // `refused`: the resume path appends the refusal as the call's result. Nothing is announced (no `Created` event, no notice).
        Ok(Park::Refused(why)) => {
            flush_park_notices(deps, ctx, outcome).await;
            guard.settle(false, "", 0, 0, 0);
            run_metrics::record_approval(profile, "background", "refused");
            tracing::info!(run = %row.id, approval = %approval_id, reason = why.as_str(), "a capability run's park was refused at the authoritative check");
            // The run never waited: its row is `pending` and the resume opens a new entry, so the entry ends `run.ended{pending}` (`run_outcome` maps it to `completed` for the turn).
            Some(RunStatus::Pending)
        }
        // The pre-check in the run loop refuses a run at the cap before it gets here, so this is a race the SQL bound closes: stop the run.
        Ok(Park::CapReached) => {
            tracing::error!(run = %row.id, "a background subagent run reached its approval cap at the park; the run ends failed");
            end_failed(deps, row.id, owner, task_id, profile, RUN_FAILED_TEXT, guard).await;
            Some(RunStatus::Failed)
        }
        // Never returned without a notice, and the loop above stops passing one after `PARK_CODE_RETRIES` collisions.
        Ok(Park::CodeCollision) => {
            tracing::error!(run = %row.id, "a parked request collided without a notice; the run ends failed");
            end_failed(deps, row.id, owner, task_id, profile, RUN_FAILED_TEXT, guard).await;
            Some(RunStatus::Failed)
        }
        Ok(Park::Fenced) => {
            tracing::warn!(run = %row.id, task = %task_id.0, "a background subagent run's park was fenced; it writes nothing more");
            guard.settle(false, "", 0, 0, 0);
            Some(RunStatus::Cancelled)
        }
        Ok(Park::TaskEnded) => {
            let ending = Ending { status: RunStatus::Cancelled, counts: &outcome.counts, preview: "" };
            let prepared = store_result::Prepared::prefiltered(json!([]), true);
            let millis = u64::try_from(guard.elapsed().as_millis()).unwrap_or(u64::MAX);
            let end = RunEnd { task_id, profile, run_id: row.id, owner, execution: row.execution, ending: &ending, prepared: &prepared };
            // The task is not running, so `complete_run` ends the row with `stopped_status` of the locked task and completes nothing.
            complete_run(deps, &end).await.settle(guard, millis, outcome.counts.input_tokens, outcome.counts.output_tokens);
            Some(RunStatus::Cancelled)
        }
        // An `Err` that is the `AGENT_ATTEMPT_TIMEOUT` firing AFTER the park transaction committed leaves a `waiting` row (and its pending
        // request) while this ends the TASK failed. That is covered, not lost: the agent pass's `finish_pending_of_ended_tasks` ends a
        // `waiting` run whose task is no longer `running` and cancels its request in the same transaction, and an owner's decision
        // on that request in between finds the run waiting on it and resumes it into an ended task, which the same sweep ends.
        Err(error) => {
            tracing::error!(?error, run = %row.id, "parking a background subagent run failed; the run ends failed");
            end_failed(deps, row.id, owner, task_id, profile, RUN_FAILED_TEXT, guard).await;
            Some(RunStatus::Failed)
        }
    }
}

/// Percent-encodes the characters that would end or alter the name in a `file:///` uri: `%` (the escape itself), `?` and `#` (the query and
/// fragment starts, which `rich` cuts at). Everything else stays readable; `rich` percent-decodes the name after that cut.
pub(crate) fn encode_uri_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for c in name.chars() {
        match c {
            '%' => out.push_str("%25"),
            '?' => out.push_str("%3F"),
            '#' => out.push_str("%23"),
            c => out.push(c),
        }
    }
    out
}

/// The fixed core line added to the report when the files do not fit the result.
pub(crate) const FILES_TOO_LARGE_LINE: &str = "[files not delivered: result too large]";

/// A5 (background): appends the run's files to the result's content as user-audience MCP blocks (`image` for image mimes, `resource` with
/// a `blob` otherwise), after the text and link blocks, so `finish_member`'s ordinary normalization delivers them on the follow-up turn
/// after the guard's verdict. The size check is defensive (`limit` is injectable for tests): when the blocks would not fit, ALL files are
/// dropped and the text gets `FILES_TOO_LARGE_LINE`; the text is never clipped to make room.
pub(crate) fn append_files(block: &mut Value, deliveries: &[crate::turn::rich::OutboundBlob], limit: usize) {
    use base64::Engine;
    let Some(content) = block.get_mut("content").and_then(Value::as_array_mut) else { return };
    let audience = json!({"audience": ["user"]});
    let mut files = Vec::with_capacity(deliveries.len());
    for d in deliveries {
        let data = base64::engine::general_purpose::STANDARD.encode(&d.bytes);
        files.push(if d.mime.starts_with("image/") {
            json!({"type": "image", "data": data, "mimeType": d.mime, "annotations": audience})
        } else {
            let mut resource = json!({"blob": data, "mimeType": d.mime});
            if let Some(name) = &d.name {
                resource["uri"] = json!(format!("file:///{}", encode_uri_name(name)));
            }
            json!({"type": "resource", "resource": resource, "annotations": audience})
        });
    }
    if crate::turn::rich::estimated_result_bytes(&files) > limit {
        debug_assert!(content.first().is_some_and(|b| b.get("type").and_then(Value::as_str) == Some("text")), "the report's first block is text");
        if let Some(text) = content.first_mut().and_then(|b| b.get_mut("text")) {
            let old = text.as_str().unwrap_or_default().to_string();
            *text = json!(format!("{old}\n{FILES_TOO_LARGE_LINE}"));
        }
        return;
    }
    content.extend(files);
}

/// The preview of a row ended because its task ended under it.
fn stopped_preview(status: RunStatus) -> &'static str {
    if status == RunStatus::TimedOut {
        "the task passed its deadline"
    } else {
        "the task ended before the run finished"
    }
}

/// The run's own ending, written to the row when its task still lets it.
struct Ending<'a> {
    status: RunStatus,
    counts: &'a RunCounts,
    preview: &'a str,
}

/// How one `complete_run` ended.
enum Completion {
    /// This call finished the row, with this status (the run's own, or `stopped_status` of the locked task), and completed the task
    /// when the task still allowed it. The caller records metrics.
    Wrote(RunStatus),
    /// `finish` wrote nothing: the owner no longer holds the row (fenced). Nothing was written; the caller records nothing.
    Fenced,
    /// Every attempt errored.
    Errored,
}

impl Completion {
    /// The one place the three outcomes are told apart: `wrote` runs for a written row (metrics), `fenced` for a fenced owner (nothing
    /// was written). Returns `false` when every attempt errored, so the caller can log or leave its guard armed.
    fn handle(self, wrote: impl FnOnce(RunStatus), fenced: impl FnOnce()) -> bool {
        match self {
            Completion::Wrote(status) => wrote(status),
            Completion::Fenced => fenced(),
            Completion::Errored => return false,
        }
        true
    }

    /// `handle` for a run with a guard: a written row settles it with the run's spend, a fenced one settles it without counting.
    fn settle(self, guard: &mut RunRowGuard, millis: u64, input_tokens: i64, output_tokens: i64) -> bool {
        let wrote = std::cell::Cell::new(None);
        let handled = self.handle(|status| wrote.set(Some(status)), || {});
        match (handled, wrote.get()) {
            (true, Some(status)) => guard.settle(true, status.as_str(), millis, input_tokens, output_tokens),
            (true, None) => guard.settle(false, "", millis, 0, 0),
            (false, _) => {}
        }
        handled
    }
}

/// The task writer of a background subagent run: the rules select by `kubeclaw/start_agent`.
fn start_agent_writer(profile: &str, run_id: Uuid) -> store_result::Writer {
    store_result::Writer {
        source: "agent",
        capability: profile.to_string(),
        external_id: task::agent_external_id(run_id),
        tool: Some(crate::turn::agent::START_AGENT_TOOL.to_string()),
    }
}

/// What one completion is about: the task, the run row and its owner, the run's own ending and the task result.
struct RunEnd<'a> {
    task_id: TaskId,
    profile: &'a str,
    run_id: Uuid,
    owner: Uuid,
    /// T14: the execution of the claim this run is.
    execution: i32,
    ending: &'a Ending<'a>,
    /// The result, scanned BEFORE any transaction opened (a retry reuses it: never a rescan or a second count), or a prefiltered fixed text.
    prepared: &'a store_result::Prepared,
}

/// L6, one attempt: ONE transaction, bounded by `AGENT_ATTEMPT_TIMEOUT` as a whole (acquire to commit); a timeout is an `Err`, i.e. a
/// retried attempt, and dropping the transaction rolls it back. Lock order task -> agent_run, never the reverse.
/// 0. `SET LOCAL lock_timeout = '2s'` and `statement_timeout = '5s'`, so a stuck lock fails the attempt well inside its budget.
/// 1. `SELECT status, deadline_at > now() FROM task WHERE id = $task FOR UPDATE`.
/// 2. The owner-conditional `finish`: the run's own ending when the task is `running` and inside its deadline (the predicate
///    `complete_task_in_tx` itself uses, on the same transaction `now()`), else `stopped_status` computed from the locked row, so the row
///    never claims success on an ended task.
/// 3. Only if `finish` wrote AND the task was running inside its deadline: `complete_task_in_tx` with the result. Its outcome must be
///    `Completed`; anything else is unexpected (the task is locked and running, so only a missing external key can differ), is logged and
///    rolls the attempt back, so a row never ends in a way its task does not reflect. A task that is not running (or is past its deadline)
///    is not touched: the row already got `stopped_status`, and the sweeper owns the task's own flip.
/// 4. Commit. If `finish` did not write (fenced) the transaction is dropped (rolled back) and nothing else happens.
/// Returns `Ok(None)` when fenced.
async fn complete_attempt(deps: &TurnDeps, end: &RunEnd<'_>) -> anyhow::Result<Option<(RunStatus, Option<kubeclaw_store::task::TaskRow>)>> {
    match tokio::time::timeout(AGENT_ATTEMPT_TIMEOUT, attempt_in_tx(deps, end)).await {
        Ok(result) => result,
        Err(_) => anyhow::bail!("the completion attempt exceeded {AGENT_ATTEMPT_TIMEOUT:?}"),
    }
}

async fn attempt_in_tx(deps: &TurnDeps, end: &RunEnd<'_>) -> anyhow::Result<Option<(RunStatus, Option<kubeclaw_store::task::TaskRow>)>> {
    let RunEnd { task_id, profile, run_id, owner, execution, ending, prepared } = *end;
    let mut tx = deps.pool.begin().await?;
    kubeclaw_store::task::set_local_attempt_timeouts(&mut tx).await?;
    let locked: Option<(String, bool)> = kubeclaw_store::task::lock_status_within_deadline(&mut tx, task_id).await?;
    let running = matches!(&locked, Some((task_status, true)) if task_status == "running");
    let (status, preview) = match locked {
        Some(_) if running => (ending.status, ending.preview),
        Some((task_status, within_deadline)) => {
            let stopped = if task_status == "timed_out" || (task_status == "running" && !within_deadline) { RunStatus::TimedOut } else { RunStatus::Cancelled };
            (stopped, stopped_preview(stopped))
        }
        // An erased task: nothing can complete; the row ends like any ended task.
        None => (RunStatus::Cancelled, stopped_preview(RunStatus::Cancelled)),
    };
    let mut settled = None;
    if !agent_run::finish(
        &mut tx,
        run_id,
        owner,
        execution,
        status,
        ending.counts,
        preview,
    )
    .await?
    {
        return Ok(None); // fenced: the transaction is dropped, i.e. rolled back
    }
    if running {
        let writer = start_agent_writer(profile, run_id);
        let (outcome, _) = store_result::complete_in_tx(&mut tx, &writer, prepared).await?;
        if let CompleteOutcome::Completed(row) = &outcome {
            settled = Some(row.clone());
        }
        if !matches!(outcome, CompleteOutcome::Completed(_)) {
            tracing::error!(run = %run_id, task = %task_id.0, ?outcome, "completing the locked, running task of a background subagent run did not complete it; the attempt is rolled back");
            tx.rollback().await?;
            anyhow::bail!("the task of run {run_id} did not complete (unexpected outcome)");
        }
    }
    tx.commit().await?;
    if let Some(row) = &settled {
        crate::task::report_task_settled(deps.turn_control.activity(), row);
    }
    Ok(Some((status, settled)))
}

/// `complete_attempt` with the supervisor's backoffs: one transaction per attempt, the sleep OUTSIDE it. The whole budget
/// (`AGENT_ATTEMPT_TIMEOUT` per attempt plus `AGENT_FINISH_BACKOFFS`) is const-asserted below the smallest lease (15 s). The run stays
/// registered, so the heartbeat keeps renewing its row throughout (see `execute`); only if the database is so unwell that the beats fail
/// too can the lease lapse mid-write, and then a recovery fences this owner (its writes are owner-conditional) and the sweep completes the task. A retry re-runs the whole transaction: a failed attempt rolled back, so the row is still `running`
/// and the task untouched, and a repeat can never complete twice.
///
/// An ambiguous commit (the connection dies after the server committed, before the client heard) is accepted: the retry then sees a
/// fenced row (it is no longer `running`), returns `Fenced`, and the run is NOT counted in the metrics. One missed count in that rare case
/// is preferred to a double count or a second completion.
async fn complete_run(deps: &TurnDeps, end: &RunEnd<'_>) -> Completion {
    let backoffs = deps.background.agent_backoffs();
    for attempt in 0..=backoffs.len() {
        match complete_attempt(deps, end).await {
            Ok(Some((status, settled))) => {
                // Once, after the commit and outside any transaction: the audit rows of the pass that `prepare` ran.
                if let Some(row) = settled {
                    let subject = store_result::AuditSubject {
                        principal: Some(row.principal.0),
                        subject: format!("task:{}", row.id.0),
                        tool: Some(crate::turn::agent::START_AGENT_TOOL.to_string()),
                        agent_run: None,
                    };
                    store_result::record_hits(&deps.pool, end.prepared, &subject).await;
                }
                return Completion::Wrote(status);
            }
            Ok(None) => return Completion::Fenced,
            Err(error) => {
                tracing::warn!(?error, run = %end.run_id, "completing a background subagent run failed");
                if let Some(pause) = backoffs.get(attempt) {
                    tokio::time::sleep(*pause).await;
                }
            }
        }
    }
    Completion::Errored
}

/// `complete_task` alone, ONE attempt bounded by `AGENT_ATTEMPT_TIMEOUT` and no backoff: recovery and its sweep complete a task whose run
/// row another statement already ended, up to `RECOVERY_LIMIT` rows each, and run BEFORE `claim_pending`, so a failing database must not
/// stall the pass. The sweep of the next pass is the retry. `None`: the attempt errored or timed out. `text` is one of the fixed core
/// failure texts (a `&'static str`, so no tool output can reach the unscanned `Prepared::prefiltered`): nothing is scanned or counted.
async fn complete_task_once(deps: &TurnDeps, profile: &str, run_id: Uuid, text: &'static str) -> Option<CompleteOutcome> {
    let writer = start_agent_writer(profile, run_id);
    let prepared = store_result::Prepared::prefiltered(json!([{"type": "text", "text": text}]), true);
    let attempt = store_result::complete(&deps.pool, &writer, &prepared, None);
    match tokio::time::timeout(AGENT_ATTEMPT_TIMEOUT, attempt).await {
        Ok(Ok(done)) => {
            if let CompleteOutcome::Completed(row) = &done {
                crate::task::report_task_settled(deps.turn_control.activity(), row);
            }
            Some(done)
        }
        Ok(Err(error)) => {
            tracing::warn!(?error, run = %run_id, "storing a background subagent's result failed");
            None
        }
        Err(_) => {
            tracing::warn!(run = %run_id, "storing a background subagent's result timed out");
            None
        }
    }
}

/// The ending of a run its watcher stopped. A task-bound direct tool call whose own task still runs was stopped by its bound task (or
/// subject): it ends failed with [`BOUND_TASK_ENDED_TEXT`] and completes its own task. Any other run ends as its task row says.
async fn end_watched_stop(deps: &TurnDeps, row: &RunRow, owner: Uuid, task_id: TaskId, act: crate::activity::RunEntry, guard: &mut RunRowGuard) {
    if row.binding().is_some() && task::task_live_and_principal_active(&deps.pool, task_id, PrincipalId(row.principal)).await.unwrap_or(false) {
        act.end(RunStatus::Failed, &guard.current_counts());
        return end_failed(deps, row.id, owner, task_id, &row.profile, BOUND_TASK_ENDED_TEXT, guard).await;
    }
    let status = stopped_status(deps, task_id).await;
    act.end(status, &guard.current_counts());
    end_stopped(deps, row.id, owner, status, guard).await;
}

/// The run's row ends because its task row ended: no completion (the task already ended), no result. Owner-conditional; metrics only when
/// the row was written.
async fn end_stopped(deps: &TurnDeps, run_id: Uuid, owner: Uuid, status: RunStatus, guard: &mut RunRowGuard) {
    let millis = u64::try_from(guard.elapsed().as_millis()).unwrap_or(u64::MAX);
    let spent = guard.current_counts();
    if let Some(wrote) = crate::turn::agent::finish_with_retry(&deps.pool, run_id, owner, guard.execution(), status, &spent, stopped_preview(status)).await {
        guard.settle(wrote, status.as_str(), millis, spent.input_tokens, spent.output_tokens);
    }
}

/// A run that could not run: its task completes failed with `text` and its row ends `failed` (or `stopped_status` when the task ended
/// first), in one transaction like any other completion.
async fn end_failed(deps: &TurnDeps, run_id: Uuid, owner: Uuid, task_id: TaskId, profile: &str, text: &'static str, guard: &mut RunRowGuard) {
    let content = json!([{"type": "text", "text": text}]);
    let spent = guard.current_counts();
    let ending = Ending { status: RunStatus::Failed, counts: &spent, preview: text };
    let millis = u64::try_from(guard.elapsed().as_millis()).unwrap_or(u64::MAX);
    // A fixed core text: nothing is scanned or counted.
    let prepared = store_result::Prepared::prefiltered(content, true);
    let end = RunEnd { task_id, profile, run_id, owner, execution: guard.execution(), ending: &ending, prepared: &prepared };
    if !complete_run(deps, &end).await.settle(guard, millis, spent.input_tokens, spent.output_tokens) {
        tracing::error!(task = %task_id.0, run = %run_id, "could not complete the task of a failed background subagent run");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row_with_depth(chain_depth: i32) -> RunRow {
        let now = chrono::Utc::now();
        RunRow {
            id: Uuid::new_v4(),
            profile: "general".into(),
            mode: "background".into(),
            principal: Uuid::new_v4(),
            conversation_id: Uuid::new_v4(),
            channel_instance_id: "c".into(),
            conversation_ref: "r".into(),
            parent_turn_id: "t".into(),
            parent_tool_use_id: "u".into(),
            task_id: None,
            status: "pending".into(),
            profile_snapshot: Value::Null,
            effective_tools: Value::Null,
            model: None,
            task_text: String::new(),
            iterations: 0,
            tool_calls: 0,
            model_calls: 0,
            input_tokens: 0,
            output_tokens: 0,
            result_preview: String::new(),
            created_at: now,
            started_at: None,
            ended_at: None,
            chain_depth,
            attachments: json!([]),
            started_by: "model".to_string(),
            started_via: None,
            owner_instance: None,
            lease_until: None,
            resume_count: 0,
            compactions: 0,
            resumable: true,
            execution: 0,
            approvals: 0,
            approval_reachable: false,
            run_depth: 0,
            parent_run_id: None,
            api_key_id: None,
            api_key_name: None,
            subject_principal: None,
            bound_task_id: None,
            bound_task_capability: None,
            bound_task_external_id: None,
        }
    }

    fn blob(mime: &str, len: usize) -> crate::turn::rich::OutboundBlob {
        crate::turn::rich::OutboundBlob { sha256: String::new(), mime: mime.into(), bytes: vec![7; len], name: None }
    }

    fn base_block() -> Value {
        json!({"content": [{"type": "text", "text": "REPORT"}, {"type": "resource_link", "uri": "https://x.test/a"}], "isError": false})
    }

    #[test]
    fn background_context_carries_started_via() {
        let mut row = row_with_depth(0);
        row.started_via = Some("capability:echo".into());
        assert_eq!(background_context(&row, false, None, None).started_via.as_deref(), Some("capability:echo"));
        row.started_via = None;
        assert_eq!(background_context(&row, false, None, None).started_via, None);
    }

    struct NullSink;
    #[async_trait::async_trait]
    impl crate::turn::OutboundSink for NullSink {
        fn bind_turn(&self, _t: &str, _i: &str) {}
        async fn send_start(&self, _t: &str, _c: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn send_chunk(&self, _t: &str, _d: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn send_end(&self, _t: &str, _text: &str, _error: Option<String>, _rich: crate::turn::OutboundRich) -> anyhow::Result<crate::RouteOutcome> {
            Ok(crate::RouteOutcome::Delivered)
        }
    }

    fn deps_on(pool: &sqlx::PgPool) -> TurnDeps {
        TurnDeps {
            services: Default::default(),
            usage: Default::default(),
            egress_tag_grace: Default::default(),
            background: Arc::new(crate::task::background::BackgroundJobs::new(crate::config::BackgroundConfig::default())),
            pool: pool.clone(),
            policy: Arc::new(kubeclaw_policy::SqlPolicyEngine::new(pool.clone())),
            llm: Arc::new(crate::llm::FakeLlm::scripted(vec![])),
            jobs: Arc::new(crate::jobs::FakeJobRunner::new(std::collections::HashMap::new())),
            outbound: Arc::new(NullSink),
            builtins: vec![],
            capabilities: Arc::new(crate::capability::FakeCapability::new(vec![], std::collections::HashMap::new())),
            keyring: None,
            capability_token_ttl: std::time::Duration::from_secs(60),
            identity_token_max_bytes: crate::principal_claims::DEFAULT_IDENTITY_TOKEN_MAX_BYTES,
            model: "m".into(),
            context_window_tokens: 200_000,
            max_output_tokens: 4096,
            thinking_budget: None,
            large_attachment_max_bytes: 5_242_880,
            pending_attachments: Default::default(),
            default_system_prompt: None,
            live_turns: Default::default(),
            turn_control: Default::default(),
            oidc: None,
            admin_oidc_audience: None,
            reserved_oidc_issuers: Vec::new(),
            matrix: None,
            signed_webhook: None,
            health: crate::capability::health::CapabilityHealth::disabled(),
        }
    }

    /// A store error while the run's scope task is resolved ENDS the run: no context is built, so nothing of the run can go on
    /// with an unscoped claim (docs/specs/2026-12-24-v2-task-target-scope.md). The pool points at nothing: every read fails.
    #[tokio::test]
    async fn a_run_whose_scope_task_cannot_be_resolved_is_ended_not_continued() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_millis(300))
            .connect_lazy("postgres://nobody@127.0.0.1:1/none")
            .unwrap();
        let deps = deps_on(&pool);
        let row = row_with_depth(0);
        let (owner, task) = (Uuid::new_v4(), TaskId(Uuid::new_v4()));
        let mut guard = RunRowGuard::new(&pool, row.id, owner, &row.profile, "background", "model", 0);
        let ctx = run_context_or_end(&deps, &row, false, (owner, task), &mut guard).await;
        assert!(ctx.is_none(), "an unresolvable scope task gives no context");
    }

    #[test]
    fn background_context_carries_the_budget_root() {
        let row = row_with_depth(0);
        let root = Uuid::new_v4();
        assert_eq!(background_context(&row, false, Some(root), Some(root)).budget_root(), Some(root));
        assert_eq!(background_context(&row, false, Some(root), None).budget_root(), None);
    }

    #[test]
    fn background_context_carries_the_scope_task() {
        let row = row_with_depth(0);
        let scope = Uuid::new_v4();
        assert_eq!(background_context(&row, false, Some(scope), None).scope_task(), Some(scope));
        assert_eq!(background_context(&row, true, None, None).scope_task(), None);
    }

    #[test]
    fn files_are_encoded_as_user_audience_blocks_after_text_and_links() {
        let mut block = base_block();
        append_files(&mut block, &[blob("image/png", 10), blob("application/pdf", 12)], 1000);
        let c = block["content"].as_array().unwrap();
        assert_eq!(c.len(), 4);
        assert_eq!(c[2]["type"], "image");
        assert_eq!(c[2]["annotations"], json!({"audience": ["user"]}));
        assert_eq!(c[3]["type"], "resource");
        assert_eq!(c[3]["resource"]["mimeType"], "application/pdf");
        assert_eq!(crate::turn::rich::estimated_result_bytes(c), 24, "the estimate rounds base64 up");
    }

    #[test]
    fn a_forwarded_name_with_reserved_characters_is_delivered_whole() {
        let name = "a?b#c%d e.pdf";
        assert_eq!(encode_uri_name(name), "a%3Fb%23c%25d e.pdf", "only ? # % are encoded; the name stays readable");
        let mut block = base_block();
        let mut b = blob("application/pdf", 12);
        b.name = Some(name.to_string());
        append_files(&mut block, &[b], 1000);
        let uri = block["content"][2]["resource"]["uri"].as_str().unwrap().to_string();
        assert_eq!(uri, "file:///a%3Fb%23c%25d e.pdf");
        // End to end at unit level: the delivery path (`rich`) recovers the full name from that uri.
        let block = json!({"type": "resource", "annotations": {"audience": ["user"]},
            "resource": {"uri": uri, "mimeType": "application/pdf", "blob": base64::Engine::encode(&base64::engine::general_purpose::STANDARD, b"%PDF-1.7 x")}});
        let mut state = crate::turn::rich::TurnRichState::default();
        crate::turn::rich::normalize_tool_content("t1", &json!({"content": [block], "isError": false}), &mut state, true);
        assert_eq!(state.deliveries()[0].name.as_deref(), Some(name));
    }

    #[test]
    fn oversize_result_drops_all_files_keeps_text() {
        let mut block = base_block();
        // 10 + 12 decoded bytes (estimated 24) against an injected limit of 23: none of them travel, the text is whole plus the fixed line.
        append_files(&mut block, &[blob("image/png", 10), blob("application/pdf", 12)], 23);
        let c = block["content"].as_array().unwrap();
        assert_eq!(c.len(), 2, "no file block at all: {c:?}");
        assert_eq!(c[0]["text"], format!("REPORT\n{FILES_TOO_LARGE_LINE}"));
        assert_eq!(FILES_TOO_LARGE_LINE, "[files not delivered: result too large]");
        // Twin: the same files fit a limit of 24.
        let mut fits = base_block();
        append_files(&mut fits, &[blob("image/png", 10), blob("application/pdf", 12)], 24);
        assert_eq!(fits["content"].as_array().unwrap().len(), 4);
    }

    #[test]
    fn a_run_registers_with_its_rows_depth() {
        assert_eq!(run_live_depth(&row_with_depth(0)), 0);
        assert_eq!(run_live_depth(&row_with_depth(4)), 4);
        assert_eq!(run_live_depth(&row_with_depth(i32::MAX)), i32::MAX as u32, "no wrap at the top");
        assert_eq!(run_live_depth(&row_with_depth(-1)), 0, "a negative (impossible: CHECK) reads as 0");
    }

    #[test]
    fn the_capacity_text_is_the_spec_one_and_the_limit_text_names_the_given_limit() {
        assert_eq!(AGENT_CAPACITY_TEXT, "too many subagents are running; try later");
        assert!(agent_limit_text(7).ends_with("(limit 7)"));
    }

    #[test]
    fn the_description_is_one_clean_line_of_the_first_120_characters() {
        let long = format!("line one\nline two\u{2028}{}", "x".repeat(300));
        let d = agent_description("research", &long);
        assert!(task::valid_description(&d), "{d:?}");
        assert!(d.starts_with("subagent research: line one line two "), "{d}");
        assert_eq!(d.chars().count(), "subagent research: ".len() + TASK_SUMMARY_CHARS);
        assert_eq!(agent_description("p", "  \n "), "subagent p", "a task that is all whitespace still describes");
        // the longest profile name still fits the 200-character description rule
        assert!(task::valid_description(&agent_description(&"a".repeat(61), &"é".repeat(16_000))));
    }

    #[test]
    fn the_start_text_is_the_spec_one() {
        assert_eq!(
            agent_started("0b0f", "research", "find the thing"),
            format!("task 0b0f started: subagent research: find the thing{}", super::super::JOIN_HINT)
        );
    }
    /// Review Focus 4: the gate's capability determination comes from the stored `started_by`, never from the manifest. The manifest is
    /// not an input anywhere on this path: a row's `approval_reachable` (the stored flag) is what it was at start, and a model-started row
    /// of the same user is never limited or checked.
    #[test]
    fn the_capability_gate_follows_the_stored_started_by_only() {
        use crate::turn::capability_park::CapabilityGate;
        let limits = kubeclaw_store::approval_request::CapabilityParkLimits::default();
        let (run, principal) = (Uuid::new_v4(), Uuid::new_v4());
        for reachable in [false, true] {
            let mut model = row_with_depth(0);
            model.approval_reachable = reachable;
            assert_eq!(model.started_by, "model");
            assert!(!started_by_capability(&model));
            assert!(CapabilityGate::for_run(started_by_capability(&model), run, principal, limits).is_none(), "a model-started run is not checked");

            let mut cap = row_with_depth(0);
            cap.started_by = "capability".into();
            cap.approval_reachable = reachable;
            assert!(started_by_capability(&cap));
            let gate = CapabilityGate::for_run(started_by_capability(&cap), run, principal, limits).expect("a capability run is checked");
            assert_eq!((gate.run, gate.principal, gate.limits), (run, principal, limits));
        }
    }

    #[test]
    fn notice_capability_rejects_other_prefixes_and_invalid_names() {
        assert_eq!(notice_capability(Some("capability:digester")), Some("digester"));
        for bad in [None, Some("api"), Some("capability:"), Some("capability:Bad Name"), Some("capability:a`b")] {
            assert_eq!(notice_capability(bad), None, "{bad:?}");
        }
        let long = format!("capability:{}", "a".repeat(100));
        assert_eq!(notice_capability(Some(&long)), None);
    }
}
