//! The start of a capability's BACKGROUND agent run (docs/specs/2026-12-22-v2-capability-background-runs.md 5.1, 5.2): a capability
//! holding a Task-mode delegation starts a run under its own running task. The gateway (`POST /v1/agent-runs` with `background: true`)
//! authenticates, validates the body and the manifest's `uses.agents`; everything after that is here, behind
//! [`AgentLauncher::start_background`](super::launcher::AgentLauncher::start_background).
//!
//! The order is what the guarantees rest on, and it is the external API's (`api.rs`):
//!
//! 0. (in `start_under_lock`, after the idempotency state) a read-only pre-check of the parent: running, the capability's, time left,
//!    child count, nested-call budget. Its refusals answer the same outcomes as step 6 and spend nothing; step 6 stays authoritative.
//! 1. the parent task row is read (existence, conversation, channel, origin turn; its status, source and capability are the store
//!    transaction's to decide, in step 6);
//! 2. the per-principal start lock (`StartLockKind::Capability`; a start of the external API does not wait for it);
//! 3. the idempotency state: a key whose run exists is REPLAYED without authorizing again (read-only, the caller's own run under a live
//!    Task token); a key whose run is gone is burned;
//! 4. admission (`admit_core`, origin `CapabilityTask`): `tool:kubeclaw/run_agent`, `agent:<profile>`, the profile, the attachments, the
//!    read-only caps, then the `agent_run` quota;
//! 5. the `task_create` quota;
//! 6. the atomic store start (`create_task_supervised` with a `ParentLink`): the parent's state, deadline, child count and nested-call
//!    budget are enforced in the one transaction that inserts the child, and a refusal there writes NOTHING (a retry with the same key
//!    is not burned);
//!    The `pending` `agent_run` row is inserted in that same transaction (`create_task_with_run`), so a crash, a failed insert or a
//!    dropped request leaves either both rows or neither: no child task without a run ever holds a slot to its deadline;
//! 7. the audit row and the wake.
//!
//! The whole start runs in a spawned task, so a request that is dropped cannot stop it between the commit and the audit row.

use super::api::{RACE_PAUSE, RACE_READS};
use super::launcher::TurnAgentLauncher;
use super::{
    admit_for_capability_task, profile_snapshot, CapabilityTaskAdmit, CapabilityTaskStart,
};
use crate::quota::{self, QuotaDecision, QuotaKind};
use crate::target_scope_metrics::{record_start, StartOutcome};
use crate::turn::{TurnContext, TurnDeps, TurnKind};
use kubeclaw_store::agent_run::{
    self, ApiRun, ChildRun, ChildRunState, NewRun, RunStatus, StartLockTimeout, StartedBy,
};
use kubeclaw_store::conversation::ConversationId;
use kubeclaw_store::task::{self, CreateOutcome, NewTask, ParentLink, ScopeStart, TaskId, TaskRow};
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use std::sync::Arc;
use uuid::Uuid;

/// The namespace of the idempotent run ids of capability-started runs. A constant forever: changing it would change every id, so a retry
/// of an earlier start would no longer find its run.
pub const CAPABILITY_RUN_NAMESPACE: Uuid =
    Uuid::from_u128(0x2c7e_91a4_5b38_5f06_8d12_e4a7_30c9_b65d);

/// The parent task must have at least this many seconds left for a child to start.
pub const MIN_PARENT_REMAINING_SECS: i64 = 30;

/// `UUIDv5(CAPABILITY_RUN_NAMESPACE, "<capability>\0<principal>\0<parent_task>\0<key>\0<profile>")`: the run id of an idempotent start. Every
/// part is in the name, so another capability's, user's, task's or profile's key never collides, and the NUL separators keep
/// `("ab", "c")` apart from `("a", "bc")`.
pub fn capability_run_id(
    capability: &str,
    principal: Uuid,
    parent_task: Uuid,
    key: &str,
    profile: &str,
) -> Uuid {
    Uuid::new_v5(
        &CAPABILITY_RUN_NAMESPACE,
        format!("{capability}\0{principal}\0{parent_task}\0{key}\0{profile}").as_bytes(),
    )
}

