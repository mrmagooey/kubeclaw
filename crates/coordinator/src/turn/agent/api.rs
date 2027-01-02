//! The start of the external agent-run API (docs/specs/2026-12-02-v2-agent-run-api.md 8.2): an authenticated user starts a background run
//! from the admin listener. The route (`admin/agent_run_api.rs`) authenticates, applies the gate and validates the body; everything after
//! that is `start_api`, behind the [`ApiRunStarter`] trait so the admin state holds only a `Weak` of it (as the gateway does for
//! `AgentLauncher`).
//!
//! The checks run in the order of spec 8.2, and the order is what the guarantees rest on:
//!
//! - the whole start (from the idempotency lookup to the `agent_run` insert) runs under a per-principal session advisory lock
//!   (`agent_run::lock_api_start`), in a detached task, so another API start of the same user never interleaves and a dropped request
//!   cannot stop a start half way;
//! - the idempotency lookup comes BEFORE any quota, cap or conversation, so a retry touches nothing;
//! - every refusal (profile, API cap, headroom, `agent_run` quota, `task_create` quota) comes BEFORE `create_task`, and every read-only
//!   one before the first quota token is taken, so a refusal never
//!   writes a born-cancelled task row, which would burn the key for good (task keys are unique forever);
//! - the conversation is created only after those, and removed again (`delete_orphan`) only when THIS request created it and the start
//!   failed before the run row existed.
//!
//! Metrics: `start` records `kubeclaw_agent_api_runs_total` for every outcome the starter decides (`started`, `replayed`, `denied`, `capped`,
//! `quota`, `conflict`, `unavailable`, `error`). The route records only what it decides itself: `invalid` (a 400 after the gate) and
//! `unavailable` when no live starter exists.

use super::launcher::TurnAgentLauncher;
use super::run_metrics;
use super::{
    admit_for_api, profile_snapshot, ApiAdmit, ApiStart, StartGuard, API_VIA, START_AGENT_TOOL,
};
use crate::quota::{self, QuotaDecision, QuotaKind};
use crate::turn::{TurnContext, TurnDeps, TurnKind};
use kubeclaw_policy::{AuthzRequest, Decision, ResourceRef, Verb};
use kubeclaw_store::agent_run::{
    self, ApiRun, ApiRunState, BoundTask, NewRun, RunStatus, StartedBy,
};
use kubeclaw_store::conversation::{self, ApiConversation, ConversationId};
use kubeclaw_store::registry::{API_CHANNEL_INSTANCE, API_CHANNEL_TYPE};
use kubeclaw_store::task::{self, CreateOutcome, NewTask};
use kubeclaw_store::{ChannelInstanceId, PrincipalId};
use serde_json::json;
use std::time::Duration;
use uuid::Uuid;

/// The namespace of the idempotent run ids: `UUIDv5(API_RUN_NAMESPACE, "<principal>\0<key>\0<profile>")`. A constant forever: changing it
/// would change every id, so a retry of an earlier start would no longer find its run.
pub const API_RUN_NAMESPACE: Uuid = Uuid::from_u128(0x6b1f_0c52_8a3e_5d47_9e21_4c7a_b3d0_f18a);

/// The resource every start authorizes first (`invoke api:agent_runs`, channel `kubeclaw-api`, `via` `api`).
pub const API_RUNS_RESOURCE: &str = "api:agent_runs";
/// The resource a direct tool call (`POST /v1/tool-calls`) needs, for the user and in the API channel's ceiling.
pub const API_TOOL_CALLS_RESOURCE: &str = "api:tool_calls";
/// The resource kind a task-bound direct tool call needs (`invoke task_call:<capability>`, for the user and in the API channel's
/// ceiling; docs/specs/2027-01-01-v2-task-bound-tool-calls.md D2). Nothing grants it by default.
pub const TASK_CALL_KIND: &str = "task_call";
/// The text of the 403 `task_not_permitted`.
pub const TASK_NOT_PERMITTED_TEXT: &str =
    "this account may not bind tool calls to that capability's tasks";
/// The text of the 404 `not_found` (`field: bound_task`): one text for an unknown, ended, foreign or disabled-owner task.
pub const BOUND_TASK_NOT_FOUND_TEXT: &str =
    "no running task of that capability has this external id";

/// The text of the 403 for a start the user or the channel's ceiling does not allow.
pub const NOT_PERMITTED_TEXT: &str = "this account may not start agent runs through the API";
/// The text of the 409 for a key whose run no longer exists (the task key is unique forever).
pub const KEY_USED_TEXT: &str =
    "this Idempotency-Key was used for a run that no longer exists; use a new key";
/// The text of the 409 for a concurrent start with the same key whose run is not visible yet.
pub const IN_PROGRESS_TEXT: &str = "a request with this Idempotency-Key is still starting; retry";
/// The text of the 409 for a start that waited out another start of the same user (no key is mentioned: none may have been sent).
pub const START_IN_PROGRESS_TEXT: &str = "another start by this user is still running; retry";
/// The text of the 503 for a start that found every start slot of the process taken by other users' starts.
pub const START_BUSY_TEXT: &str = "too many agent runs are starting at once; retry shortly";
/// The `Retry-After` of that 503, in seconds.
pub const START_BUSY_RETRY_AFTER_SECS: u64 = 2;
/// The text of the 429 for the API's own per-user cap.
pub const TOO_MANY_RUNS_TEXT: &str = "too many agent runs are in progress; wait for one to finish";
/// The text of the 503 for a missing `kubeclaw-api` instance.
pub const UNAVAILABLE_TEXT: &str = "the agent runs API is not available";

