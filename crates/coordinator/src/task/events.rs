//! `kubeclaw.on_task_complete` delivery (docs/specs/2026-10-28-v2-task-complete-hook.md section 4.4): the worker over
//! `task_event_outbox`. Same loop shape as the lifecycle worker (`crate::lifecycle`); the retry arithmetic is the lifecycle one
//! parameterised with a 24 h window. A failing notifier never touches the task row or the chat follow-up.

use crate::capability::{CallContext, CapabilityClient};
use crate::lifecycle::{
    delivery_outcome, on_failure_with, FailureDecision, Outcome, PassReport,
    DELIVERY_CONCURRENCY, LIFECYCLE_TOKEN_TTL,
};
use crate::principal_claims::{
    mint_workload_identity, ClaimsContext, ClaimsMintError, WorkloadIdentityRequest,
};
use crate::turn::hooks::read_notice_for;
use crate::turn::tools::authorize_capability_for;
use chrono::{DateTime, Utc};
use futures::{FutureExt, StreamExt};
use kubeclaw_broker::{KeyRing, TASK_EVENT_PURPOSE};
use kubeclaw_policy::PolicyEngine;
use kubeclaw_store::hook_config::include_result_for;
use kubeclaw_store::hook_names::{declared_spelling, HookKind};
use kubeclaw_store::hook_notice::{self as notice_store, NewNotice};
use kubeclaw_store::task::{self, TaskId, TaskRow, TaskStatus};
use kubeclaw_store::task_event_outbox::{self, OutboxRow};
use sqlx::PgPool;
use crate::supervise::PassResult;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;

pub const TASK_COMPLETE_HOOK: HookKind = HookKind::OnTaskComplete;
/// How often the worker ticks by default (`KUBECLAW_TASK_EVENT_TICK_SECS`, test-only, overrides it); the first pass runs at once
/// (rows left by a restart).
pub const TASK_EVENT_TICK: Duration = Duration::from_secs(5);
pub const TASK_EVENT_BATCH: i64 = 8;
/// Longer than the largest hook budget (`MAX_BUDGET_SECS`) plus room to queue the notice and finish the row: each delivery,
/// initialize included, is cut off at its hook budget.
pub const TASK_EVENT_LEASE: Duration = Duration::from_secs(150);
/// A failing row older than this is given up on (`max_age`). Lifecycle events keep seven days.
pub const TASK_EVENT_MAX_AGE: chrono::Duration = chrono::Duration::hours(24);
/// The payload's `event` member: one name for all four statuses.
pub const EVENT_NAME: &str = "task_completed";

#[derive(Clone)]
pub struct TaskEventDeps {
    pub pool: PgPool,
    pub client: Arc<dyn CapabilityClient>,
    pub keyring: Arc<KeyRing>,
    pub policy: Arc<dyn PolicyEngine>,
    pub identity_token_max_bytes: usize,
}

/// Rows 1 and 2 of the decision table: `Some(give-up reason)` when the task row cannot back an event. A cancelled task is as
/// terminal as a completed one.
pub fn precheck_task(task: Option<&TaskRow>) -> Option<&'static str> {
    match task {
        None => Some("task_missing"), // unreachable under the FK; defensive
        Some(t) if matches!(t.status, TaskStatus::Completed | TaskStatus::Failed | TaskStatus::TimedOut | TaskStatus::Cancelled) => None,
        Some(_) => Some("task_not_terminal"),
    }
}

fn rfc3339(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(chrono::SecondsFormat::Micros, true)
}

/// The `arguments` of the hook call, built from the LIVE task row (the status is the row's, never the outbox column) and the leased
/// outbox row. Returns `(arguments, result_included)`. `result` / `result_truncated` are present only when the row has a snapshot AND
/// the manifest still opts in (`include_result`); they are absent, never null. There is no `conversation_ref` anywhere. A cancelled
/// task carries `end_reason` and `actor` (the cancel-notice vocabulary, from the live row) and never a result, a cancel note or the
/// canceller's id.
pub fn build_payload(row: &OutboxRow, task: &TaskRow, include_result: bool) -> (serde_json::Value, bool) {
    let mut p = serde_json::json!({
        "event": EVENT_NAME,
        "event_id": row.event_id.to_string(),
        "occurred_at": rfc3339(row.occurred_at),
        "task_id": task.id.0.to_string(),
        "principal": task.principal.0.to_string(),
        "status": task.status.as_str(),
        "origin_capability": task.capability,
        "origin_tool": task.origin_tool,
        "channel_instance": task.channel_instance,
        "created_at": rfc3339(task.created_at),
        "ended_at": rfc3339(row.occurred_at),
        "progress_note": task.progress_note,
        "description": task.description,
    });
    let mut included = false;
    if task.status == TaskStatus::Cancelled {
        let (end_reason, actor) = super::cap_notice::pair_of(task);
        p["end_reason"] = serde_json::Value::String(end_reason.as_str().to_string());
        p["actor"] = serde_json::Value::String(actor.as_str().to_string());
        return (p, false);
    }
    if let (true, Some(text)) = (include_result, row.result_text.as_ref()) {
        p["result"] = serde_json::Value::String(text.clone());
        p["result_truncated"] = serde_json::Value::Bool(row.result_truncated.unwrap_or(false));
        included = true;
    }
    (p, included)
}

