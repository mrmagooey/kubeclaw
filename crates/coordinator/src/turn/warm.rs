//! The warm dispatch of `kubeclaw/sandbox_exec` (docs/specs/2026-11-26-v2-warm-sandboxes.md): claim the scope's row, start a
//! pod when there is none, run the call through `pods/exec`, release the row.
//!
//! No database lock is held while a call runs: every step is one short statement or transaction (`kubeclaw_store::warm_sandbox`), and the
//! lease the call holds is renewed by a heartbeat task for the call's whole duration.

use std::time::{Duration, Instant};

use kubeclaw_store::warm_sandbox::{
    self as store, Caps, Claim, Holds, NewWarm, StartError, WarmRow,
};
use serde_json::Value;
use uuid::Uuid;

use super::sandbox::{self, Prepared, SandboxEntry};
use super::scope;
use super::warm_out;
use super::warm_task;
use super::warm_volumes::{self, Blocked};
use super::{
    error_result, failure, handle_exec_meta, job_result_to_content, DispatchResult, TurnContext,
    TurnDeps,
};
use crate::jobs::{JobResult, WarmPodSpec};

pub const NOT_ENABLED: &str = "warm sandboxes are not enabled on this install";
pub const TOO_MANY: &str = "too many warm sandboxes are running; try again later";
pub const COULD_NOT_START: &str = "the sandbox could not be started";
pub const BUSY: &str = "the sandbox is busy; try again";
pub const CONNECTION_FAILED: &str = "the sandbox connection failed";
pub const REPLACED: &str = "the sandbox was replaced; try again";
pub const CONVERSATION_GONE: &str = "the conversation no longer exists";
/// A task-scoped call whose task is no longer running (the start refuses; no pod and no row are created).
pub const TASK_ENDED: &str = "the task has ended";
/// Prefixed to the result of a call that started a replacement pod.
pub const RESET_NOTE: &str = "(a new sandbox was started; earlier files in /work are gone)";

/// The exec deadline is the executor's own timeout plus this.
const EXEC_GRACE: Duration = Duration::from_secs(10);
/// Stdout beyond `output_max_bytes` the cap still lets through (the executor's own framing).
const OUTPUT_SLACK: usize = 64 * 1024;
/// Claim attempts of one call (a lost start race, a row that turned `stopping` while it was waited for).
const MAX_ATTEMPTS: u32 = 4;

/// The pod name of a row: DNS-safe, derived from the row id.
pub fn pod_name(id: Uuid) -> String {
    format!("kc-warm-{}", &id.simple().to_string()[..12])
}

/// Aborts the heartbeat task when the call ends or is dropped, so a killed call's lease lapses.
struct Heartbeat(tokio::task::JoinHandle<()>);