/// What the gateway hands the launcher: identity from the verified claims and the parent task row, the validated body, and the manifest's
/// ceiling and nested-call limit.
#[derive(Debug, Clone)]
pub struct BackgroundRunRequest {
    pub principal: PrincipalId,
    /// `capability:<name>`, validated by the start.
    pub via: String,
    /// The capability's running task the run is started under.
    pub parent_task: TaskId,
    pub profile: String,
    pub task: String,
    pub attachments: Vec<String>,
    pub deadline_seconds: Option<u64>,
    /// The `Idempotency-Key` header (already validated); `None` starts a fresh run every time.
    pub idempotency_key: Option<String>,
    /// The manifest's `uses.agents` `tools` ceiling for this profile; `None` for a plain-name entry or an object entry without `tools`.
    pub ceiling: Option<Vec<String>>,
    /// The manifest's `uses.agents` `approvals` opt-in for this profile, read once at start and stored as the run's
    /// `approval_reachable`; the start body can never set it.
    pub approvals: bool,
    /// `GatewayConfig.max_nested_calls_per_task`: the parent's nested-call budget (a start spends one).
    pub max_nested_calls: u32,
    /// The body's `target_scope`, canonical. Only the capability start path carries one; the model and API-key starts never do.
    pub target_scope: Option<kubeclaw_broker::TargetScope>,
    /// The manifest entry's `scoped: true`: a task with no scope refuses this start.
    pub scope_required: bool,
    /// The body's `max_iterations`: lowers the profile's model-call limit for this run (stored in its profile snapshot).
    pub max_iterations: Option<u32>,
}

/// How a start ended.
#[derive(Debug)]
pub enum BackgroundRunOutcome {
    /// 202: this call started the run.
    Started(Box<ChildRun>),
    /// 200: the key's run already existed; its CURRENT state.
    Replayed(Box<ChildRun>),
    /// 403: the model path's fixed refusal. `audited`: the policy check already wrote the deny row; when false the gateway writes it.
    NotAvailable { text: String, audited: bool },
    /// 403 `permission_error` / `not_permitted` (the text names the quota and the retry delay).
    Quota(String),
    /// 429 `capacity_reached` with `Retry-After: 5`; the gateway puts `capacity_reached: ` before this text, which names which cap.
    Capacity(String),
    /// The parent task is gone, ended, of another capability or past its deadline.
    ParentNotRunning,
    /// The parent has under 30 seconds left.
    DeadlineTooClose,
    /// `KUBECLAW_AGENT_MAX_PER_TASK` runs of this task are running.
    TooManyRuns,
    /// The parent's nested-call budget is spent.
    TaskBudget,
    /// 409 `idempotency_key_used`: the key's run is gone.
    KeyUsed,
    /// 409 `request_in_progress`: a start of this user (or with this key) has not finished.
    RequestInProgress,
    /// 503 `start_busy`: every start slot of the process is taken by other users' starts.
    StartBusy,
    /// 503 `database_busy`: a deadlock or lock timeout; nothing was written.
    DatabaseBusy,
    /// No launcher is wired.
    Unavailable,
    /// 400 `target_scope_required`: the entry is `scoped: true` and the task has no scope.
    TargetScopeRequired,
    /// 409 `target_scope_conflict`: the task has a different scope.
    TargetScopeConflict,
    /// 409 `target_scope_too_late`: an unscoped run already started under the task.
    TargetScopeTooLate,
    /// 400 `invalid_max_iterations`: the body's `max_iterations` is above the profile's effective limit; nothing was spent.
    MaxIterationsAbove,
    /// 500: an internal failure (logged); nothing is left running.
    Internal,
}