/// The fixed retry token for a failed mint (never a claim value or an error body).
pub fn mint_defer_token(e: &ClaimsMintError) -> &'static str {
    match e {
        ClaimsMintError::PrincipalUnavailable => "principal_unavailable",
        ClaimsMintError::TooLarge(_) => "identity_too_large",
        ClaimsMintError::Internal(_) => "identity_unavailable",
    }
}

/// The audit `reason` of a terminal mark (spec 4.5). `outcome` is `delivered`, `gave_up:<reason>` or `skipped:not_authorized`.
pub fn audit_reason(row: &OutboxRow, outcome: &str, attempts: i32, result_included: bool, last_error: Option<&str>) -> String {
    let mut s = format!(
        "task_event:{} task={} event_id={} outcome={outcome} attempts={attempts} result_included={result_included}",
        row.status, row.task_id, row.event_id
    );
    if let Some(e) = last_error {
        s.push_str(&format!(" last_error={e}"));
    }
    s
}

/// A terminal mark plus its audit row in ONE transaction (verb `admin`, resource `capability:<name>`, via `task_event`).
/// `gave_up_reason` `None` marks the row delivered. `Ok(false)`, writing no audit row, when the lease was lost; an audit error rolls
/// the mark back (the row is retried when its lease expires).
async fn finish(
    deps: &TaskEventDeps,
    row: &OutboxRow,
    gave_up_reason: Option<&str>,
    attempts: i32,
    result_included: bool,
    last_error: Option<&str>,
) -> anyhow::Result<bool> {
    let mut tx = deps.pool.begin().await?;
    let changed = match gave_up_reason {
        None => task_event_outbox::mark_delivered(&mut *tx, row.id, row.leased_until).await?,
        Some(r) => task_event_outbox::mark_gave_up(&mut *tx, row.id, row.leased_until, r).await?,
    };
    if !changed {
        return Ok(false);
    }
    let outcome = match gave_up_reason {
        None => "delivered".to_string(),
        Some("not_authorized") => "skipped:not_authorized".to_string(),
        Some(r) => format!("gave_up:{r}"),
    };
    kubeclaw_store::audit::insert_audit(
        &mut *tx,
        row.principal,
        "admin",
        &format!("capability:{}", row.capability),
        "allow",
        &audit_reason(row, &outcome, attempts, result_included, last_error),
        Some("task_event"),
    )
    .await?;
    tx.commit().await?;
    Ok(true)
}

async fn give_up(deps: &TaskEventDeps, row: &OutboxRow, reason: &str, attempts: i32, last_error: Option<&str>) -> Outcome {
    match finish(deps, row, Some(reason), attempts, false, last_error).await {
        Ok(true) => {
            crate::outbox_metrics::note_gave_up("task_event", 1);
            tracing::warn!(capability = %row.capability, task = %row.task_id, event_id = %row.event_id, reason, "task event given up");
            Outcome::GaveUp
        }
        Ok(false) => {
            tracing::warn!(id = row.id, "task event lease expired before give-up; result dropped");
            Outcome::Dropped
        }
        Err(e) => {
            tracing::error!(error = %e, id = row.id, "recording a task event give-up failed");
            Outcome::Error
        }
    }
}