impl Drop for Heartbeat {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Renews the row's lease every `lease / 3` while the call runs. The task ends (and `Heartbeat::0` completes) when a renewal affects no
/// row: the row was stopped or erased, and the call is cancelled.
fn spawn_heartbeat(pool: sqlx::PgPool, id: Uuid, owner: Uuid, lease: Duration) -> Heartbeat {
    let every = (lease / 3).max(Duration::from_millis(10));
    Heartbeat(tokio::spawn(async move {
        loop {
            tokio::time::sleep(every).await;
            match store::heartbeat(&pool, id, owner, lease).await {
                Ok(true) => {}
                Ok(false) => return,
                Err(e) => {
                    tracing::warn!(warm = %id, error = ?e, "renewing a warm sandbox lease failed")
                }
            }
        }
    }))
}

enum Start {
    Started(WarmRow, Heartbeat),
    /// A concurrent start won: claim again.
    Exists,
    Refused(DispatchResult),
}

/// The refusals of a warm dispatch that need no claim, row or pod, in order: a conversation-shared profile pod is never used under a task
/// scope, in either gate state (admission refuses it first, so this is unreachable today; it keeps a path that skips admission, such as a
/// replayed call, from labelling a shared pod with one task's scope, and it counts the call because admission did not); warm sandboxes
/// switched off; and the existing network readiness check. Any other caller of `warm_start` must refuse the shared pod the same way.
async fn early_refusal(
    deps: &TurnDeps,
    ctx: &TurnContext,
    entry: &SandboxEntry,
    scope: &kubeclaw_broker::ScopeClaim,
) -> Option<DispatchResult> {
    let refuse = |code: failure::FailureCode, text: &str| {
        sandbox::record(&entry.name, "refused");
        Some(DispatchResult::failed(code, error_result(text)))
    };
    if scope::is_scoped(scope)
        && entry.network == crate::jobs::SandboxNetwork::Profile
        && !entry.task_scoped()
    {
        crate::target_scope_metrics::record_scoped_refusal(
            crate::target_scope_metrics::ScopedRefusal::ConversationPod,
        );
        return refuse(
            failure::FailureCode::NotPermitted,
            scope::SCOPE_SHARED_SANDBOX_REFUSAL,
        );
    }
    if !deps.jobs.warm_available() {
        return refuse(failure::FailureCode::ToolUnavailable, NOT_ENABLED);
    }
    if entry.network == crate::jobs::SandboxNetwork::None
        && !deps.jobs.sandbox_network_ready().await
    {
        tracing::error!(turn_id = %ctx.turn_id.0, sandbox = %entry.name, "the sandbox network policy is missing or unreadable: the call is refused");
        return refuse(
            failure::FailureCode::ToolUnavailable,
            sandbox::POLICY_MISSING,
        );
    }
    None
}

/// The posture part of a profile pod's warm fingerprint (`scope::warm_fingerprint`): the bound profile's posture. A gate that is not
/// `Bound` never reaches a warm start (admission refuses it); it yields a marker no row carries.
pub(super) fn profile_posture(gate: &crate::egress::EgressGate) -> &str {
    gate.posture().unwrap_or("-")
}

/// A `network: profile` pod's egress gate now, checked against the gate the call was admitted under (`None` = no comparison): a reload
/// in between refuses the call with `egress::changed_message`, before any claim or pod. `Ok(None)` for the other networks.
fn profile_gate(
    deps: &TurnDeps,
    entry: &SandboxEntry,
    admitted: Option<&crate::egress::EgressGate>,
) -> Result<Option<crate::egress::EgressGate>, String> {
    if entry.network != crate::jobs::SandboxNetwork::Profile {
        return Ok(None);
    }
    let now = deps
        .jobs
        .egress_gate(&entry.job_row("/", entry.limits.timeout_seconds));
    match admitted {
        Some(a) if *a != now => {
            let key = format!("sandbox:{}", entry.name);
            tracing::warn!(sandbox = %entry.name, "egress profile changed between admission and the warm dispatch: sandbox call refused");
            Err(crate::egress::changed_message(&key))
        }
        _ => Ok(Some(now)),
    }
}

/// The warm dispatch of an admitted call (the sandbox row was re-checked and the call prepared by `dispatch_sandbox`). `pre` is the row id
/// admission recorded when the `first_use` gate was skipped.
pub(super) async fn dispatch(
    deps: &TurnDeps,
    ctx: &TurnContext,
    entry: &SandboxEntry,
    prepared: &Prepared,
    pre: Option<Uuid>,
    admitted: Option<&crate::egress::EgressGate>,
    scope: &kubeclaw_broker::ScopeClaim,
) -> anyhow::Result<DispatchResult> {
    let Some(warm) = entry.warm else {
        anyhow::bail!("the warm dispatch was handed a per-call sandbox");
    };
    let refuse = |outcome: &'static str,
                  code: failure::FailureCode,
                  text: &str|
     -> anyhow::Result<DispatchResult> {
        sandbox::record(&entry.name, outcome);
        Ok(DispatchResult::failed(code, error_result(text)))
    };
    if let Some(refusal) = early_refusal(deps, ctx, entry, scope).await {
        return Ok(refusal);
    }
    let me = deps.background.instance_id();
    let lease = deps.background.agent_lease();
    let settings = deps.turn_control.sandbox_warm_settings();
    let argv0 = prepared.argv[0].as_str();
    let egress = match profile_gate(deps, entry, admitted) {
        Ok(g) => g,
        Err(text) => return refuse("refused", failure::FailureCode::ToolUnavailable, &text),
    };
    let fingerprint = scope::warm_fingerprint(
        entry.fingerprint(),
        scope,
        egress.as_ref().map(profile_posture),
    );
    let (principal, conversation) = (ctx.principal.0, ctx.conversation.0);
    let call_timeout = Duration::from_secs(u64::from(sandbox::job_timeout_seconds(prepared)));
    let scope_task = match warm_task::scope_task(entry, ctx) {
        Ok(t) => t,
        Err(text) => return refuse("refused", failure::FailureCode::ToolUnavailable, text),
    };
    let wait_budget = warm_task::busy_wait_budget(entry.task_scoped(), call_timeout);
    let mut wait_deadline = Instant::now() + wait_budget;
    let db_failure = |e: anyhow::Error| {
        tracing::error!(error = ?e, sandbox = %entry.name, "a warm sandbox store call failed");
        refuse(
            "refused",
            failure::FailureCode::ToolUnavailable,
            crate::task::background_text::TOOL_COULD_NOT_BE_RUN,
        )
    };
    let mut attempts = 0u32;
    let (row, hb, started) = loop {
        let claim = match store::claim(
            &deps.pool,
            &entry.name,
            principal,
            conversation,
            scope_task,
            &fingerprint,
            me,
            lease,
        )
        .await
        {
            Ok(c) => c,
            Err(e) => return db_failure(e),
        };
        match claim {
            Claim::Claimed(row) => {
                let hb = spawn_heartbeat(deps.pool.clone(), row.id, me, lease);
                break (row, hb, false);
            }
            Claim::Busy(row) => {
                if warm_task::wait_busy(
                    &deps.pool,
                    row.id,
                    &mut wait_deadline,
                    wait_budget,
                    entry.task_scoped(),
                )
                .await
                {
                    return refuse("busy", failure::FailureCode::ToolUnavailable, BUSY);
                }
            }
            other => {
                // Only the start path is bounded by attempts (a lost start race); a busy row is bounded by the wait deadline.
                attempts += 1;
                if attempts > MAX_ATTEMPTS {
                    return refuse("busy", failure::FailureCode::ToolUnavailable, BUSY);
                }
                if let Claim::Mismatch(old) = &other {
                    // A `false` is success too: another caller stopped it first. The old row counts against the per-principal cap
                    // until its pod is gone, and on a real API server a deleted pod lingers while it terminates: `reap_inline` waits
                    // (bounded) for it to vanish, so the replacement is not refused by the cap the old row still counts against.
                    match store::mark_stopping(&deps.pool, old.id, "changed").await {
                        Ok(_) => reap_inline(deps.jobs.as_ref(), &deps.pool, old).await,
                        Err(e) => return db_failure(e),
                    };
                }
                // A call admitted against a row's approved list never starts a pod of its own.
                if pre.is_some() {
                    return refuse("refused", failure::FailureCode::ToolUnavailable, REPLACED);
                }
                match start(
                    deps,
                    ctx,
                    entry,
                    warm,
                    &fingerprint,
                    settings,
                    me,
                    lease,
                    scope,
                    egress.as_ref(),
                )
                .await
                {
                    Start::Started(row, hb) => break (row, hb, true),
                    Start::Exists => {}
                    Start::Refused(r) => return Ok(r),
                }
            }
        }
    };

    // The row this call runs in is the row admission looked at, and it still lists the command.
    if let Some(pre_id) = pre {
        if !warm_task::preapproval_holds(deps, ctx, entry, &row, pre_id, argv0, me).await {
            drop(hb);
            return refuse("refused", failure::FailureCode::ToolUnavailable, REPLACED);
        }
    }
    // Only a gated (approved) first_use call seeds the list, and only the row it ran in.
    let approved =
        (entry.approval == sandbox::Approval::FirstUse && pre.is_none()).then_some(argv0);
    // `/work/out` is emptied inside the claim, before the command: whatever an earlier call left there is never exported under this
    // call's anchor. A clear that fails refuses the call and replaces the pod.
    let exports = deps.turn_control.exports().filter(|_| entry.export);
    if exports.is_some() && !warm_out::clear(deps, &row.pod_name).await {
        drop(hb);
        stop_and_delete(deps, &entry.name, &row, "failed").await;
        return refuse(
            "refused",
            failure::FailureCode::ToolUnavailable,
            warm_out::CLEAR_REFUSAL,
        );
    }
    let call = Call {
        deps,
        ctx,
        entry,
        row: &row,
        me,
        approved,
        started,
        exports: exports.map(|e| e.as_ref()),
    };
    call.run(prepared, hb).await
}

/// A claimed call: its row, and what the exec, the move and the release need.
struct Call<'a> {
    deps: &'a TurnDeps,
    ctx: &'a TurnContext,
    entry: &'a SandboxEntry,
    row: &'a WarmRow,
    me: Uuid,
    approved: Option<&'a str>,
    started: bool,
    /// Set when this call clears and exports `/work/out`.
    exports: Option<&'a crate::export::Exports>,
}