/// The reads of the race resolution (a loser of `create_task` waits for the winner's `agent_run` row) and the pause between them.
pub(super) const RACE_READS: u32 = 3;
pub(super) const RACE_PAUSE: Duration = Duration::from_millis(100);

/// How long a start waits for its principal's start lock before answering 409 `request_in_progress`.
pub const START_LOCK_WAIT: Duration = Duration::from_secs(10);

/// What the route hands the starter: the authenticated user, the `Idempotency-Key` header (already validated: 1 to 128 visible ASCII
/// characters) and the validated body.
#[derive(Debug, Clone)]
pub struct ApiStartRequest {
    pub principal: PrincipalId,
    pub idempotency_key: Option<String>,
    pub start: ApiStart,
    /// The id of the API key that authenticated the request (`None` for a session): recorded on the run it starts.
    pub api_key: Option<Uuid>,
}

/// A start that did not produce a run. The route maps `status` (an HTTP status), `code` and `text` to the error body; no refusal wrote
/// a task row (a race that lost `create_task` is `KeyUsed` and is the only refusal that burns the key).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiRefusal {
    /// 403 `api_not_permitted`: `invoke api:agent_runs` was denied (user grant or channel ceiling); the deny row is written.
    NotPermitted,
    /// 409 `idempotency_key_used`: the key's run is gone (or lost a race for the id).
    KeyUsed,
    /// 403 `agent_not_available`: an unknown, forbidden or wrong-mode profile, a model no longer allowed or an inactive principal.
    AgentNotAvailable,
    /// 429 `too_many_runs`: the per-user cap of non-terminal API runs.
    TooManyRuns,
    /// 429 `quota_exceeded`: the `agent_run` or `task_create` quota (the text names it and the retry delay).
    Quota(String),
    /// 429 `capacity_reached`: the shared 20 running tasks per user or the global background cap (the text names which).
    Capacity(String),
    /// 409 `request_in_progress`: a concurrent start with the same key has not made its run visible yet.
    RequestInProgress,
    /// 409 `request_in_progress`: this user's earlier start still held the start lock when the 10 s budget ran out (the text names no key).
    StartInProgress,
    /// 503 `start_busy` with `Retry-After`: the process-wide start gate stayed full of other users' starts for the whole budget.
    StartBusy,
    /// 503 `agent_run_api_unavailable`: the `kubeclaw-api` instance does not exist.
    Unavailable,
    /// 400 `invalid_max_iterations`: the start's `max_iterations` is above the profile's effective limit (not revealed). Nothing was
    /// spent and the key is not burned.
    MaxIterationsAbove,
    /// 403 `task_not_permitted`: a task-bound direct tool call whose caller lacks `invoke task_call:<capability>` (user or ceiling; the
    /// deny row is written), or binds to another user's task without being an integration user.
    TaskNotPermitted,
    /// 404 `not_found` (`field: bound_task`): no running capability task of that capability has that external id (or its user is not an
    /// active human user), also when it stopped between the check and the insert. Nothing was written.
    BoundTaskNotFound,
}

impl ApiRefusal {
    pub fn status(&self) -> u16 {
        match self {
            ApiRefusal::NotPermitted
            | ApiRefusal::AgentNotAvailable
            | ApiRefusal::TaskNotPermitted => 403,
            ApiRefusal::BoundTaskNotFound => 404,
            ApiRefusal::KeyUsed | ApiRefusal::RequestInProgress | ApiRefusal::StartInProgress => {
                409
            }
            ApiRefusal::TooManyRuns | ApiRefusal::Quota(_) | ApiRefusal::Capacity(_) => 429,
            ApiRefusal::Unavailable | ApiRefusal::StartBusy => 503,
            ApiRefusal::MaxIterationsAbove => 400,
        }
    }