impl TurnAgentLauncher {
    /// The detached start (see the module doc). `Err` is an internal failure; a database lock failure is `DatabaseBusy`.
    async fn start_capability_background(
        &self,
        req: BackgroundRunRequest,
    ) -> anyhow::Result<BackgroundRunOutcome> {
        let deps = &*self.deps;
        // The authorizations below are actions: the engine must audit.
        kubeclaw_policy::require_auditing(deps.policy.as_ref())?;
        let capability = capability_of(&req.via)?.to_string();
        let Some(parent) = resolve_parent(deps, &req).await? else {
            return Ok(BackgroundRunOutcome::ParentNotRunning);
        };
        let run_id = match &req.idempotency_key {
            Some(key) => {
                capability_run_id(&capability, req.principal.0, parent.id.0, key, &req.profile)
            }
            None => Uuid::new_v4(),
        };
        let lock = match agent_run::lock_start(
            &deps.pool,
            &self.start_gate,
            agent_run::StartLockKind::Capability,
            req.principal.0,
            self.start_wait,
        )
        .await?
        {
            Ok(lock) => lock,
            Err(StartLockTimeout::SamePrincipal) => {
                return Ok(BackgroundRunOutcome::RequestInProgress)
            }
            Err(StartLockTimeout::Busy) => return Ok(BackgroundRunOutcome::StartBusy),
        };
        let outcome = self.start_under_lock(&req, &parent, run_id).await;
        lock.unlock().await;
        outcome
    }

    /// Everything after the start lock: the idempotency state, admission, the quota, the child task, the run row.
    async fn start_under_lock(
        &self,
        req: &BackgroundRunRequest,
        parent: &TaskRow,
        run_id: Uuid,
    ) -> anyhow::Result<BackgroundRunOutcome> {
        let deps = &*self.deps;
        if req.idempotency_key.is_some() {
            if let Some(outcome) = self.key_outcome(req, parent, run_id).await? {
                return Ok(outcome);
            }
        }
        // Read-only, before any authorization, quota token or listing: a refusal the parent alone decides spends nothing.
        let depth = match self.precheck(req, parent).await? {
            Ok(depth) => depth,
            Err(outcome) => return Ok(outcome),
        };
        let ctx = parent_context(req, parent);
        let adm = match admit(deps, &ctx, req, parent, run_id).await? {
            Ok(adm) => adm,
            Err(outcome) => return Ok(outcome),
        };
        if let Some(outcome) = consume_task_quota(deps, req, parent).await? {
            return Ok(outcome);
        }
        let new_run = pending_run(req, parent, &ctx, &adm, depth);
        // The start lock serialises this principal's starts, so the parent's scope cannot change between this read and the create.
        let sets_scope = req.target_scope.is_some()
            && task::target_scope_of(&deps.pool, parent.id)
                .await?
                .is_none();
        let child = match self
            .create_child(req, parent, &ctx, &adm, &new_run, depth)
            .await?
        {
            Ok(row) => row,
            Err(outcome) => return Ok(outcome),
        };
        let run = self
            .finish_start(req, parent, (&adm, &child, &new_run), sets_scope)
            .await;
        Ok(BackgroundRunOutcome::Started(Box::new(run)))
    }

    /// The parent's state read without a lock (not running, deadline floor, child cap, nested-call budget), answering the outcomes the
    /// start transaction answers. An optimisation only: the transaction (`create_child`) stays authoritative for a change that lands after
    /// this read. `Ok(Ok(depth))` is the parent's chain depth.
    async fn precheck(
        &self,
        req: &BackgroundRunRequest,
        parent: &TaskRow,
    ) -> anyhow::Result<Result<u32, BackgroundRunOutcome>> {
        let limits = self.deps.turn_control.agent_run_limits();
        let scope_json = scope_json(req);
        let link = parent_link(req, parent, limits, scope_json.as_ref())?;
        let checked = task::precheck_parent(
            &self.deps.pool,
            req.principal,
            parent.conversation_id.unwrap_or_default(),
            &parent.channel_instance,
            &parent.conversation_ref,
            &link,
        )
        .await?;
        let depth = match checked {
            Ok(depth) => depth,
            Err(refused) => {
                return Ok(Err(refused_create(
                    refused,
                    self.deps.turn_control.max_running_tasks_per_principal(),
                )))
            }
        };
        // D1 (subagent hardening): the child carries the depth of the turn that created the parent, and a parent past the limit starts
        // nothing, as `start_agent` refuses a turn past it, so a follow-up chain cannot reach a run through a capability's task.
        if depth > limits.max_chain_depth {
            return Ok(Err(BackgroundRunOutcome::NotAvailable {
                text: super::CHAIN_LIMIT_REACHED.to_string(),
                audited: false,
            }));
        }
        Ok(Ok(depth))
    }