impl Call<'_> {
    /// Runs the command, moves `/work/out` while the claim is still held, releases the row and shapes the result.
    async fn run(self, prepared: &Prepared, mut hb: Heartbeat) -> anyhow::Result<DispatchResult> {
        let (deps, entry, row) = (self.deps, self.entry, self.row);
        let refuse = |text: &str| -> anyhow::Result<DispatchResult> {
            sandbox::record(&entry.name, "refused");
            Ok(DispatchResult::failed(
                failure::FailureCode::ToolUnavailable,
                error_result(text),
            ))
        };
        let spec = sandbox::executor_spec(entry, prepared);
        let spec_bytes = serde_json::to_vec(&spec)?;
        let exec_timeout =
            Duration::from_millis(spec.get("timeout_ms").and_then(Value::as_u64).unwrap_or(0));
        let cap = usize::try_from(entry.limits.output_max_bytes)
            .unwrap_or(usize::MAX)
            .saturating_add(OUTPUT_SLACK);
        let outcome = tokio::select! {
            r = deps.jobs.warm_exec(&row.pod_name, spec_bytes, exec_timeout + EXEC_GRACE, cap) => Some(r),
            _ = &mut hb.0 => None,
        };
        let bytes = match outcome {
            Some(Ok(bytes)) => bytes,
            Some(Err(e)) => {
                tracing::warn!(warm = %row.id, sandbox = %entry.name, error = %e, "a warm sandbox call failed: the sandbox is stopped");
                return fail_row(deps, entry, row).await;
            }
            None => {
                // The heartbeat found the row stopped or erased: the call is cancelled and its output (none) is dropped.
                tracing::warn!(warm = %row.id, sandbox = %entry.name, "the warm sandbox was stopped during a call");
                return refuse(CONNECTION_FAILED);
            }
        };
        let value: Value = match serde_json::from_slice(bytes.trim_ascii()) {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!(warm = %row.id, sandbox = %entry.name, error = %e, "a warm sandbox call returned no result line");
                return fail_row(deps, entry, row).await;
            }
        };
        // The move runs after the result line and before the release, while the heartbeat still holds the claim; a heartbeat that
        // finds the row stopped ends it like a failed transfer.
        let notes = match self.exports {
            Some(exports) => {
                let mut stopped = futures::FutureExt::map(&mut hb.0, |_| ());
                warm_out::move_out(deps, exports, self.ctx, entry, row, self.me, &mut stopped).await
            }
            None => Vec::new(),
        };
        // Release (conditional, with the approved command) BEFORE the heartbeat stops (it stops when `hb` drops below).
        match store::release(&deps.pool, row.id, self.me, self.approved).await {
            Ok(true) => {}
            Ok(false) => {
                tracing::info!(warm = %row.id, sandbox = %entry.name, "the warm sandbox was stopped before its call finished: the output is discarded");
                return refuse(CONNECTION_FAILED);
            }
            Err(e) => {
                tracing::error!(warm = %row.id, error = ?e, "releasing a warm sandbox failed: the output is discarded");
                return refuse(CONNECTION_FAILED);
            }
        }
        drop(hb);
        Ok(finish(deps, entry, row, &spec, value, self.started, &notes).await)
    }
}