    pub fn code(&self) -> &'static str {
        match self {
            ApiRefusal::NotPermitted => "api_not_permitted",
            ApiRefusal::KeyUsed => "idempotency_key_used",
            ApiRefusal::AgentNotAvailable => "agent_not_available",
            ApiRefusal::TooManyRuns => "too_many_runs",
            ApiRefusal::Quota(_) => "quota_exceeded",
            ApiRefusal::Capacity(_) => "capacity_reached",
            ApiRefusal::RequestInProgress | ApiRefusal::StartInProgress => "request_in_progress",
            ApiRefusal::StartBusy => "start_busy",
            ApiRefusal::Unavailable => "agent_run_api_unavailable",
            ApiRefusal::MaxIterationsAbove => "invalid_max_iterations",
            ApiRefusal::TaskNotPermitted => "task_not_permitted",
            ApiRefusal::BoundTaskNotFound => "not_found",
        }
    }

    pub fn text(&self) -> String {
        match self {
            ApiRefusal::NotPermitted => NOT_PERMITTED_TEXT.to_string(),
            ApiRefusal::KeyUsed => KEY_USED_TEXT.to_string(),
            ApiRefusal::AgentNotAvailable => super::PROFILE_NOT_AVAILABLE.to_string(),
            ApiRefusal::TooManyRuns => TOO_MANY_RUNS_TEXT.to_string(),
            ApiRefusal::Quota(text) | ApiRefusal::Capacity(text) => text.clone(),
            ApiRefusal::RequestInProgress => IN_PROGRESS_TEXT.to_string(),
            ApiRefusal::StartInProgress => START_IN_PROGRESS_TEXT.to_string(),
            ApiRefusal::StartBusy => START_BUSY_TEXT.to_string(),
            ApiRefusal::Unavailable => UNAVAILABLE_TEXT.to_string(),
            ApiRefusal::MaxIterationsAbove => super::MAX_ITERATIONS_ABOVE_PROFILE.to_string(),
            ApiRefusal::TaskNotPermitted => TASK_NOT_PERMITTED_TEXT.to_string(),
            ApiRefusal::BoundTaskNotFound => BOUND_TASK_NOT_FOUND_TEXT.to_string(),
        }
    }

    /// The `kubeclaw_agent_api_runs_total` outcome of this refusal.
    pub fn metric_outcome(&self) -> &'static str {
        match self {
            ApiRefusal::NotPermitted
            | ApiRefusal::AgentNotAvailable
            | ApiRefusal::TaskNotPermitted
            | ApiRefusal::BoundTaskNotFound => "denied",
            ApiRefusal::KeyUsed | ApiRefusal::RequestInProgress | ApiRefusal::StartInProgress => {
                "conflict"
            }
            ApiRefusal::TooManyRuns | ApiRefusal::Capacity(_) => "capped",
            ApiRefusal::Quota(_) => "quota",
            ApiRefusal::Unavailable | ApiRefusal::StartBusy => "unavailable",
            ApiRefusal::MaxIterationsAbove => "invalid",
        }
    }
}

/// How a start ended. The metric is already recorded for every variant.
#[derive(Debug)]
pub enum ApiStartOutcome {
    /// 202: this call started the run; the row is read back (status `pending`).
    Started(Box<ApiRun>),
    /// 200: the key's run already existed; the CURRENT row (the repeated body is not compared).
    Replayed(Box<ApiRun>),
    Refused(ApiRefusal),
    /// 500: a database or internal failure (logged); nothing is left running.
    Internal,
}

/// What the admin state holds (as a `Weak`) to start API runs.
#[async_trait::async_trait]
pub trait ApiRunStarter: Send + Sync {
    async fn start(&self, request: ApiStartRequest) -> ApiStartOutcome;

    /// The tools `principal` could call through `POST /v1/tool-calls` now (`discovery::callable_tools`): no audit row, nothing spent.
    async fn callable_tools(
        &self,
        principal: PrincipalId,
        filter: &super::discovery::ToolFilter,
    ) -> anyhow::Result<Vec<super::discovery::ToolOffer>>;

    /// The agent profiles `principal` could name on `POST /v1/agent-runs` now (`discovery::startable_profiles`).
    async fn startable_profiles(
        &self,
        principal: PrincipalId,
    ) -> anyhow::Result<Vec<super::discovery::ProfileOffer>>;
}

/// `UUIDv5(API_RUN_NAMESPACE, "<principal>\0<key>\0<profile>")`: the run id of an idempotent start. Another user's key never collides with
/// this user's (the principal is part of the name), which is what lets the conversation ref `run:<id>` stand without an owner check.
pub fn api_run_id(principal: Uuid, key: &str, profile: &str) -> Uuid {
    Uuid::new_v5(
        &API_RUN_NAMESPACE,
        format!("{principal}\0{key}\0{profile}").as_bytes(),
    )
}

/// The synthetic context admission and dispatch run under: `TurnKind::Scheduled`, not direct, no native ids, and a NIL conversation
/// placeholder. Admission never reads `ctx.conversation` (the run's conversation is created later, and the run executes under
/// `background_context`); `api_admission_never_reads_the_conversation` pins that.
pub fn api_context(principal: PrincipalId, run_id: Uuid) -> TurnContext {
    TurnContext {
        conversation: ConversationId(Uuid::nil()),
        principal,
        channel_instance: API_CHANNEL_INSTANCE.to_string(),
        conversation_ref: format!("run:{run_id}"),
        turn_id: crate::TurnId(Uuid::new_v4().to_string()),
        origin: crate::secrets::resolve::TurnOrigin::not_direct(),
        native_identity: None,
        native_message_id: None,
        kind: TurnKind::Scheduled,
        started_via: None,
    }
}

/// Step 2: `invoke api:agent_runs` under the channel `kubeclaw-api` with `via` `api` (audited allow or deny).
pub(super) async fn authorize_start(
    policy: &dyn kubeclaw_policy::PolicyEngine,
    principal: PrincipalId,
    resource: &str,
) -> anyhow::Result<bool> {
    let decision = policy
        .authorize(&AuthzRequest {
            principal,
            verb: Verb::Invoke,
            resource: ResourceRef(resource.to_string()),
            channel: Some(ChannelInstanceId(API_CHANNEL_INSTANCE.to_string())),
            via: Some(API_VIA.to_string()),
            rationale: None,
            agent_run: None,
        })
        .await?;
    Ok(matches!(decision, Decision::Allow))
}