    /// For a start that sent a key: `Some` ends the start (the replayed run, or the burned key), `None` means the id is free.
    async fn key_outcome(
        &self,
        req: &BackgroundRunRequest,
        parent: &TaskRow,
        run_id: Uuid,
    ) -> anyhow::Result<Option<BackgroundRunOutcome>> {
        let pool = &self.deps.pool;
        match agent_run::capability_run_state(pool, run_id, req.principal.0, parent.id.0).await? {
            ChildRunState::Existing(_) => Ok(Some(
                match agent_run::child_run_owned(pool, run_id, parent.id.0, req.principal.0).await?
                {
                    Some(run) => BackgroundRunOutcome::Replayed(Box::new(run)),
                    // Deleted between the two reads: the key is burned now.
                    None => BackgroundRunOutcome::KeyUsed,
                },
            )),
            // The run row is gone but the task `agent:<id>` remains and task keys are unique forever: the key is burned. Under the start
            // lock no start of THIS principal is in flight, so a task still running with no run row is one whose process died between the
            // task insert and the run insert, from before the atomic start: dead weight that would hold a running-task slot to its
            // deadline, so it is cancelled here.
            ChildRunState::Burned => {
                self.cancel_orphan(req, run_id).await;
                Ok(Some(BackgroundRunOutcome::KeyUsed))
            }
            ChildRunState::Free => Ok(None),
        }
    }

    async fn cancel_orphan(&self, req: &BackgroundRunRequest, run_id: Uuid) {
        let pool = &self.deps.pool;
        match task::get_task(pool, TaskId(run_id)).await {
            Ok(Some(t))
                if t.principal == req.principal && t.status == task::TaskStatus::Running =>
            {
                if let Err(error) =
                    task::cancel_task_labelled(pool, t.id, req.principal, &req.via, &req.via).await
                {
                    tracing::warn!(?error, task = %t.id.0, "could not cancel the orphan task of a burned capability run key");
                }
            }
            Ok(_) => {}
            Err(error) => tracing::warn!(
                ?error,
                "could not read the task of a burned capability run key"
            ),
        }
    }

    /// The atomic store start. `Err(outcome)` is a refusal that wrote nothing.
    async fn create_child(
        &self,
        req: &BackgroundRunRequest,
        parent: &TaskRow,
        ctx: &TurnContext,
        adm: &super::AgentAdmission,
        new_run: &NewRun,
        chain_depth: u32,
    ) -> anyhow::Result<Result<TaskRow, BackgroundRunOutcome>> {
        let run_id = adm.run_id;
        let deps = &*self.deps;
        let limits = deps.turn_control.agent_run_limits();
        let Some(deadline_seconds) = adm.deadline else {
            anyhow::bail!("a background admission carries its deadline");
        };
        let external_id = task::agent_external_id(run_id);
        let description = crate::task::agent::agent_description(&adm.profile.name, &adm.task);
        let scope_json = scope_json(req);
        let created = task::create_task_with_run(
            &deps.pool,
            &NewTask {
                chain_depth,
                source: "agent",
                id: Some(run_id),
                global_cap: Some(i64::from(limits.max_background)),
                capability: &adm.profile.name,
                external_id: &external_id,
                principal: req.principal,
                channel_instance: &ctx.channel_instance,
                conversation_ref: &ctx.conversation_ref,
                conversation_id: ctx.conversation.0,
                origin_turn_id: &parent.origin_turn_id,
                description: &description,
                deadline_seconds,
                refuse: None,
                origin_tool: None,
                parent: Some(parent_link(req, parent, limits, scope_json.as_ref())?),
                scope_from: Some(parent.id.0),
                budget: None,
                max_running_per_principal: deps.turn_control.max_running_tasks_per_principal(),
            },
            // class X: started through the gateway, no owning turn, so no fence; the run row goes in the same transaction
            new_run,
            deps.background.instance_id(),
            deps.background.agent_lease(),
        )
        .await?;
        Ok(match created {
            CreateOutcome::Created(row) => Ok(row),
            // A concurrent start with the same key won the id.
            CreateOutcome::Existing(_) => Err(self.resolve_key_race(req, parent, run_id).await?),
            other => Err(refused_create(
                other,
                self.deps.turn_control.max_running_tasks_per_principal(),
            )),
        })
    }