/// The result of a call that ran: recorded, shaped into the tool result, with the restart note of a replacement pod.
async fn finish(
    deps: &TurnDeps,
    entry: &SandboxEntry,
    row: &WarmRow,
    spec: &Value,
    value: Value,
    started: bool,
    notes: &[warm_out::NoteLine],
) -> DispatchResult {
    let mut result = JobResult::Ok(value);
    sandbox::record(&entry.name, sandbox::result_outcome(&result));
    let row_name = format!("sandbox-{}", entry.name);
    handle_exec_meta(&row_name, true, Some(spec), &mut result);
    let failure = failure::from_job_result(&result);
    let mut content = job_result_to_content(result);
    if started && row.generation > 1 {
        prefix_note(
            &mut content,
            warm_volumes::restart_note(&deps.pool, entry, row).await,
        );
    }
    // The export note comes after the call's own blocks, so the output rules and the guards see it like any result text.
    if let (Some(note), Some(blocks)) = (
        warm_out::note_text(notes),
        content.get_mut("content").and_then(Value::as_array_mut),
    ) {
        blocks.push(serde_json::json!({"type": "text", "text": note}));
    }
    DispatchResult::of(content, failure)
}

/// An exec failure of any kind stops the row and deletes the pod; the call is never retried.
async fn fail_row(
    deps: &TurnDeps,
    entry: &SandboxEntry,
    row: &WarmRow,
) -> anyhow::Result<DispatchResult> {
    stop_and_delete(deps, &entry.name, row, "failed").await;
    sandbox::record(&entry.name, "refused");
    Ok(DispatchResult::failed(
        failure::FailureCode::ToolUnavailable,
        error_result(CONNECTION_FAILED),
    ))
}

/// Stops the row (`reason`) and reaps it.
async fn stop_and_delete(deps: &TurnDeps, sandbox_name: &str, row: &WarmRow, reason: &str) {
    if let Err(e) = store::mark_stopping(&deps.pool, row.id, reason).await {
        tracing::error!(warm = %row.id, sandbox = %sandbox_name, error = ?e, "stopping a warm sandbox row failed (the lease will lapse)");
        return;
    }
    reap_inline(deps.jobs.as_ref(), &deps.pool, row).await;
}

/// Bound on one Kubernetes call of the warm paths.
pub(crate) const K8S_CALL: Duration = Duration::from_secs(5);

/// How long the inline paths (a changed fingerprint, a failed call, a failed start) wait for a deleted pod to be gone before deciding.
pub(super) const INLINE_SETTLE: Duration = Duration::from_secs(8);
const SETTLE_POLL: Duration = Duration::from_millis(300);