/// The id and the current name of the API key that starts a run, read BEFORE anything is created: the run row carries them from its
/// insert (C3 reads a NULL `api_key_id` as "no key scope", so attribution must never be best effort). A failed read, or a key row
/// that is gone, refuses the start with an internal error and creates nothing.
async fn resolve_api_key(
    deps: &TurnDeps,
    principal: PrincipalId,
    key: Option<Uuid>,
) -> anyhow::Result<Option<(Uuid, String)>> {
    let Some(key) = key else { return Ok(None) };
    match kubeclaw_store::api_key::get(&deps.pool, principal.0, key).await {
        Ok(Some(row)) => Ok(Some((key, row.name))),
        Ok(None) => anyhow::bail!("the API key that starts a run no longer exists"),
        Err(error) => Err(error.context("reading the API key that starts a run")),
    }
}

/// A started conversation the failure paths may have to remove: only one THIS request created (an `Existing` one belongs to the winner of
/// a race, or to an earlier attempt that a retry now completes).
async fn drop_created_conversation(deps: &TurnDeps, conversation: Uuid, created: bool) {
    if !created {
        return;
    }
    if let Err(error) = conversation::delete_orphan(&deps.pool, conversation).await {
        tracing::warn!(?error, %conversation, "could not remove the conversation of a failed API run start");
    }
}

impl TurnAgentLauncher {
    /// Spec 8.2 steps 1 to 13. `Err` is an internal failure (the caller answers 500); every refusal is a typed outcome.
    pub(crate) async fn start_api(&self, req: ApiStartRequest) -> anyhow::Result<ApiStartOutcome> {
        let deps = &*self.deps;
        // An action is authorized below: the engine must audit (never the non-auditing dry-run view).
        kubeclaw_policy::require_auditing(deps.policy.as_ref())?;
        let ApiStartRequest {
            principal,
            idempotency_key,
            start,
            api_key,
        } = req;
        use ApiStartOutcome::Refused;

        // The system instance is the anchor of every run: without it (deleted by an operator; there is no re-create mid-process) the API is
        // unavailable, before anything is authorized or written.
        if kubeclaw_store::registry::get_channel_instance(&deps.pool, API_CHANNEL_INSTANCE)
            .await?
            .is_none()
        {
            return Ok(Refused(ApiRefusal::Unavailable));
        }

        // 1. The run id: deterministic with a key, so a retry names the same run; random without one.
        let run_id = match &idempotency_key {
            Some(key) => api_run_id(principal.0, key, &start.profile),
            None => Uuid::new_v4(),
        };
        let ctx = api_context(principal, run_id);

        // 2. May this user start API runs at all (user grant AND the channel's ceiling)?
        // A direct tool call is its own permission (`api:tool_calls`): being allowed to start agent runs does not include it, nor the reverse.
        let resource = if start.tool_call.is_some() {
            API_TOOL_CALLS_RESOURCE
        } else {
            API_RUNS_RESOURCE
        };
        if !authorize_start(deps.policy.as_ref(), principal, resource).await? {
            return Ok(Refused(ApiRefusal::NotPermitted));
        }
        // 2b. A task-bound call also needs `invoke task_call:<capability>` (user AND ceiling, audited), checked BEFORE any task row is read,
        // so the existence of a task is only ever revealed to a holder of the grant.
        if let Some(bound) = &start.bound_task {
            let resource = format!("{TASK_CALL_KIND}:{}", bound.capability);
            if !authorize_start(deps.policy.as_ref(), principal, &resource).await? {
                return Ok(Refused(ApiRefusal::TaskNotPermitted));
            }
        }

        // From here to the `agent_run` insert the principal's starts are serialized by a session advisory lock on a dedicated connection: the
        // API cap count, the headroom read, the same-key race and the conversation cleanup are exact against another API start of the
        // same user. The wait is bounded (the same-user wait happens in process, before the gate permit, so it holds nothing scarce): a
        // start that waits out a same-user start is the 409 `request_in_progress`; one that finds the gate's permits all taken by other
        // users' starts is the 503 `start_busy`.
        let lock = match agent_run::lock_api_start(
            &deps.pool,
            &self.start_gate,
            principal.0,
            START_LOCK_WAIT,
        )
        .await?
        {
            Ok(lock) => lock,
            Err(agent_run::StartLockTimeout::SamePrincipal) => {
                return Ok(Refused(ApiRefusal::StartInProgress))
            }
            Err(agent_run::StartLockTimeout::Busy) => return Ok(Refused(ApiRefusal::StartBusy)),
        };
        let outcome = match resolve_api_key(deps, principal, api_key).await {
            Ok(key) => {
                self.start_locked(
                    principal,
                    idempotency_key.is_some(),
                    &start,
                    run_id,
                    &ctx,
                    key,
                )
                .await
            }
            Err(error) => Err(error),
        };
        lock.unlock().await;
        outcome
    }