    /// The loser of the task-insert race: the winner's task and run rows commit together, so the run is normally there already; a few
    /// reads (100 ms apart) cover the winner's read-back. A found row is the replay, otherwise the client retries (409 `request_in_progress`).
    async fn resolve_key_race(
        &self,
        req: &BackgroundRunRequest,
        parent: &TaskRow,
        run_id: Uuid,
    ) -> anyhow::Result<BackgroundRunOutcome> {
        let pool = &self.deps.pool;
        for read in 0..RACE_READS {
            if read > 0 {
                tokio::time::sleep(RACE_PAUSE).await;
            }
            if let ChildRunState::Existing(_) =
                agent_run::capability_run_state(pool, run_id, req.principal.0, parent.id.0).await?
            {
                if let Some(run) =
                    agent_run::child_run_owned(pool, run_id, parent.id.0, req.principal.0).await?
                {
                    return Ok(BackgroundRunOutcome::Replayed(Box::new(run)));
                }
            }
        }
        Ok(BackgroundRunOutcome::RequestInProgress)
    }

    /// After the commit of the task and its run: the audit row, the wake and the run view.
    async fn finish_start(
        &self,
        req: &BackgroundRunRequest,
        parent: &TaskRow,
        (adm, child, new_run): (&super::AgentAdmission, &TaskRow, &NewRun),
        sets_scope: bool,
    ) -> ChildRun {
        let deps = &*self.deps;
        crate::task::audit_task(&deps.pool, child, "allow", "task created").await;
        if let (true, Some(scope)) = (sets_scope, &req.target_scope) {
            let text = format!(
                "target scope set: {} targets, {}",
                scope.targets.len(),
                scope.hash12()
            );
            crate::task::audit_task(&deps.pool, parent, "allow", &text).await;
        }
        deps.background.wake_agents();
        // A failed read after the run exists must not turn into a 500: the view falls back to one built from the insert's inputs.
        let run =
            agent_run::child_run_owned(&deps.pool, adm.run_id, parent.id.0, req.principal.0).await;
        match run {
            Ok(Some(run)) => {
                record_start(started_outcome(sets_scope, run.target_scope.is_some()));
                run
            }
            other => {
                tracing::warn!(?other, run = %adm.run_id, "reading back the run just started failed; answering from the insert's inputs");
                let run = ApiRun::fresh(new_run, adm.run_id, child.created_at, child.deadline_at);
                let target_scope = fallback_scope(&deps.pool, req, parent, adm.run_id).await;
                record_start(started_outcome(sets_scope, target_scope.is_some()));
                ChildRun {
                    run,
                    parent_id: parent.id.0,
                    parent_external_id: parent.external_id.clone(),
                    result_pruned: false,
                    pending_approval_id: None,
                    progress_note: None,
                    progress_at: None,
                    target_scope,
                }
            }
        }
    }
}

/// How a created start decided the scope: the body set it, the run took the task's, or there is none.
fn started_outcome(sets_scope: bool, scoped: bool) -> StartOutcome {
    match (sets_scope, scoped) {
        (true, _) => StartOutcome::Set,
        (false, true) => StartOutcome::Inherited,
        (false, false) => StartOutcome::Unscoped,
    }
}

/// The scope of the child just started, for the view built from the insert's inputs: the stored pair, or, when that read fails too,
/// what this start sent (the scope it set, rooted at the parent) so a failed read never shows a scoped run as unscoped when the
/// body named the scope.
async fn fallback_scope(
    pool: &sqlx::PgPool,
    req: &BackgroundRunRequest,
    parent: &TaskRow,
    run_id: Uuid,
) -> Option<(Uuid, Value)> {
    match task::target_scope_of(pool, TaskId(run_id)).await {
        Ok(stored) => stored,
        Err(error) => {
            tracing::warn!(?error, run = %run_id, "reading the scope of the run just started failed");
            req.target_scope
                .as_ref()
                .map(|scope| (parent.id.0, scope.canonical_json()))
        }
    }
}