/// Finishes a `stopping` row with a single existence check (the sweep: a pod still terminating is retried by the next sweep).
pub(crate) async fn reap(
    jobs: &dyn crate::jobs::JobRunner,
    pool: &sqlx::PgPool,
    row: &WarmRow,
) -> bool {
    reap_within(jobs, pool, row, Duration::ZERO).await
}

/// `reap`, but polls for the pod to disappear for up to `INLINE_SETTLE`, so a replacement started right after is not refused by the cap
/// the terminating pod's row still counts against.
pub(crate) async fn reap_inline(
    jobs: &dyn crate::jobs::JobRunner,
    pool: &sqlx::PgPool,
    row: &WarmRow,
) -> bool {
    reap_within(jobs, pool, row, INLINE_SETTLE).await
}

/// Finishes a `stopping` row: deletes its pod, and once the pod is confirmed gone (polled for up to `settle`) deletes the row, counting
/// the stop under the reason stored on the row. Best effort: a failure is logged and the sweep retries. Returns whether the row was
/// deleted by this call.
pub(super) async fn reap_within(
    jobs: &dyn crate::jobs::JobRunner,
    pool: &sqlx::PgPool,
    row: &WarmRow,
    settle: Duration,
) -> bool {
    match tokio::time::timeout(K8S_CALL, jobs.warm_delete(&row.pod_name)).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            tracing::warn!(warm = %row.id, pod = %row.pod_name, error = ?e, "deleting a warm sandbox pod failed (the sweep retries)");
            return false;
        }
        Err(_) => {
            tracing::warn!(warm = %row.id, pod = %row.pod_name, "deleting a warm sandbox pod timed out (the sweep retries)");
            return false;
        }
    }
    let deadline = Instant::now() + settle;
    let gone = loop {
        match tokio::time::timeout(K8S_CALL, jobs.warm_pod_exists(&row.pod_name)).await {
            Ok(Ok(false)) => break true,
            Ok(Ok(true)) => {}
            Ok(Err(e)) => {
                tracing::warn!(warm = %row.id, error = ?e, "checking a warm sandbox pod failed (the sweep retries)");
                break false;
            }
            Err(_) => break false,
        }
        let now = Instant::now();
        if now >= deadline {
            break false;
        }
        tokio::time::sleep(SETTLE_POLL.min(deadline - now)).await;
    };
    if !gone || !warm_volumes::holds_clear(jobs, pool, row).await {
        return false;
    }
    // The stop is counted under the reason the row stored when it went `stopping`, whoever won that race.
    let reason = match store::get(pool, row.id).await {
        Ok(Some(r)) => r.stop_reason.unwrap_or_else(|| "other".into()),
        Ok(None) => return false,
        Err(e) => {
            tracing::warn!(warm = %row.id, error = ?e, "reading a warm sandbox row failed (the sweep retries)");
            return false;
        }
    };
    match store::delete_row(pool, row.id).await {
        Ok(true) => {
            sandbox::record_warm_stop(&row.sandbox, &reason);
            true
        }
        Ok(false) => false,
        Err(e) => {
            tracing::warn!(warm = %row.id, error = ?e, "deleting a warm sandbox row failed (the sweep retries)");
            false
        }
    }
}

/// True when `e` (from `warm_start`) is a definitive 4xx refusal (other than a timeout, conflict or throttle): the pod was certainly not
/// created.
fn start_refused_definitively(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        matches!(c.downcast_ref::<kube::Error>(), Some(kube::Error::Api(a))
            if (400..500).contains(&a.code) && !matches!(a.code, 408 | 409 | 429))
    })
}

/// A start the API server definitively refused (a 4xx): the pod certainly does not exist, so the row goes at once. The delete releases
/// the row's volume holds without `volumes_clear`: a definitive refusal means no pod ever mounted them, so there is nothing to wait for.
async fn drop_row_without_pod(deps: &TurnDeps, row: &WarmRow) {
    match store::mark_stopping(&deps.pool, row.id, "failed").await {
        Ok(_) => match store::delete_row(&deps.pool, row.id).await {
            Ok(true) => sandbox::record_warm_stop(&row.sandbox, "failed"),
            Ok(false) => {}
            Err(e) => {
                tracing::warn!(warm = %row.id, error = ?e, "deleting a warm sandbox row failed (it stays stopping)")
            }
        },
        Err(e) => {
            tracing::error!(warm = %row.id, error = ?e, "stopping a warm sandbox row failed (the lease will lapse)")
        }
    }
}