    /// Step 3 for a start that sent an idempotency key: `Some` ends the start (the replayed run, or the burned key), `None` means the id is free.
    async fn idempotency_outcome(
        &self,
        principal: PrincipalId,
        run_id: Uuid,
    ) -> anyhow::Result<Option<ApiStartOutcome>> {
        let deps = &*self.deps;
        use ApiStartOutcome::Refused;
        match agent_run::api_run_state(&deps.pool, run_id, principal.0).await? {
            ApiRunState::Existing(_) => Ok(Some(
                match agent_run::get_api_run(&deps.pool, run_id, principal.0).await? {
                    Some(run) => ApiStartOutcome::Replayed(Box::new(run)),
                    // Deleted between the two reads: the key is burned now.
                    None => Refused(ApiRefusal::KeyUsed),
                },
            )),
            // The run row is gone (erased) or never came to exist, but the task `agent:<id>` remains and task keys are unique forever:
            // the key is burned. Under the start lock no start of THIS principal is in flight, so a task that is still running with no
            // run row cannot be a concurrent start's: its process died between `create_task` and the run insert. That task is dead
            // weight (it would hold a running-task slot to its deadline), so it is cancelled here, as the API.
            ApiRunState::Burned => {
                if let Some(t) = task::get_task(&deps.pool, task::TaskId(run_id)).await? {
                    if t.principal == principal && t.status == task::TaskStatus::Running {
                        if let Err(error) =
                            task::cancel_task_as(&deps.pool, t.id, principal, "api").await
                        {
                            tracing::warn!(?error, task = %t.id.0, "could not cancel the orphan task of a burned API run key");
                        }
                    }
                }
                Ok(Some(Refused(ApiRefusal::KeyUsed)))
            }
            ApiRunState::Free => Ok(None),
        }
    }