/// The parent link of a start: the limits the store enforces in the start transaction and reads in the pre-check.
fn parent_link<'a>(
    req: &'a BackgroundRunRequest,
    parent: &TaskRow,
    limits: &crate::turn::control::AgentRunLimits,
    scope_json: Option<&'a Value>,
) -> anyhow::Result<ParentLink<'a>> {
    Ok(ParentLink {
        id: parent.id,
        capability: capability_of(&req.via)?,
        max_children: i64::from(limits.max_per_task),
        max_nested_calls: i32::try_from(req.max_nested_calls).unwrap_or(i32::MAX),
        min_remaining_secs: MIN_PARENT_REMAINING_SECS,
        scope: match scope_json {
            Some(scope) => ScopeStart::Set(scope),
            None => ScopeStart::Inherit {
                required: req.scope_required,
            },
        },
    })
}

/// The body's scope as the canonical JSON the store compares and stores.
fn scope_json(req: &BackgroundRunRequest) -> Option<Value> {
    req.target_scope
        .as_ref()
        .map(kubeclaw_broker::TargetScope::canonical_json)
}

/// The capability name of a `capability:<name>` via; anything else is a programming error of the caller.
fn capability_of(via: &str) -> anyhow::Result<&str> {
    match via.strip_prefix("capability:") {
        Some(name) if crate::agent_names::valid_capability_name(name) => Ok(name),
        _ => anyhow::bail!(
            "start_background was handed a malformed via {via:?}; expected capability:<name>"
        ),
    }
}

/// Step 1: the parent row, or `None` for a task that does not exist, is not the caller's or has no conversation. Whether it is still
/// running, a capability task of `via` and has time left is the store transaction's decision.
async fn resolve_parent(
    deps: &TurnDeps,
    req: &BackgroundRunRequest,
) -> anyhow::Result<Option<TaskRow>> {
    let parent = task::get_task(&deps.pool, req.parent_task).await?;
    Ok(parent.filter(|p| p.principal == req.principal && p.conversation_id.is_some()))
}

/// The context admission runs under: the parent's conversation and channel, no turn (`TurnKind::Scheduled`), `started_via` = the capability.
fn parent_context(req: &BackgroundRunRequest, parent: &TaskRow) -> TurnContext {
    TurnContext {
        conversation: ConversationId(parent.conversation_id.unwrap_or_default()),
        principal: req.principal,
        channel_instance: parent.channel_instance.clone(),
        conversation_ref: parent.conversation_ref.clone(),
        turn_id: crate::TurnId(Uuid::new_v4().to_string()),
        origin: crate::secrets::resolve::TurnOrigin::not_direct(),
        native_identity: None,
        native_message_id: None,
        kind: TurnKind::Scheduled,
        started_via: Some(Arc::from(req.via.as_str())),
    }
}

/// Step 4: the admission core, mapped to this start's refusals.
async fn admit(
    deps: &TurnDeps,
    ctx: &TurnContext,
    req: &BackgroundRunRequest,
    parent: &TaskRow,
    run_id: Uuid,
) -> anyhow::Result<Result<super::AgentAdmission, BackgroundRunOutcome>> {
    let mut arguments = json!({"profile": req.profile, "task": req.task});
    if let Some(d) = req.deadline_seconds {
        arguments["deadline_seconds"] = json!(d);
    }
    if !req.attachments.is_empty() {
        arguments["attachments"] = json!(req.attachments);
    }
    // Under the start lock, as the `sets_scope` read is: the body's scope, or the parent's stored one.
    let scoped = req.target_scope.is_some()
        || task::target_scope_of(&deps.pool, parent.id)
            .await?
            .is_some();
    let admitted = admit_for_capability_task(
        deps,
        ctx,
        CapabilityTaskStart {
            via: &req.via,
            run_id,
            ceiling: req.ceiling.as_deref(),
            approvals: req.approvals,
            scope_task: parent.parent_task_id.unwrap_or(parent.id.0),
            scoped,
            max_iterations: req.max_iterations,
        },
        &arguments,
    )
    .await?;
    Ok(match admitted {
        CapabilityTaskAdmit::Admitted(adm) => Ok(*adm),
        CapabilityTaskAdmit::Refused(text) => Err(BackgroundRunOutcome::NotAvailable {
            text,
            audited: false,
        }),
        CapabilityTaskAdmit::Denied(text) => Err(BackgroundRunOutcome::NotAvailable {
            text,
            audited: true,
        }),
        CapabilityTaskAdmit::Quota(text) => Err(BackgroundRunOutcome::Quota(text)),
        CapabilityTaskAdmit::Capacity(text) => Err(BackgroundRunOutcome::Capacity(text)),
        CapabilityTaskAdmit::MaxIterationsAbove => Err(BackgroundRunOutcome::MaxIterationsAbove),
    })
}