/// Prefixes the first text block of an MCP result (or adds one in front) with `note` and a newline.
fn prefix_note(content: &mut Value, note: &str) {
    let blocks = match content.get_mut("content").and_then(Value::as_array_mut) {
        Some(b) => b,
        None => return,
    };
    for b in blocks.iter_mut() {
        if b.get("type").and_then(Value::as_str) == Some("text") {
            if let Some(t) = b.get("text").and_then(Value::as_str) {
                b["text"] = Value::String(format!("{note}\n{t}"));
                return;
            }
        }
    }
    blocks.insert(0, serde_json::json!({"type": "text", "text": note}));
}

/// Readiness (done by the caller) -> cap transaction -> pod -> running -> `busy` for this call.
#[allow(clippy::too_many_arguments)]
async fn start(
    deps: &TurnDeps,
    ctx: &TurnContext,
    entry: &SandboxEntry,
    warm: sandbox::Warm,
    fingerprint: &str,
    settings: super::control::SandboxWarm,
    me: Uuid,
    lease: Duration,
    scope: &kubeclaw_broker::ScopeClaim,
    egress: Option<&crate::egress::EgressGate>,
) -> Start {
    let refused = |outcome: &'static str, code: failure::FailureCode, text: &str| {
        sandbox::record(&entry.name, outcome);
        Start::Refused(DispatchResult::failed(code, error_result(text)))
    };
    let task_id = match warm_task::scope_task(entry, ctx) {
        Ok(t) => t,
        Err(text) => return refused("refused", failure::FailureCode::ToolUnavailable, text),
    };
    let id = Uuid::new_v4();
    let name = pod_name(id);
    let lifetime = warm_task::lifetime(warm, settings, task_id.is_some());
    let caps = Caps {
        per_principal: settings.per_principal,
        task_per_principal: settings.task_per_principal,
        total: settings.total,
    };
    // A user already at a cap creates no volume for a start that must be refused (`start_row` below stays the authoritative check).
    if !entry.volumes.is_empty()
        && matches!(
            store::cap_precheck(&deps.pool, ctx.principal.0, task_id.is_some(), caps).await,
            Ok(Some(_))
        )
    {
        return refused("refused", failure::FailureCode::QuotaExceeded, TOO_MANY);
    }
    // A task pod's volumes are taken under this call's lease first; the start below converts them into holds of the new row.
    let deadline = Instant::now() + deps.turn_control.warm_start_wait();
    let mut volumes = None;
    if !entry.volumes.is_empty() {
        match warm_volumes::acquire_for_start(deps, ctx, entry, deadline).await {
            Ok(v) => volumes = Some(v),
            Err(Blocked::Claim) => return Start::Exists,
            Err(Blocked::Refused(outcome, code, text)) => return refused(outcome, code, &text),
        }
    }
    let new = NewWarm {
        id,
        sandbox: &entry.name,
        principal: ctx.principal.0,
        conversation_id: ctx.conversation.0,
        task_id,
        pod_name: &name,
        fingerprint,
        lifetime,
    };
    let ids = volumes.as_ref().map(|v| v.held.ids()).unwrap_or_default();
    let holds = Holds {
        volumes: &ids,
        owner: volumes.as_ref().map(|v| v.held.owner()).unwrap_or_default(),
    };
    let row = match store::start_row_with_holds(&deps.pool, &new, caps, me, lease, &holds).await {
        // A refused start releases the per-call leases when `volumes` drops.
        Err(e) => return start_refused(deps, entry, &e).await,
        Ok(r) => r,
    };
    let mounts = volumes.map_or_else(Vec::new, |mut v| {
        v.held.handed_over();
        v.mounts
    });
    let hb = spawn_heartbeat(deps.pool.clone(), row.id, me, lease);
    let pod = WarmPodSpec {
        pod_name: name.clone(),
        warm_id: id,
        tool: entry.job_row("/", entry.limits.timeout_seconds),
        lifetime,
        work: warm_volumes::work_source(&mounts),
        mounts,
        scope: scope.clone(),
        // The gate dispatch checked (profile_gate); the runner refuses the pod if a reload changed it since, so the pod's fingerprint
        // posture matches its labels.
        egress_admitted: egress.cloned(),
    };
    let fail = |text: &'static str| start_failed(deps, entry, &row, text);
    if let Err(e) = deps.jobs.warm_start(&pod).await {
        // The task's network rules were refused (denied target, policy not applied): no pod exists, so the row goes at once.
        if let Some(text) = crate::jobs::k8s::warm_scope_refusal(&e) {
            tracing::warn!(sandbox = %entry.name, error = ?e, "a scoped warm sandbox start was refused");
            drop_row_without_pod(deps, &row).await;
            return refused("refused", failure::FailureCode::ToolUnavailable, text);
        }
        if crate::jobs::k8s::warm_forbidden(&e) {
            tracing::warn!(sandbox = %entry.name, "creating the warm sandbox pod was forbidden: the warm-sandboxes component is not installed");
            drop_row_without_pod(deps, &row).await;
            return refused(
                "refused",
                failure::FailureCode::ToolUnavailable,
                NOT_ENABLED,
            );
        }
        tracing::warn!(sandbox = %entry.name, error = ?e, "creating the warm sandbox pod failed");
        if start_refused_definitively(&e) {
            drop_row_without_pod(deps, &row).await;
        } else {
            // A timeout or a server error: the pod may exist. Stop the row and delete the pod (a 404 is fine) before dropping the row.
            stop_and_delete(deps, &entry.name, &row, "failed").await;
        }
        return refused(
            "refused",
            failure::FailureCode::ToolUnavailable,
            COULD_NOT_START,
        );
    }
    sandbox::record_warm_start(&entry.name);
    if let Err(e) = deps
        .jobs
        .warm_wait_running(&name, deps.turn_control.warm_start_wait())
        .await
    {
        tracing::warn!(sandbox = %entry.name, error = ?e, "the warm sandbox pod did not become running");
        return fail(COULD_NOT_START).await;
    }
    match store::mark_busy(&deps.pool, id, me, lease).await {
        Ok(true) => Start::Started(row, hb),
        Ok(false) => {
            // Stopped (erased, lapsed) while starting: nothing runs.
            tracing::info!(warm = %id, "the warm sandbox was stopped while it started");
            fail(COULD_NOT_START).await
        }
        Err(e) => {
            tracing::error!(warm = %id, error = ?e, "marking a warm sandbox busy failed");
            fail(COULD_NOT_START).await
        }
    }
}