/// A failed attempt or a deferral: retry with the lifecycle backoff, or give up `max_age` once the row is older than 24 h.
async fn failed(deps: &TaskEventDeps, row: &OutboxRow, token: &str) -> Outcome {
    let attempts_now = row.attempts + 1;
    match on_failure_with(row.attempts, row.occurred_at, Utc::now(), TASK_EVENT_MAX_AGE) {
        FailureDecision::GiveUp => give_up(deps, row, "max_age", attempts_now, Some(token)).await,
        FailureDecision::Retry { attempts, next_attempt_at } => {
            match task_event_outbox::mark_retry(&deps.pool, row.id, row.leased_until, attempts, next_attempt_at, token).await {
                Ok(true) => Outcome::Retried,
                Ok(false) => {
                    tracing::warn!(id = row.id, "task event lease expired before the retry was recorded; dropped");
                    Outcome::Dropped
                }
                Err(e) => {
                    tracing::error!(error = %e, id = row.id, "marking a task event for retry failed");
                    Outcome::Error
                }
            }
        }
    }
}

enum Early {
    GiveUp(&'static str),
    Defer(&'static str),
    /// A transient internal error (database, policy engine): retried with backoff like a deferral, so a persistent one reaches
    /// `max_age` instead of re-leasing forever. The underlying error is logged, never stored.
    Leave,
}

struct Prepared {
    task: TaskRow,
    endpoint: String,
    hook_name: &'static str,
    token: String,
    budget: Duration,
    include_result: bool,
}

/// Checks 1-12 of spec 4.4, in order, first match wins.
async fn prepare(deps: &TaskEventDeps, row: &OutboxRow) -> Result<Prepared, Early> {
    let blip = |what: &str, e: anyhow::Error| {
        tracing::error!(error = %e, id = row.id, "{what}");
        Early::Leave
    };
    let task = task::get_task(&deps.pool, TaskId(row.task_id)).await.map_err(|e| blip("loading the task for an event failed", e))?;
    if let Some(reason) = precheck_task(task.as_ref()) {
        return Err(Early::GiveUp(reason));
    }
    let task = task.expect("precheck_task returned None only for Some(task)");
    if !task::principal_is_active(&deps.pool, task.principal).await.map_err(|e| blip("reading the principal state failed", e))? {
        let erased = task_event_outbox::principal_erased(&deps.pool, task.principal.0).await.map_err(|e| blip("reading erased_at failed", e))?;
        return Err(if erased { Early::GiveUp("principal_erased") } else { Early::Defer("principal_not_active") });
    }
    if !super::delivery::channel_exists(&deps.pool, &task.channel_instance).await.map_err(|e| blip("channel lookup failed", e))? {
        return Err(Early::GiveUp("channel_missing"));
    }
    let manifest = kubeclaw_store::capability::load_capability_manifest(&deps.pool, &row.capability)
        .await
        .map_err(|e| blip("loading the capability for a task event failed", e))?;
    let Some(manifest) = manifest else { return Err(Early::GiveUp("capability_unregistered")) };
    // The outbox row stores no hook string: the spelling is resolved from the manifest NOW (it may differ from enqueue time).
    let Some(hook_name) = declared_spelling(&manifest.hooks, TASK_COMPLETE_HOOK) else { return Err(Early::GiveUp("hook_not_declared")) };
    // The principal's data is sent to this capability: it needs the capability-level grant under the TASK's channel ceiling.
    let allowed = authorize_capability_for(deps.policy.as_ref(), task.principal, &task.channel_instance, &manifest.name)
        .await
        .map_err(|e| blip("authorizing a task event failed", e))?;
    if !allowed {
        return Err(Early::GiveUp("not_authorized"));
    }
    let workload = format!("task_event:{}", manifest.name);
    let minted = mint_workload_identity(WorkloadIdentityRequest {
        pool: &deps.pool,
        keyring: &deps.keyring,
        principal: task.principal,
        context: ClaimsContext::Channel(&task.channel_instance),
        conversation_ref: "",
        audience: &manifest.name,
        decl: manifest.identity_claims.as_ref(),
        ttl: LIFECYCLE_TOKEN_TTL,
        max_bytes: deps.identity_token_max_bytes,
        workload: &workload,
        purpose: Some(TASK_EVENT_PURPOSE),
    })
    .await
    .map_err(|e| {
        tracing::warn!(capability = %manifest.name, reason = e.code(), "minting a task event identity failed");
        Early::Defer(mint_defer_token(&e))
    })?;
    Ok(Prepared {
        include_result: include_result_for(&manifest.hook_config, TASK_COMPLETE_HOOK),
        budget: manifest.hook_budget(TASK_COMPLETE_HOOK),
        endpoint: manifest.endpoint.clone(),
        hook_name,
        token: minted.token,
        task,
    })
}

async fn deliver_one(deps: &TaskEventDeps, row: OutboxRow) -> Outcome {
    let p = match prepare(deps, &row).await {
        Ok(p) => p,
        Err(Early::GiveUp(reason)) => return give_up(deps, &row, reason, row.attempts, None).await,
        Err(Early::Defer(token)) => return failed(deps, &row, token).await,
        Err(Early::Leave) => {
            // The row's state must progress (attempts, backoff, the 24 h give-up that nulls the snapshot); the pass still reports an error.
            return match failed(deps, &row, "internal_error").await {
                Outcome::Retried => Outcome::Error,
                other => other,
            };
        }
    };
    let (payload, result_included) = build_payload(&row, &p.task, p.include_result);
    // No delegation, no user-credential header and no request `_meta`: the call is out of band and never affects the task row. It goes
    // through `call_tool_with_meta` (byte-identical to `call_tool` on the wire) only so the RESULT's `_meta` can be read.
    let call = tokio::time::timeout(
        p.budget,
        deps.client.call_tool_with_meta(&p.endpoint, &p.token, p.hook_name, payload, None, None, &CallContext::default()),
    )
    .await;
    let (call, meta) = match call {
        Ok(Ok(outcome)) => (Ok(Ok(outcome.result)), outcome.meta),
        Ok(Err(e)) => (Ok(Err(e)), None),
        Err(elapsed) => (Err(elapsed), None),
    };
    // Hook notices (docs/specs/2026-10-30-v2-hook-notices.md 4.5): read from a result the capability RETURNED, ok or `isError`; `meta`
    // is None on a timeout or a transport error. Queued BEFORE the outbox row is finished: a crash in between redelivers the event and
    // the `event:<id>:<cap>` dedupe key absorbs the duplicate. The delivery outcome below is judged exactly as before.
    if let Some(text) = read_notice_for(&row.capability, p.hook_name, meta.as_ref()) {
        queue_notice(deps, &row, &p.task, text).await;
    }
    let outcome = match call {
        Err(_elapsed) => Err("timeout".to_string()),
        Ok(r) => delivery_outcome(&r),
    };
    match outcome {
        Ok(()) => match finish(deps, &row, None, row.attempts + 1, result_included, None).await {
            Ok(true) => Outcome::Delivered,
            Ok(false) => {
                tracing::warn!(id = row.id, "task event lease expired before the result was recorded; dropped");
                Outcome::Dropped
            }
            Err(e) => {
                tracing::error!(error = %e, id = row.id, "recording a task event delivery failed");
                Outcome::Error
            }
        },
        Err(token) => failed(deps, &row, &token).await,
    }
}

/// `true` for a task whose conversation shows no notice: a child (a capability's own background run) has no conversation turn to
/// notify (the outbox never holds one, and this is the belt); an `erased:` conversation reference is what `store::conversation::erase`
/// leaves and the worker would drop the notice; the system API channel has no adapter to show one
/// (docs/specs/2026-12-02-v2-agent-run-api.md 10.3), as `turn::notice` does; a task cancelled because its conversation was deleted
/// has no conversation left to show it in.
fn skips_notice(task: &TaskRow) -> bool {
    task.parent_task_id.is_some()
        || task.conversation_ref.starts_with("erased:")
        || task.channel_instance == kubeclaw_store::registry::API_CHANNEL_INSTANCE
        || (task.status == TaskStatus::Cancelled && task.cancel_reason.as_deref() == Some("conversation_deleted"))
}

/// Queues the capability's notice for the task's own conversation. A task whose conversation was erased (the `erased:` placeholder
/// `store::conversation::erase` leaves in `conversation_ref`) gets none: the worker would drop it; neither does a task of the system API channel (no adapter). A store failure is logged with ids
/// only (never the text) and changes nothing else: the event is delivered and recorded as usual.
async fn queue_notice(deps: &TaskEventDeps, row: &OutboxRow, task: &TaskRow, text: String) {
    if skips_notice(task) {
        return;
    }
    let notice = NewNotice {
        principal: task.principal.0,
        capability: row.capability.clone(),
        hook: TASK_COMPLETE_HOOK.slash().to_string(),
        channel_instance: task.channel_instance.clone(),
        conversation_ref: task.conversation_ref.clone(),
        turn_ref: None,
        text,
        dedupe_key: notice_store::event_dedupe_key(row.event_id, &row.capability),
    };
    if let Err(e) = notice_store::enqueue(&deps.pool, &[notice]).await {
        tracing::error!(error = ?e, id = row.id, event_id = %row.event_id, "queueing a task-complete notice failed; it is lost");
    }
}

/// One pass: lease up to `TASK_EVENT_BATCH` due rows and deliver them with `DELIVERY_CONCURRENCY`.
pub async fn deliver_pass(deps: &TaskEventDeps) -> anyhow::Result<PassReport> {
    let rows = task_event_outbox::lease_due(&deps.pool, TASK_EVENT_BATCH, TASK_EVENT_LEASE.as_secs() as i64).await?;
    let outcomes: Vec<Outcome> = futures::stream::iter(rows)
        .map(|row| deliver_one(deps, row))
        .buffer_unordered(DELIVERY_CONCURRENCY)
        .collect()
        .await;
    let mut report = PassReport::default();
    for o in outcomes {
        match o {
            Outcome::Delivered => report.delivered += 1,
            Outcome::Retried => report.retried += 1,
            Outcome::GaveUp => report.gave_up += 1,
            Outcome::Dropped => report.dropped += 1,
            Outcome::Error => report.errors += 1,
        }
    }
    Ok(report)
}

/// Same loop as `lifecycle::spawn_lifecycle_worker`: the first pass at once, a panic inside a pass is logged and the loop continues.
pub fn spawn_task_event_worker(deps: TaskEventDeps, every: Duration) -> tokio::task::JoinHandle<()> {
    crate::supervise::spawn_loop("task_event_worker", move |handle| async move {
        let mut tick = tokio::time::interval(every);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            match AssertUnwindSafe(deliver_pass(&deps)).catch_unwind().await {
                Ok(Ok(report)) => {
                    handle.pass(PassResult::Ok);
                    if report != PassReport::default() {
                        tracing::info!(?report, "task event delivery pass");
                    }
                }
                Ok(Err(e)) => {
                    handle.pass(PassResult::Failed);
                    tracing::error!(error = %e, "task event delivery pass failed")
                }
                Err(panic) => {
                    handle.pass(PassResult::Panicked);
                    tracing::error!(panic = %crate::panic_message(&*panic), "task event delivery pass panicked; continuing")
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use kubeclaw_store::task::{DeliveryStatus, TaskId};
    use kubeclaw_store::PrincipalId;
    use uuid::Uuid;

    fn at(micros: i64) -> DateTime<Utc> {
        Utc.timestamp_opt(1_800_000_000, 0).unwrap() + chrono::Duration::microseconds(micros)
    }

    fn task_row(status: TaskStatus) -> TaskRow {
        TaskRow {
            id: TaskId(Uuid::parse_str("0b9a1f9e-1c5e-4d52-9a3e-7f1d2c3b4a5d").unwrap()),
            source: "capability".into(), capability: "echo".into(), external_id: "scan-1".into(),
            principal: PrincipalId(Uuid::parse_str("1b9a1f9e-1c5e-4d52-9a3e-7f1d2c3b4a5d").unwrap()),
            channel_instance: "http-1".into(), conversation_ref: "SECRET-adapter-native-ref".into(), conversation_id: None,
            origin_turn_id: "t1".into(), description: "scan example.org".into(), status, delivery: DeliveryStatus::Pending,
            delivery_attempts: 0, delivery_reason: None, next_attempt_at: None, created_at: at(-3_600_000_000),
            deadline_at: at(3_600_000_000), ended_at: Some(at(123_456)), delivered_at: None, cancelled_by: None, cancel_reason: None,
            result_is_error: Some(false), result_preview: Some("p".into()), result_content: None, result_filtered: kubeclaw_store::task::ResultFiltered::None, nested_calls: 0,
            cap_notified_at: None, cap_notify_attempts: 0, cap_notify_next_at: None, notice_sent_at: None, progress_note: Some("halfway".into()),
            progress_at: None, cancel_note: None, origin_tool: Some("start_scan".into()), group_id: None, result_pruned_at: None, parent_task_id: None, budget_tokens: None, budget_cost_microusd: None, spent_tokens: 0, spent_cost_microusd: 0, username: None,
        }
    }

    fn outbox_row(status: &str, text: Option<&str>) -> OutboxRow {
        OutboxRow {
            id: 7, event_id: Uuid::parse_str("6f1d2c3b-4a5d-4e52-8a3e-0b9a1f9e1c5e").unwrap(),
            task_id: Uuid::parse_str("0b9a1f9e-1c5e-4d52-9a3e-7f1d2c3b4a5d").unwrap(),
            principal: Uuid::parse_str("1b9a1f9e-1c5e-4d52-9a3e-7f1d2c3b4a5d").unwrap(),
            capability: "notifier".into(), status: status.into(), occurred_at: at(123_456), attempts: 0,
            leased_until: at(150_000_000), result_text: text.map(str::to_string), result_truncated: text.map(|_| false),
        }
    }

    #[test]
    fn the_task_event_lease_outlasts_the_largest_budget() {
        // 10 s of room to queue the notice and finish the row after a delivery that used its whole budget.
        assert!(TASK_EVENT_LEASE >= Duration::from_secs(kubeclaw_store::hook_config::MAX_BUDGET_SECS as u64 + 10));
    }

    #[test]
    fn the_constants_are_the_specified_values() {
        assert_eq!(TASK_EVENT_TICK, Duration::from_secs(5));
        assert_eq!(TASK_EVENT_BATCH, 8);
        assert_eq!(TASK_EVENT_LEASE, Duration::from_secs(150));
        assert_eq!(TASK_EVENT_MAX_AGE, chrono::Duration::hours(24));
        assert_eq!(crate::lifecycle::LIFECYCLE_MAX_AGE, chrono::Duration::days(7), "lifecycle keeps its seven days");
        assert_eq!(EVENT_NAME, "task_completed");
        assert_eq!(TASK_COMPLETE_HOOK, HookKind::OnTaskComplete);
        assert_eq!(TASK_COMPLETE_HOOK.dotted(), "kubeclaw.on_task_complete");
    }

    #[test]
    fn the_payload_has_exactly_the_documented_keys_and_validates_against_the_schema() {
        let (p, included) = build_payload(&outbox_row("completed", None), &task_row(TaskStatus::Completed), false);
        assert!(!included);
        kubeclaw_proto::validate(kubeclaw_proto::SchemaKind::HookOnTaskCompleteArgs, &p).unwrap();
        let mut keys: Vec<&str> = p.as_object().unwrap().keys().map(String::as_str).collect();
        keys.sort();
        assert_eq!(keys, ["channel_instance", "created_at", "description", "ended_at", "event", "event_id", "occurred_at",
            "origin_capability", "origin_tool", "principal", "progress_note", "status", "task_id"]);
        assert_eq!(p["event"], "task_completed");
        assert_eq!(p["event_id"], "6f1d2c3b-4a5d-4e52-8a3e-0b9a1f9e1c5e");
        assert_eq!(p["task_id"], "0b9a1f9e-1c5e-4d52-9a3e-7f1d2c3b4a5d");
        assert_eq!(p["principal"], "1b9a1f9e-1c5e-4d52-9a3e-7f1d2c3b4a5d");
        assert_eq!((p["origin_capability"].as_str(), p["origin_tool"].as_str()), (Some("echo"), Some("start_scan")));
        assert_eq!((p["channel_instance"].as_str(), p["description"].as_str(), p["progress_note"].as_str()),
                   (Some("http-1"), Some("scan example.org"), Some("halfway")));
        // RFC 3339 UTC with microseconds and a Z; ended_at is the same instant as occurred_at
        assert_eq!(p["occurred_at"], "2027-01-15T08:00:00.123456Z");
        assert_eq!(p["ended_at"], p["occurred_at"]);
        assert!(p["created_at"].as_str().unwrap().ends_with('Z'));
        // the adapter-native conversation reference is deliberately not sent anywhere
        assert!(p.get("conversation_ref").is_none());
        assert!(!p.to_string().contains("SECRET-adapter-native-ref"));
        // no result keys at all (never null)
        assert!(p.get("result").is_none() && p.get("result_truncated").is_none());
    }

    #[test]
    fn a_job_has_a_null_origin_tool_and_the_status_comes_from_the_live_row_not_the_outbox() {
        let mut t = task_row(TaskStatus::TimedOut);
        t.origin_tool = None;
        t.progress_note = None;
        t.source = "job".into();
        t.capability = "slow".into();
        let (p, _) = build_payload(&outbox_row("completed", None), &t, false);
        assert_eq!(p["origin_tool"], serde_json::Value::Null);
        assert_eq!(p["progress_note"], serde_json::Value::Null);
        assert_eq!(p["origin_capability"], "slow", "the TOOL name for a Job");
        assert_eq!(p["status"], "timed_out", "the outbox status column is audit-only");
        kubeclaw_proto::validate(kubeclaw_proto::SchemaKind::HookOnTaskCompleteArgs, &p).unwrap();
    }

    #[test]
    fn result_is_sent_only_when_the_row_has_text_and_the_manifest_still_opts_in() {
        let with_text = outbox_row("completed", Some("found 3 issues"));
        let t = task_row(TaskStatus::Completed);
        let (p, included) = build_payload(&with_text, &t, true);
        assert!(included);
        assert_eq!((p["result"].as_str(), p["result_truncated"].as_bool()), (Some("found 3 issues"), Some(false)));
        kubeclaw_proto::validate(kubeclaw_proto::SchemaKind::HookOnTaskCompleteArgs, &p).unwrap();
        // manifest flag turned off after enqueue: the snapshot is not sent
        let (p, included) = build_payload(&with_text, &t, false);
        assert!(!included && p.get("result").is_none() && p.get("result_truncated").is_none());
        // flag on but no snapshot (a timeout, or a row enqueued before the flag): absent, never null
        let (p, included) = build_payload(&outbox_row("timed_out", None), &t, true);
        assert!(!included && p.get("result").is_none() && p.get("result_truncated").is_none());
        // the truncation flag is carried
        let mut cut = outbox_row("completed", Some("abc"));
        cut.result_truncated = Some(true);
        assert_eq!(build_payload(&cut, &t, true).0["result_truncated"], true);
    }

    #[test]
    fn precheck_accepts_cancelled_and_still_refuses_running() {
        assert_eq!(precheck_task(None), Some("task_missing"));
        assert_eq!(precheck_task(Some(&task_row(TaskStatus::Running))), Some("task_not_terminal"));
        for s in [TaskStatus::Completed, TaskStatus::Failed, TaskStatus::TimedOut, TaskStatus::Cancelled] {
            assert_eq!(precheck_task(Some(&task_row(s))), None, "{s:?}");
        }
    }

    fn cancelled_row(reason: &str, by: Option<&str>) -> TaskRow {
        let mut t = task_row(TaskStatus::Cancelled);
        t.cancel_reason = Some(reason.into());
        t.cancelled_by = by.map(str::to_string);
        t.cancel_note = Some("SECRET-note".into());
        t
    }

    #[test]
    fn build_payload_adds_end_reason_and_actor_only_for_cancelled() {
        let u = "11111111-1111-1111-1111-111111111111";
        let table: [(TaskRow, &str, &str); 8] = [
            (cancelled_row("cancelled", Some(&format!("tool:{u}"))), "cancelled", "user"),
            (cancelled_row("cancelled", Some(&format!("api:{u}"))), "cancelled", "user"),
            (cancelled_row("cancelled", Some(&format!("admin:{u}"))), "cancelled", "operator"),
            (cancelled_row("cancelled", Some("capability-self:scanner")), "cancelled", "capability"),
            (cancelled_row("capability_removed", None), "capability_removed", "operator"),
            (cancelled_row("tasks_undeclared", None), "tasks_undeclared", "operator"),
            (cancelled_row("conversation_deleted", None), "conversation_deleted", "user"),
            (cancelled_row("quota", None), "refused", "system"),
        ];
        for (t, end_reason, actor) in table {
            // a snapshot and include_result must not leak a result into a cancel
            let (p, included) = build_payload(&outbox_row("cancelled", Some("SECRET-result")), &t, true);
            assert!(!included);
            assert_eq!((p["end_reason"].as_str(), p["actor"].as_str()), (Some(end_reason), Some(actor)), "{p}");
            assert_eq!(p["status"], "cancelled");
            for k in ["result", "result_truncated", "cancel_note", "cancelled_by", "deadline"] {
                assert!(p.get(k).is_none(), "{k}: {p}");
            }
            assert!(!p.to_string().contains("SECRET"));
            assert_eq!(p["event"], "task_completed");
        }
        for s in [TaskStatus::Completed, TaskStatus::Failed, TaskStatus::TimedOut] {
            let (p, _) = build_payload(&outbox_row("completed", None), &task_row(s), true);
            assert!(p.get("end_reason").is_none() && p.get("actor").is_none(), "{s:?}: {p}");
        }
    }

    #[test]
    fn the_event_vocabulary_is_the_notice_vocabulary() {
        let end_reasons = ["cancelled", "capability_removed", "tasks_undeclared", "conversation_deleted", "refused", "other"];
        let actors = ["user", "operator", "capability", "system"];
        let cases = [
            ("cancelled", Some("tool:x")), ("cancelled", Some("api:x")), ("cancelled", Some("admin:x")),
            ("cancelled", Some("capability-self:c")), ("cancelled", Some("capability:x")), ("cancelled", Some("system:principal_erased")),
            ("cancelled", None), ("capability_removed", None), ("tasks_undeclared", None), ("conversation_deleted", None),
            ("quota", None), ("anonymous", None), ("task_limit", None), ("something_new", None),
        ];
        for (reason, by) in cases {
            let (p, _) = build_payload(&outbox_row("cancelled", None), &cancelled_row(reason, by), false);
            let (e, a) = (p["end_reason"].as_str().unwrap(), p["actor"].as_str().unwrap());
            assert!(end_reasons.contains(&e), "{reason} {by:?}: {e}");
            assert!(actors.contains(&a), "{reason} {by:?}: {a}");
        }
    }

    #[test]
    fn queue_notice_skips_a_conversation_deleted_cancel() {
        assert!(skips_notice(&cancelled_row("conversation_deleted", None)));
        // controls: a user cancel queues; each other rule still skips
        assert!(!skips_notice(&cancelled_row("cancelled", Some("tool:x"))));
        assert!(!skips_notice(&task_row(TaskStatus::Completed)));
        let mut child = cancelled_row("cancelled", Some("tool:x"));
        child.parent_task_id = Some(Uuid::nil());
        assert!(skips_notice(&child));
        let mut erased = cancelled_row("cancelled", Some("tool:x"));
        erased.conversation_ref = "erased:principal".into();
        assert!(skips_notice(&erased));
        let mut api = cancelled_row("cancelled", Some("tool:x"));
        api.channel_instance = kubeclaw_store::registry::API_CHANNEL_INSTANCE.into();
        assert!(skips_notice(&api));
    }

    #[test]
    fn mint_failures_map_to_fixed_tokens() {
        use crate::principal_claims::ClaimsMintError as E;
        let too_large = kubeclaw_broker::within_token_budget("x".repeat(100).as_str(), 10).unwrap_err();
        assert_eq!(mint_defer_token(&E::PrincipalUnavailable), "principal_unavailable");
        assert_eq!(mint_defer_token(&E::TooLarge(too_large)), "identity_too_large");
        assert_eq!(mint_defer_token(&E::Internal(anyhow::anyhow!("db down: secret@example.com"))), "identity_unavailable");
        let re = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
        for t in ["principal_unavailable", "identity_too_large", "identity_unavailable", "principal_not_active", "timeout", "tool_error"] {
            assert!(re(t), "{t}");
        }
    }

    #[test]
    fn the_audit_reason_has_the_documented_shape() {
        let row = outbox_row("failed", None);
        assert_eq!(
            audit_reason(&row, "delivered", 1, false, None),
            "task_event:failed task=0b9a1f9e-1c5e-4d52-9a3e-7f1d2c3b4a5d event_id=6f1d2c3b-4a5d-4e52-8a3e-0b9a1f9e1c5e outcome=delivered attempts=1 result_included=false"
        );
        assert_eq!(
            audit_reason(&row, "gave_up:max_age", 9, false, Some("timeout")),
            "task_event:failed task=0b9a1f9e-1c5e-4d52-9a3e-7f1d2c3b4a5d event_id=6f1d2c3b-4a5d-4e52-8a3e-0b9a1f9e1c5e outcome=gave_up:max_age attempts=9 result_included=false last_error=timeout"
        );
        assert!(audit_reason(&row, "skipped:not_authorized", 0, false, None).contains("outcome=skipped:not_authorized attempts=0"));
        assert!(audit_reason(&row, "delivered", 2, true, None).ends_with("result_included=true"));
    }

    #[test]
    fn the_hook_is_never_offered_to_the_model() {
        let mut tools: Vec<crate::capability::McpTool> = TASK_COMPLETE_HOOK
            .spellings()
            .iter()
            .map(|n| crate::capability::McpTool { name: (*n).to_string(), description: String::new(), input_schema: serde_json::json!({"type": "object"}), title: None, output_schema: None, annotations: None })
            .collect();
        tools.push(crate::capability::McpTool { name: "task_complete_events".into(), description: String::new(), input_schema: serde_json::json!({"type": "object"}), title: None, output_schema: None, annotations: None });
        let admitted = crate::capability::tool_policy::admit_capability_tools("cap", None, tools);
        let names: Vec<&str> = admitted.kept.iter().map(|(q, _)| q.as_str()).collect();
        assert_eq!(names, vec!["cap__task_complete_events"], "control: the ordinary tool stays, both spellings of the hook are dropped");
    }
}