/// Step 5: the `task_create` quota, charged like any task start and refused before the task row, so no row or key is burned. The quota tokens it took stay spent (a refused start costs quota).
async fn consume_task_quota(
    deps: &TurnDeps,
    req: &BackgroundRunRequest,
    parent: &TaskRow,
) -> anyhow::Result<Option<BackgroundRunOutcome>> {
    Ok(
        match quota::check_and_consume(
            &deps.pool,
            &req.principal,
            Some(&parent.channel_instance),
            QuotaKind::TaskCreate,
        )
        .await?
        {
            QuotaDecision::Allow => None,
            QuotaDecision::Exceeded { retry_after_secs } => Some(BackgroundRunOutcome::Quota(
                quota::exceeded_message("task_create", retry_after_secs),
            )),
            QuotaDecision::AnonymousDenied => Some(BackgroundRunOutcome::Quota(
                quota::ANONYMOUS_DENIED_MESSAGE.to_string(),
            )),
        },
    )
}

/// The refusal of a store start that did not create a row. Explicit for every variant, so a new one must be placed.
fn refused_create(outcome: CreateOutcome, limit: i64) -> BackgroundRunOutcome {
    match outcome {
        CreateOutcome::ParentNotRunning => BackgroundRunOutcome::ParentNotRunning,
        CreateOutcome::ParentDeadlineTooClose => BackgroundRunOutcome::DeadlineTooClose,
        CreateOutcome::TooManyChildren => BackgroundRunOutcome::TooManyRuns,
        CreateOutcome::TaskBudgetExceeded => BackgroundRunOutcome::TaskBudget,
        CreateOutcome::InUse => BackgroundRunOutcome::KeyUsed,
        CreateOutcome::TaskLimit => BackgroundRunOutcome::Capacity(format!(
            "too many running background tasks (limit {limit})"
        )),
        CreateOutcome::CapacityReached => {
            BackgroundRunOutcome::Capacity(crate::task::agent::AGENT_CAPACITY_TEXT.to_string())
        }
        CreateOutcome::TargetScopeRequired => {
            record_start(StartOutcome::Required);
            BackgroundRunOutcome::TargetScopeRequired
        }
        CreateOutcome::TargetScopeConflict => {
            record_start(StartOutcome::Conflict);
            BackgroundRunOutcome::TargetScopeConflict
        }
        CreateOutcome::TargetScopeTooLate => {
            record_start(StartOutcome::TooLate);
            BackgroundRunOutcome::TargetScopeTooLate
        }
        // `Created` and `Existing` are decided by the caller; a born-cancelled row never comes back for a start with a parent.
        CreateOutcome::Created(_) | CreateOutcome::Existing(_) | CreateOutcome::Refused { .. } => {
            tracing::error!(
                "a capability run start got an outcome that cannot occur for a start with a parent"
            );
            BackgroundRunOutcome::Internal
        }
    }
}