/// A refused `start_row`: the model-visible text of the error (a concurrent start that won is no refusal: the caller claims again).
async fn start_refused(deps: &TurnDeps, entry: &SandboxEntry, e: &StartError) -> Start {
    if let StartError::Db(e) = e {
        tracing::error!(error = ?e, sandbox = %entry.name, "starting a warm sandbox row failed");
    }
    let class = match e {
        StartError::VolumeBusy(id) => kubeclaw_store::volume::get_instance(&deps.pool, *id)
            .await
            .ok()
            .flatten()
            .map(|v| v.class),
        _ => None,
    };
    let class_of = |_: Uuid| class.clone().unwrap_or_default();
    match warm_task::start_error_refusal(e, &class_of) {
        None => Start::Exists,
        Some((outcome, code, text)) => {
            sandbox::record(&entry.name, outcome);
            Start::Refused(DispatchResult::failed(code, error_result(&text)))
        }
    }
}

/// A start that failed after its row existed: the row is stopped, the pod (if any) deleted best effort, the call refused.
async fn start_failed(
    deps: &TurnDeps,
    entry: &SandboxEntry,
    row: &WarmRow,
    text: &'static str,
) -> Start {
    stop_and_delete(deps, &entry.name, row, "failed").await;
    sandbox::record(&entry.name, "refused");
    Start::Refused(DispatchResult::failed(
        failure::FailureCode::ToolUnavailable,
        error_result(text),
    ))
}

/// After an erase transaction committed, deletes the pods of the rows it marked `stopping`. Best effort: a failure is logged and the
/// sweep (which deletes the pod of every `stopping` row) retries.
pub async fn delete_pods(jobs: &dyn crate::jobs::JobRunner, pods: &[String]) {
    for pod in pods {
        match tokio::time::timeout(K8S_CALL, jobs.warm_delete(pod)).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                tracing::warn!(pod = %pod, error = ?e, "deleting an erased warm sandbox pod failed (the sweep retries)")
            }
            Err(_) => {
                tracing::warn!(pod = %pod, "deleting an erased warm sandbox pod timed out (the sweep retries)")
            }
        }
    }
}

#[cfg(test)]
mod dispatch_tests {
    use super::*;
    use crate::target_scope_metrics::{refused_count, ScopedRefusal, COUNTERS};
    use crate::turn::claims_site_tests::{ctx_for, deps};
    use crate::turn::control::{TaskNetworkPolicies, TurnControl};
    use kubeclaw_broker::{KeyRing, ScopeClaim, TargetScope};
    use std::sync::Arc;

    fn profile_entry(scope: &str) -> SandboxEntry {
        let manifest = kubeclaw_store::sandbox::SandboxManifest {
            name: "box".into(),
            image: format!("registry.example/box@sha256:{}", "0".repeat(64)),
            description: "a sandbox".into(),
            commands: serde_json::json!({"mode": "any"}),
            network: "profile".into(),
            credentials: vec![],
            runtime_class: None,
            limits: serde_json::json!({"timeout_seconds": 60, "cpu": "1", "memory": "512Mi", "output_max_bytes": 262_144, "work_mib": 256}),
            approval: "never".into(),
            warm: Some(serde_json::json!({"scope": scope})),
            run_as: None,
            volumes: vec![],
            export: true,
        };
        SandboxEntry::from_manifest(&manifest)
            .unwrap()
            .with_warm_switch(true)
    }