    /// Steps 3 to 13, under the principal's start lock.
    async fn start_locked(
        &self,
        principal: PrincipalId,
        key_sent: bool,
        start: &ApiStart,
        run_id: Uuid,
        ctx: &TurnContext,
        api_key: Option<(Uuid, String)>,
    ) -> anyhow::Result<ApiStartOutcome> {
        let deps = &*self.deps;
        let limit = deps.turn_control.max_running_tasks_per_principal();
        use ApiStartOutcome::Refused;
        // 3. Idempotency, before anything is spent or written. A key-less start has a fresh id and cannot collide.
        if key_sent {
            if let Some(outcome) = self.idempotency_outcome(principal, run_id).await? {
                return Ok(outcome);
            }
        }
        // 3b. The bound task of a task-bound call, after the idempotency step (a replay is served even when the task has ended since) and
        // before anything is spent. Read-only: the start transaction re-checks it under its locks.
        let bound = match self.resolve_binding(principal, start).await? {
            Ok(bound) => bound,
            Err(refusal) => return Ok(Refused(refusal)),
        };
        // The subject of a bound call is charged the API cap and the start quotas; every authorization stays the key user's.
        let subject = bound.as_ref().map(|b| PrincipalId(b.subject));
        // 4 to 7. Profile, mode and model; the API cap; the task caps (read-only); the `agent_run` quota; the tools the run may call.
        let adm = match admitted(admit_for_api(deps, ctx, start, run_id, subject).await?) {
            Ok(adm) => adm,
            Err(refusal) => return Ok(Refused(refusal)),
        };
        let deadline_seconds =
            anyhow::Context::context(adm.deadline, "an API admission carries its deadline")?;
        let limits = deps.turn_control.agent_run_limits();

        // 8. `task_create` quota. Charged like any task start, and refused here, before the task row, so nothing is burned. Every read-only
        // refusal (profile, caps, headroom) came before the first token of any quota was taken.
        if let Some(refusal) = task_create_quota(deps, subject.unwrap_or(principal)).await? {
            return Ok(Refused(refusal));
        }

        // 9. (The headroom read, the per-user running cap and the global cap, runs inside admission, before the `agent_run` quota.)

        // 10. The run's conversation (anchor of every row; DIRECT, owned by the user). `run:<id>` is principal-scoped through the id.
        let (conversation_id, created_conversation) = match conversation::create_api_conversation(
            &deps.pool,
            API_CHANNEL_INSTANCE,
            &ctx.conversation_ref,
            principal.0,
        )
        .await?
        {
            ApiConversation::Created(id) => (id, true),
            ApiConversation::Existing(id) => (id, false),
            ApiConversation::PrincipalInactive => {
                return Ok(Refused(ApiRefusal::AgentNotAvailable))
            }
        };

        // 11. The task row (and, for a bound call, the run row in the same transaction). `refuse` stays `None`: every refusal was decided
        // above.
        let origin_turn = format!("api:{run_id}");
        let external_id = task::agent_external_id(run_id);
        let description = crate::task::agent::agent_description(&adm.profile.name, &adm.task);
        let new_run = NewRun {
            chain_depth: 0,
            started_by: StartedBy::Api,
            started_via: None,
            approval_reachable: start.approvals,
            run_depth: 0,
            parent_run_id: None,
            api_key,
            id: Some(run_id),
            profile: adm.profile.name.clone(),
            mode: "background".to_string(),
            principal: principal.0,
            conversation_id,
            channel_instance_id: API_CHANNEL_INSTANCE.to_string(),
            conversation_ref: ctx.conversation_ref.clone(),
            parent_turn_id: origin_turn.clone(),
            parent_tool_use_id: String::new(),
            task_id: Some(run_id),
            status: RunStatus::Pending,
            profile_snapshot: profile_snapshot(&adm.profile),
            effective_tools: json!(adm.effective),
            model: adm.profile.model.clone(),
            task_text: adm.task.clone(),
            attachments: Vec::new(),
        };
        let new_task = NewTask {
            chain_depth: 0,
            source: "agent",
            id: Some(run_id),
            global_cap: Some(i64::from(limits.max_background)),
            capability: &adm.profile.name,
            external_id: &external_id,
            principal,
            channel_instance: API_CHANNEL_INSTANCE,
            conversation_ref: &ctx.conversation_ref,
            conversation_id,
            origin_turn_id: &origin_turn,
            description: &description,
            deadline_seconds,
            refuse: None,
            origin_tool: Some(START_AGENT_TOOL),
            parent: None,
            scope_from: bound.as_ref().map(|b| b.task),
            budget: None,
            max_running_per_principal: limit,
        };
        let created = match &bound {
            Some(b) => {
                let (owner, lease) = (deps.background.instance_id(), deps.background.agent_lease());
                task::create_bound_task_with_run(&deps.pool, &new_task, &new_run, owner, lease, b)
                    .await
            }
            None => task::create_task_for_turn(&deps.pool, &new_task, None).await, // class X: started by an API key, no owning turn, so no fence
        };
        let row = match created {
            Ok(CreateOutcome::Created(row)) => row,
            // A concurrent start with the same key won the id. The conversation is the winner's (the ref is the same): never removed here.
            Ok(CreateOutcome::Existing(_)) => return self.resolve_race(run_id, principal).await,
            Ok(CreateOutcome::InUse) => {
                drop_created_conversation(deps, conversation_id, created_conversation).await;
                return Ok(Refused(ApiRefusal::KeyUsed));
            }
            // Born cancelled by the per-user running cap (a race past the headroom read, from a non-API start of the same user): the id is
            // burned, as the spec accepts; the refusal is the capacity 429 and says so.
            Ok(CreateOutcome::Refused { row, reason }) => {
                crate::task::audit_task(
                    &deps.pool,
                    &row,
                    "deny",
                    &format!("task creation refused: {reason}"),
                )
                .await;
                drop_created_conversation(deps, conversation_id, created_conversation).await;
                return Ok(Refused(lost_cap_refusal(key_sent, limit)));
            }
            // A bound call that lost the caller's running cap after the headroom read: nothing was written (no row to audit), so the key is
            // not used up and the text does not say it is.
            Ok(CreateOutcome::TaskLimit) if bound.is_some() => {
                drop_created_conversation(deps, conversation_id, created_conversation).await;
                return Ok(Refused(lost_cap_refusal(false, limit)));
            }
            // The bound task stopped (or its user was disabled) after the check: nothing was written, the key is not burned.
            Ok(CreateOutcome::ParentNotRunning) if bound.is_some() => {
                drop_created_conversation(deps, conversation_id, created_conversation).await;
                return Ok(Refused(ApiRefusal::BoundTaskNotFound));
            }
            Ok(refused) => {
                drop_created_conversation(deps, conversation_id, created_conversation).await;
                return Ok(Refused(capacity_refusal(&refused)));
            }
            Err(error) => {
                drop_created_conversation(deps, conversation_id, created_conversation).await;
                return Err(error.context("creating the task of an API run"));
            }
        };

        // 12. The `pending` run row of an unbound start (a bound start inserted it with its task).
        if bound.is_none() {
            insert_api_run(deps, &row, &new_run, conversation_id, created_conversation).await?;
        }

        // 13. Audited like a model start; no activity tap (`report_task_started`): the origin turn `api:<id>` has no entry, and the run opens
        // its own activity entry when it executes. A bound call's row names the bound task and the subject by id only.
        let audit = match &bound {
            Some(b) => format!(
                "task created (bound to task {}, subject {})",
                b.task, b.subject
            ),
            None => "task created".to_string(),
        };
        crate::task::audit_task(&deps.pool, &row, "allow", &audit).await;
        deps.background.wake_agents();
        // The response view of a fresh run needs no further read to succeed: the row is read back for its database-assigned values, but
        // a failed read after the run exists must not turn into a 500, so the view falls back to one built from the insert's inputs.
        let run = match agent_run::get_api_run(&deps.pool, run_id, principal.0).await {
            Ok(Some(run)) => run,
            other => {
                tracing::warn!(?other, run = %run_id, "reading back the run just started failed; answering from the insert's inputs");
                ApiRun::fresh(&new_run, run_id, row.created_at, row.deadline_at)
                    .with_binding(bound.as_ref())
            }
        };
        Ok(ApiStartOutcome::Started(Box::new(run)))
    }

    /// Step 3b: the bound task of a task-bound direct tool call (docs/specs/2027-01-01-v2-task-bound-tool-calls.md D2 rules 2 to 4).
    /// `Ok(None)` for an unbound start. No task is bindable unless it is a running capability task of the named capability owned by an
    /// active human user (one 404 for every other case); another user's task needs the caller to be an integration user (403).
    async fn resolve_binding(
        &self,
        principal: PrincipalId,
        start: &ApiStart,
    ) -> anyhow::Result<Result<Option<BoundTask>, ApiRefusal>> {
        let Some(wanted) = &start.bound_task else {
            return Ok(Ok(None));
        };
        let pool = &self.deps.pool;
        let Some((task, subject, external_id)) =
            task::bound_candidate(pool, &wanted.capability, &wanted.external_id).await?
        else {
            return Ok(Err(ApiRefusal::BoundTaskNotFound));
        };
        if subject != principal.0 {
            let integration = kubeclaw_store::rbac::username_and_integration(pool, principal.0)
                .await?
                .is_some_and(|(_, integration)| integration);
            if !integration {
                return Ok(Err(ApiRefusal::TaskNotPermitted));
            }
        }
        Ok(Ok(Some(BoundTask {
            task,
            subject,
            capability: wanted.capability.clone(),
            external_id,
        })))
    }