/// The `pending` run row of an admitted start.
fn pending_run(
    req: &BackgroundRunRequest,
    parent: &TaskRow,
    ctx: &TurnContext,
    adm: &super::AgentAdmission,
    chain_depth: u32,
) -> NewRun {
    NewRun {
        chain_depth,
        started_by: StartedBy::Capability,
        started_via: Some(req.via.clone()),
        approval_reachable: req.approvals,
        run_depth: 0,
        parent_run_id: None,
        api_key: None,
        id: Some(adm.run_id),
        profile: adm.profile.name.clone(),
        mode: "background".to_string(),
        principal: req.principal.0,
        conversation_id: ctx.conversation.0,
        channel_instance_id: ctx.channel_instance.clone(),
        conversation_ref: ctx.conversation_ref.clone(),
        parent_turn_id: parent.origin_turn_id.clone(),
        parent_tool_use_id: String::new(),
        task_id: Some(adm.run_id),
        status: RunStatus::Pending,
        profile_snapshot: profile_snapshot(&adm.profile),
        effective_tools: Value::from(adm.effective.clone()),
        model: adm.profile.model.clone(),
        task_text: adm.task.clone(),
        attachments: adm.attachments.clone(),
    }
}

impl TurnAgentLauncher {
    /// [`AgentLauncher::start_background`](super::launcher::AgentLauncher::start_background) for the production launcher: detached, so a
    /// client that disconnects drops THIS future and cannot interrupt a start between the commit and the audit row.
    pub(super) async fn start_background_detached(
        &self,
        request: BackgroundRunRequest,
    ) -> BackgroundRunOutcome {
        let launcher = self.share();
        let started = tokio::spawn(async move {
            match launcher.start_capability_background(request).await {
                Ok(outcome) => outcome,
                Err(error) if task::is_lock_failure(&error) => {
                    tracing::warn!(
                        ?error,
                        "a capability agent run start hit a database lock failure"
                    );
                    BackgroundRunOutcome::DatabaseBusy
                }
                Err(error) => {
                    tracing::error!(?error, "a capability agent run failed to start");
                    BackgroundRunOutcome::Internal
                }
            }
        })
        .await;
        started.unwrap_or_else(|error| {
            tracing::error!(?error, "a capability agent run start task did not finish");
            BackgroundRunOutcome::Internal
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::turn::agent::background_deadline;

    #[test]
    fn capability_run_id_stable_and_distinct() {
        let (a, b) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let base = capability_run_id("echo", a, b, "key", "general");
        assert_eq!(
            base,
            capability_run_id("echo", a, b, "key", "general"),
            "deterministic"
        );
        assert_eq!(base.get_version_num(), 5);
        assert_eq!(base.get_variant(), uuid::Variant::RFC4122);
        for other in [
            capability_run_id("other", a, b, "key", "general"),
            capability_run_id("echo", b, b, "key", "general"),
            capability_run_id("echo", a, a, "key", "general"),
            capability_run_id("echo", a, b, "key2", "general"),
            capability_run_id("echo", a, b, "key", "other"),
        ] {
            assert_ne!(base, other);
        }
        assert_ne!(base, super::super::api::api_run_id(a, "key", "general"));
        // The separators keep ("ab", "c") apart from ("a", "bc").
        assert_ne!(
            capability_run_id("echo", a, b, "ab", "c"),
            capability_run_id("echo", a, b, "a", "bc")
        );
        assert_ne!(
            capability_run_id("ab", a, b, "c", "p"),
            capability_run_id("a", a, b, "bc", "p")
        );
    }

    #[test]
    fn background_deadline_clamps() {
        // No request: the profile's default, clamped into 30..=86400, then bounded by the maximum.
        assert_eq!(background_deadline(None, 3600, 86_400), 3600);
        assert_eq!(background_deadline(None, 29, 86_400), 30);
        assert_eq!(background_deadline(None, 0, 86_400), 30);
        assert_eq!(background_deadline(None, -5, 86_400), 30);
        assert_eq!(background_deadline(None, 86_401, 86_400), 86_400);
        assert_eq!(background_deadline(None, 3600, 600), 600);
        // A request overrides the default and is bounded by the maximum.
        assert_eq!(background_deadline(Some(45), 3600, 86_400), 45);
        assert_eq!(background_deadline(Some(86_400), 3600, 600), 600);
    }
}