    fn claim() -> ScopeClaim {
        let scope = TargetScope::parse(
            &serde_json::json!({"targets": [{"cidr": "10.20.30.0/24", "ports": [22]}]}),
        )
        .unwrap();
        ScopeClaim::Scoped {
            root: Uuid::new_v4(),
            scope: Arc::new(scope),
        }
    }

    fn prepared() -> Prepared {
        Prepared {
            argv: vec!["/bin/true".into()],
            stdin: None,
            cwd: "/work".into(),
            timeout_seconds: 5,
        }
    }

    /// The warm dispatch itself refuses a conversation-shared profile pod for a scoped claim, in both gate states, before any row or pod,
    /// and counts it once (admission never ran in this test, as for a call that skipped it).
    #[tokio::test]
    async fn dispatch_refuses_a_conversation_warm_profile_pod_for_a_scoped_claim_in_both_gate_states(
    ) {
        let _g = COUNTERS.lock().await;
        let pool = sqlx::PgPool::connect_lazy("postgres://unused@127.0.0.1:1/unused").unwrap();
        let ring = KeyRing::generate("k1");
        for gate in [false, true] {
            let mut d = deps(&pool, &ring);
            d.turn_control = Arc::new(
                TurnControl::new(Duration::from_secs(60)).with_task_network_policies(
                    TaskNetworkPolicies {
                        enabled: gate,
                        deny: vec![],
                        allow: vec![],
                    },
                ),
            );
            let fake = Arc::new(crate::jobs::FakeJobRunner::new(Default::default()));
            d.jobs = fake.clone();
            let ctx = ctx_for(Uuid::new_v4());
            let before = refused_count(ScopedRefusal::ConversationPod);
            let out = dispatch(
                &d,
                &ctx,
                &profile_entry("conversation"),
                &prepared(),
                None,
                None,
                &claim(),
            )
            .await
            .unwrap();
            assert_eq!(
                out.failure,
                Some(failure::FailureCode::NotPermitted),
                "gate {gate}"
            );
            assert_eq!(
                out.result["content"][0]["text"],
                scope::SCOPE_SHARED_SANDBOX_REFUSAL,
                "gate {gate}: {}",
                out.result
            );
            assert_eq!(
                refused_count(ScopedRefusal::ConversationPod) - before,
                1,
                "gate {gate}: counted once"
            );
            assert_eq!(
                (fake.warm_starts(), fake.warm_execs()),
                (0, 0),
                "gate {gate}: no pod"
            );
        }
    }

    /// Admission/spawn consistency for a warm profile pod: a call admitted under another gate than the one the profiles resolve now (a reload in between) is
    /// refused with the changed text before any row or pod.
    #[tokio::test]
    async fn dispatch_refuses_a_profile_call_whose_gate_changed_since_admission() {
        let pool = sqlx::PgPool::connect_lazy("postgres://unused@127.0.0.1:1/unused").unwrap();
        let ring = KeyRing::generate("k1");
        let mut d = deps(&pool, &ring);
        let fake = Arc::new(crate::jobs::FakeJobRunner::new(Default::default()));
        let entry = profile_entry("conversation");
        fake.set_egress_profiles(Arc::new(
            crate::egress::EgressProfiles::parse(
                &serde_json::json!({"profiles": [{"name": "scan", "tools": [{"name": "sandbox:box", "image": entry.image}]}]})
                    .to_string(),
            )
            .unwrap(),
        ));
        d.jobs = fake.clone();
        let stale = crate::egress::EgressGate::Bound {
            profile: "scan".into(),
            requires_approval: true,
            posture: "x".into(),
        };
        let out = dispatch(
            &d,
            &ctx_for(Uuid::new_v4()),
            &entry,
            &prepared(),
            None,
            Some(&stale),
            &ScopeClaim::Unscoped,
        )
        .await
        .unwrap();
        assert_eq!(out.failure, Some(failure::FailureCode::ToolUnavailable));
        assert_eq!(
            out.result["content"][0]["text"],
            "the operator's egress profile for 'sandbox:box' changed while this call was being started; call the tool again"
        );
        assert_eq!((fake.warm_starts(), fake.warm_execs()), (0, 0), "no pod");
        // The unchanged gate passes this check (the call then reaches the store, which this test does not have).
        let now = crate::jobs::JobRunner::egress_gate(
            fake.as_ref(),
            &entry.job_row("/", entry.limits.timeout_seconds),
        );
        assert_eq!(profile_gate(&d, &entry, Some(&now)), Ok(Some(now.clone())));
        assert_eq!(profile_gate(&d, &entry, None), Ok(Some(now)));
    }
}