    /// The loser of the `create_task` race: the winner inserts its `agent_run` row a moment after the task. Three reads, 100 ms apart; a
    /// found row is the replay, otherwise the client retries (409 `request_in_progress`).
    async fn resolve_race(
        &self,
        run_id: Uuid,
        principal: PrincipalId,
    ) -> anyhow::Result<ApiStartOutcome> {
        for read in 0..RACE_READS {
            if read > 0 {
                tokio::time::sleep(RACE_PAUSE).await;
            }
            if let ApiRunState::Existing(_) =
                agent_run::api_run_state(&self.deps.pool, run_id, principal.0).await?
            {
                if let Some(run) =
                    agent_run::get_api_run(&self.deps.pool, run_id, principal.0).await?
                {
                    return Ok(ApiStartOutcome::Replayed(Box::new(run)));
                }
            }
        }
        Ok(ApiStartOutcome::Refused(ApiRefusal::RequestInProgress))
    }
}

/// An admission's run, or the start's refusal when it did not admit.
fn admitted(admit: ApiAdmit) -> Result<super::AgentAdmission, ApiRefusal> {
    match admit {
        ApiAdmit::Admitted(adm) => Ok(*adm),
        ApiAdmit::NotAvailable => Err(ApiRefusal::AgentNotAvailable),
        ApiAdmit::TooManyRuns => Err(ApiRefusal::TooManyRuns),
        ApiAdmit::Quota(text) => Err(ApiRefusal::Quota(text)),
        ApiAdmit::Capacity(text) => Err(ApiRefusal::Capacity(text)),
        ApiAdmit::MaxIterationsAbove => Err(ApiRefusal::MaxIterationsAbove),
    }
}

/// The refusal of a `create_task` that lost the per-user running cap to a concurrent start of a non-API source after the headroom read:
/// the task row was born cancelled, so a key that was sent is burned.
pub fn lost_cap_refusal(key_sent: bool, limit: i64) -> ApiRefusal {
    let mut text = format!("too many running background tasks (limit {limit})");
    if key_sent {
        text.push_str("; this Idempotency-Key is used up, so a retry needs a new Idempotency-Key");
    }
    ApiRefusal::Capacity(text)
}

/// Step 8: the `task_create` quota of `charged` (the key user, or a task-bound call's subject). `Some` is the refusal; nothing was written.
async fn task_create_quota(
    deps: &TurnDeps,
    charged: PrincipalId,
) -> anyhow::Result<Option<ApiRefusal>> {
    Ok(
        match quota::check_and_consume(
            &deps.pool,
            &charged,
            Some(API_CHANNEL_INSTANCE),
            QuotaKind::TaskCreate,
        )
        .await?
        {
            QuotaDecision::Allow => None,
            QuotaDecision::Exceeded { retry_after_secs } => Some(ApiRefusal::Quota(
                quota::exceeded_message("task_create", retry_after_secs),
            )),
            QuotaDecision::AnonymousDenied => Some(ApiRefusal::Quota(
                quota::ANONYMOUS_DENIED_MESSAGE.to_string(),
            )),
        },
    )
}

/// Step 12 of an unbound start: the `pending` run row. Dropped armed (a failure, or this request's future dropped) the guard cancels the
/// task, so a task with no run never lingers to its deadline.
async fn insert_api_run(
    deps: &TurnDeps,
    row: &task::TaskRow,
    new_run: &NewRun,
    conversation_id: Uuid,
    created_conversation: bool,
) -> anyhow::Result<()> {
    let mut cleanup = StartGuard {
        pool: deps.pool.clone(),
        task: row.id,
        armed: true,
    };
    let inserted = agent_run::insert(
        &deps.pool,
        new_run,
        deps.background.instance_id(),
        deps.background.agent_lease(),
        None, // class X: started by an API key, no owning turn
    )
    .await;
    if let Err(error) = inserted {
        tracing::error!(?error, run = %row.id.0, "inserting the pending agent_run row of an API run failed; the task is cancelled");
        // Cancelled here (not left to the guard's detached task) so the conversation below is removed after the task stopped.
        cleanup.armed = false;
        if let Err(error) = task::cancel_task_system(&deps.pool, row.id, "agent_start_failed").await
        {
            tracing::warn!(?error, task = %row.id.0, "could not cancel the task of a failed API run start");
        }
        drop_created_conversation(deps, conversation_id, created_conversation).await;
        anyhow::bail!("inserting the agent_run row of an API run failed");
    }
    cleanup.armed = false;
    Ok(())
}

fn outcome_label(outcome: &ApiStartOutcome) -> &'static str {
    match outcome {
        ApiStartOutcome::Started(_) => "started",
        ApiStartOutcome::Replayed(_) => "replayed",
        ApiStartOutcome::Refused(refusal) => refusal.metric_outcome(),
        ApiStartOutcome::Internal => "error",
    }
}

#[async_trait::async_trait]
impl ApiRunStarter for TurnAgentLauncher {
    async fn start(&self, request: ApiStartRequest) -> ApiStartOutcome {
        // The start runs detached: a client that disconnects drops THIS future, and must not interrupt a start between `create_task` and
        // the run insert. The spawned body always runs to its end (including the unlock); only its answer is lost.
        // The outcome is counted and logged inside it too, so a client that disconnects cannot lose the count.
        let launcher = self.share();
        let started = tokio::spawn(async move {
            let outcome = match launcher.start_api(request).await {
                Ok(outcome) => outcome,
                Err(error) => {
                    tracing::error!(?error, "an API agent run failed to start");
                    ApiStartOutcome::Internal
                }
            };
            record_outcome(&outcome);
            outcome
        })
        .await;
        match started {
            Ok(outcome) => outcome,
            Err(error) => {
                // The task panicked or was cancelled: nothing counted it.
                tracing::error!(?error, "an API agent run start task did not finish");
                run_metrics::record_api("error");
                ApiStartOutcome::Internal
            }
        }
    }

    async fn callable_tools(
        &self,
        principal: PrincipalId,
        filter: &super::discovery::ToolFilter,
    ) -> anyhow::Result<Vec<super::discovery::ToolOffer>> {
        super::discovery::callable_tools(&self.deps, principal, filter).await
    }

    async fn startable_profiles(
        &self,
        principal: PrincipalId,
    ) -> anyhow::Result<Vec<super::discovery::ProfileOffer>> {
        super::discovery::startable_profiles(&self.deps, principal).await
    }
}

fn record_outcome(outcome: &ApiStartOutcome) {
    let label = outcome_label(outcome);
    run_metrics::record_api(label);
    match outcome {
        ApiStartOutcome::Started(run) | ApiStartOutcome::Replayed(run) => {
            tracing::info!(run = %run.row.id, outcome = label, "agent run API start")
        }
        _ => tracing::info!(
            outcome = label,
            channel_type = API_CHANNEL_TYPE,
            "agent run API start refused or failed"
        ),
    }
}

/// The refusal for the outcomes that are left after `Created`, `Existing`, `InUse` and `Refused`: the global cap, and (unreachable here,
/// `parent` is None for an API run) the parent refusals, which fail closed the same way. Explicit, so a new variant must be placed.
fn capacity_refusal(outcome: &CreateOutcome) -> ApiRefusal {
    match outcome {
        CreateOutcome::CapacityReached
        | CreateOutcome::ParentNotRunning
        | CreateOutcome::ParentDeadlineTooClose
        | CreateOutcome::TooManyChildren
        | CreateOutcome::TaskBudgetExceeded
        | CreateOutcome::TaskLimit
        | CreateOutcome::TargetScopeRequired
        | CreateOutcome::TargetScopeConflict
        | CreateOutcome::TargetScopeTooLate
        | CreateOutcome::Created(_)
        | CreateOutcome::Existing(_)
        | CreateOutcome::InUse
        | CreateOutcome::Refused { .. } => {}
    }
    ApiRefusal::Capacity(crate::task::agent::AGENT_CAPACITY_TEXT.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_run_id_is_a_real_uuid_v5() {
        // RFC 4122 appendix B / the standard check, through the same `uuid` implementation `api_run_id` uses.
        let dns = Uuid::parse_str("6ba7b810-9dad-11d1-80b4-00c04fd430c8").unwrap();
        assert_eq!(
            Uuid::new_v5(&dns, b"www.example.com").to_string(),
            "2ed6657d-e927-568b-95e1-2665a8aea6a2"
        );
        let id = api_run_id(Uuid::nil(), "k", "general");
        assert_eq!(id.get_version_num(), 5);
        assert_eq!(id.get_variant(), uuid::Variant::RFC4122);
    }

    #[test]
    fn the_run_id_depends_on_principal_key_and_profile() {
        let (a, b) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let base = api_run_id(a, "key", "general");
        assert_eq!(base, api_run_id(a, "key", "general"), "deterministic");
        assert_ne!(
            base,
            api_run_id(b, "key", "general"),
            "another user's key never collides"
        );
        assert_ne!(base, api_run_id(a, "key2", "general"));
        assert_ne!(base, api_run_id(a, "key", "other"));
        // The separators keep ("ab", "c") apart from ("a", "bc").
        assert_ne!(api_run_id(a, "ab", "c"), api_run_id(a, "a", "bc"));
    }

    #[test]
    fn every_refusal_has_a_status_a_code_and_a_known_metric_outcome() {
        let all = [
            ApiRefusal::NotPermitted,
            ApiRefusal::KeyUsed,
            ApiRefusal::AgentNotAvailable,
            ApiRefusal::TooManyRuns,
            ApiRefusal::Quota("q".into()),
            ApiRefusal::Capacity("c".into()),
            ApiRefusal::RequestInProgress,
            ApiRefusal::StartInProgress,
            ApiRefusal::StartBusy,
            ApiRefusal::Unavailable,
            ApiRefusal::MaxIterationsAbove,
            ApiRefusal::TaskNotPermitted,
            ApiRefusal::BoundTaskNotFound,
        ];
        for r in all {
            assert!(
                matches!(r.status(), 400 | 403 | 404 | 409 | 429 | 503),
                "{r:?}"
            );
            assert!(!r.code().is_empty() && !r.text().is_empty(), "{r:?}");
            assert!(
                run_metrics::API_OUTCOMES.contains(&r.metric_outcome()),
                "{r:?}"
            );
        }
    }
}
