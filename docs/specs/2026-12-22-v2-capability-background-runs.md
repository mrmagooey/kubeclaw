# v2 capability-started background agent runs (`POST /v1/agent-runs` with `background: true`, Task-mode tokens)

Status: approved (auto-develop; coherent at round 3). Implemented and merged to `main`.

Amended by `docs/specs/2026-12-24-v2-task-target-scope.md` (the start body and the run view): `target_scope` in the body and the view, four more start refusals, and `scoped` in `uses.agents`. Its egress-profile statement belongs to the second part of that spec and is built as Part 2, behind `KUBECLAW_TASK_NETWORK_POLICIES`.
Builds on `docs/specs/2026-11-23-v2-gateway-agent-runs.md` (cited as "GW"), `docs/specs/2026-11-21-v2-subagents.md` (background runs, `start_agent`),
`docs/specs/2026-12-02-v2-agent-run-api.md` (cited as "API": `Idempotency-Key`, `?wait=`, start lock, run view), `docs/specs/2026-11-24-v2-agent-run-transcripts.md`
(lease and resume) and `docs/specs/2026-12-11-v2-coordinator-ha.md` (rows are the truth; any replica may serve). Closes the "no background runs started from the
gateway" half of PROJECT-STATE risk 300 (the rest of risk 300 and risk 114 stand).

## 1. Request

User, verbatim: "auto-develop it, include the tool ceiling and SDK helper".

The agreed scope ("it"), set earlier in the conversation. An outside party is porting an agent engine into a KubeClaw capability. It wants async runs the
capability starts: create a background run under a KubeClaw task or principal and get a run ID; link it to deadline, progress and completion; cancellation,
resume after a restart and idempotency; the same admin visibility as subagent runs; `uses.agents` plus tool scopes on the capability manifest. It replaces
the engine's internal lifecycle. Agreed shape:

- Task-mode-only background start on the gateway `POST /v1/agent-runs` (`background: true`). Turn-mode background is dropped: the Turn token dies with the
  turn, so the engine could not poll.
- The run is linked to its parent task (`parent_task_id`), no follow-up turn per run (the result goes to the capability), cascade cancel when the parent
  ends, deadline capped at the parent's, a per-task cap.
- Gateway read routes `GET /v1/agent-runs/:id?wait=`, list and cancel, for the engine's own runs.
- Manifest tool ceiling: `uses.agents` entries may be `{profile, tools}`.
- Admin and observability additions.
- Capability SDK: an `AgentRuns` client and a `TaskDelegation` refresher (the "SDK helper").
- Tests at three levels, including an e2e "fake engine" with two concurrent users, each completed under their own identity.
- Docs: rewrite section 5q and add a porting section.

Programme constraints: allow-only ceiling RBAC; identity pinned from token claims, never from the request body; existing patterns, YAGNI, fail closed;
active/active coordinator HA (rows are the truth; any replica may serve).

Out of scope: section 9.

## 2. Facts the design rests on (verified in the tree before implementation)

Gateway and tokens
- `POST /v1/agent-runs` (`crates/coordinator/src/gateway/agent_runs.rs`, `run()`) is foreground, Turn mode only, `via = capability:<name>`. Its order: the
  dedicated permit pool (`AgentRunPermits`: 8 total, 4 per capability), `authenticate_with_exp`, `admit_session(.., needs_child_depth = true)`, mode and `via`
  (`Reason::WrongKind`), nesting (`claims.agent_run`), body (`read_capped_body_with`, 64 KiB, `has_duplicate_top_level_key`,
  `turn::agent::validate_run_arguments`), `live_uses(state, via)` and `uses.agents` (`Reason::NotDeclared`), launcher and token window, one per-turn nested
  budget unit (`live_turns.consume_budget`), then `AgentLauncher::start` (`turn/agent/launcher.rs`, `TurnAgentLauncher::start_inner`).
- Task-mode tokens come from `POST /v1/tasks/:external_id/delegation` (`gateway/tasks.rs`, `delegation_run`; a service-mode token of the capability). Claims:
  `sub` (the task's user), `via = capability:<task.capability>`, `mode = Task`, `channel_instance`, `conversation_ref`, `task_id`, `epoch` (the capability's
  service-principal epoch), `depth 1`, no `turn_id`. TTL is `task_delegation_ttl`: at most `TASK_DELEGATION_MAX_TTL` (15 min), never past the task's deadline.
  The response also carries `expires_in_seconds` and `deadline_at`.
- `admit_session` (`gateway/mod.rs`) for Task mode: `task::running_task` (status running and `deadline_at > now()`, else `Reason::TaskEnded`, 401 `task_ended`),
  `task_claims_consistent`, refuses `task.source = 'agent'` (`BadToken`), `require_active_principal`, and the capability's service principal and epoch.
- Task nested budget is the DB counter `task.nested_calls` (limit `GatewayConfig.max_nested_calls_per_task`, `KUBECLAW_GATEWAY_MAX_NESTED_CALLS_PER_TASK`,
  256), consumed by `UPDATE task SET nested_calls = nested_calls + 1 WHERE .. AND nested_calls < $2` (`store/src/task.rs`, near line 985).
- Gateway error table: `gateway/error.rs` `Reason` (`TaskEnded` 401, `TaskNotRunning` 409 "do not retry", `TaskBudgetExceeded` 429, `WrongKind` 403,
  `ConcurrencyCap` 429, `NotFound` 404). Refusals go through `refuse()` (audited, fail closed). Metrics route label: `gateway/metrics.rs` `route_label`
  (`"/v1/agent-runs" => "agent_runs"`).
- The gateway header is `x-kubeclaw-delegation`; the route is `<broker>/kubeclaw-gateway`.

Tasks and background runs
- A model `start_agent` background run is a task: `source = 'agent'`, `id = run id`, `external_id = agent:<id>` (`task::agent_external_id`), `capability =` the
  profile name, the parent's conversation, created by `store::task::create_task_supervised` (one transaction; `pg_advisory_xact_lock('task_principal:<uuid>')`,
  then for `job`/`agent` `task_background_global`; per-user cap `MAX_RUNNING_TASKS_PER_PRINCIPAL` = 20 over all sources; global agent cap
  `KUBECLAW_AGENT_MAX_BACKGROUND`). `NewTask` has no parent field today; `CreateOutcome` is `Created | Existing | InUse | Refused | CapacityReached`.
- The pending `agent_run` row is then inserted by `store::agent_run::insert` in a SEPARATE statement under `StartGuard` (`turn/agent/mod.rs`), which cancels the
  task on failure. API runs do the same in `turn/agent/api.rs` `start_locked`. A pending run whose task is no longer running is ended by
  `agent_run::finish_pending_of_ended_tasks_detailed` (run on every agent pass, `task/agent.rs` `start_pending`). Running runs stop through the `watch()` poll of
  their task.
- The task tick: `task/agent.rs` `start_pending` (recover expired leases, finish pending runs of ended tasks, `claim_pending` with SKIP LOCKED, owner and lease,
  spawn) then execution under `background_context(row, nest)` (`task/agent.rs`), which hard-codes `started_via: None` (line 76). The finish transaction
  (`complete_run`) completes the task and sets `delivery_status = 'pending'`. Background runs resume across restarts by lease plus stored transcript
  (`recover_expired`).
- `agent_run` already allows `started_by = 'capability'`, `started_via = 'capability:<name>'` and `mode = 'background'` (migration 0075 and the API migration
  0096; `StartedBy::{Model, Capability, Api}`). No `agent_run` migration is needed. The latest migration is `0119_ha_active_mode.sql`.
- Task delivery: `task/delivery.rs` `attempt()` (line 608): step 0 `principal_is_active`, step 0b the API-channel skip (`API_CHANNEL_INSTANCE`,
  `mark_undeliverable(.., "api_run")`, `DeliveryOutcome::ApiRun`), step 1 give-up. CHECK `task_delivery_shape`: `(status IN ('running','cancelled')) = (delivery_status = 'none')`
  (`0029_background_tasks.sql`), plus `task_ended_shape` and `task_cancel_shape`. A cancelled task is `delivery_status = 'none'` and never reaches `attempt()`.
- The `on_task_complete` hook fan-out is `store::task_event_outbox::enqueue_in_tx` (an INSERT ... SELECT over `task` joined to subscribing manifests), called from
  `store::task::complete_task_in_tx` for complete and timeout. `task/events.rs` `queue_notice` skips the API channel (line 328). Inner guard notices are
  `turn/notice.rs` (line 102, API-channel skip). The parked-approval notice is `task/agent.rs` (line 599).
- There is no `task.parent_task_id`, and nothing cascades when a task ends. The writers that end a task: `store::task::cancel_owned_task`, `admin_cancel_task`
  and `cancel_task_as` (both via `finish_cancel`), `cancel_task_system`, the sweep steps, `timeout_overdue`, `complete_task_in_tx` and the gateway complete route,
  `attempt_in_tx` (`task/agent.rs`), the erasure direct UPDATE, and the trigger `cancel_tasks_of_conversation` (BEFORE DELETE ON conversation; latest definition
  `0072_agent.sql`, which sets `status = 'cancelled'`, `ended_at`, `cancelled_by = 'system:conversation_deleted'`, `cancel_reason`, `group_id = NULL` and inserts
  `authz_audit` rows with `principal NULL`).
- `task.conversation_id` is ON DELETE SET NULL (tasks are not deleted with their conversation; the 0072 trigger cancels them). Task rows are deleted only by the
  cascade from `"user"` deletion (principal erase), where a parent and its children share the principal.
- Retention clears an undeliverable task's result: `store/src/retention.rs` sets `result_content = NULL, result_pruned_at = now()` (`TaskRow.result_pruned_at`,
  `store/src/task.rs` line 271; the erase paths null the result without setting it). `result_preview` is kept.
- `store::task_group::join_group` (groups for `kubeclaw/join_tasks`), `store::task::list_conversation_tasks`, `cancel_owned_task` are the model-facing task
  readers and writers (`task/tools.rs` calls them).

API runs, view and admin
- Start serialization: `store::agent_run::lock_api_start(pool, &ApiStartGate, principal, wait)` (process mutex, gate permit, session advisory lock
  `API_START_LOCK_NAMESPACE:<principal>` on a pinned connection; `StartLockTimeout::{SamePrincipal, Busy}`), used by `TurnAgentLauncher::start_api`
  (`turn/agent/api.rs`; `START_LOCK_WAIT` 10 s; `idempotency_outcome`, `resolve_race`). Run ids: `api_run_id` = UUIDv5(`API_RUN_NAMESPACE`,
  `principal\0key\0profile`). `Idempotency-Key`: 1 to 128 visible ASCII (`admin/agent_run_api.rs` `idempotency_key`).
- `?wait=` on the admin API is a 1 s DB poll up to `MAX_WAIT_SECONDS` = 25 with waiter permits (`MAX_WAITERS` 64, `MAX_WAITERS_PER_PRINCIPAL` 4).
- Rendering: `admin/run_view.rs` (`base`, `agent_counters`, `kind`, `is_terminal`, `is_error`); `admin/agent_run_api.rs` (`run_result` yields `result` and
  `result_source` = `"task"` from `task::api_result_text` or `"preview"` from `agent_run.result_preview`; `fresh_view`). The admin API's store getters
  (`get_api_run`, `list_api_runs*`, `api_deadlines_for`) are scoped to the `kubeclaw-api` channel instance.
- Operator list: `admin/agent_routes.rs` `list_agent_runs_route` over `agent_run::list_page(&RunFilter{principal, status, profile, conversation_id})`, all channels;
  `run_summary`/`run_full`; but `deadlines_of` uses `agent_run::api_deadlines_for`, scoped to `kubeclaw-api`.
- `admit_core` (`turn/agent/mod.rs`, line 824) computes `effective_tools(visible, jobs, &profile, EffectiveRules)` (line 258; `item_matches` line 229: exact, `*`,
  `<cap>__*`), stores it on `agent_run.effective_tools`; a resume only narrows it. `AdmitOrigin::{Model, Capability{via}, Api{..}}`.
- Metrics: `kubeclaw_agent_runs_total{profile,mode,status}` (`turn/agent/run_metrics.rs` `record_run`, 11 call sites) has NO `started_by` label today.
- `store::registry::Uses.agents` is `Vec<String>` (JSONB `uses`, `deny_unknown_fields`, `MAX_USES_AGENTS` 20). Validation: `admin/validation.rs` `uses_name_errors`
  plus `crates/proto/schemas/manifest-capability.schema.json` (`agents`: array, `uniqueItems`, `maxItems` 20). `gateway::live_uses` reads the live manifest.
  An old binary fails closed on an object entry (unknown shape under `Vec<String>`).
- Capability SDK `kubeclaw-capability-sdk`: features `fetch` (reqwest 0.12 rustls json, tokio, tracing) and `mint`; `KeyClient` takes a caller-supplied
  `reqwest::Client`; tests use a local axum server (dev-dependency `axum 0.7`).
- e2e: crate `e2e` (detached workspace; blocking reqwest; tokio features `rt, net, time`); `e2e/tests/background_tasks.rs` already plays the capability's worker
  from the test process with a CLI-minted `svc:echo` token; `reference/capability-echo`'s `slow_task` creates a task and returns the task `_meta`; the fake LLM
  answers a plain task text with `echo: <task>`; two users need two seeds (channel instance plus username). `e2e/tests/subagents.rs` covers generic background-run
  resume.

## 3. Decision table (effective set)

| # | Question | Chosen | Conf. |
|---|---|---|---|
| B1 | Which tokens may start a background run? | Task-mode only: `via = capability:<cap>` equal to the parent task's `capability`, parent `source = 'capability'`, no `agent_run` claim. A Turn token with `background: true` gets 403 `wrong_kind` ("background runs need a task delegation"); a Task token without `background: true` gets 403 `wrong_kind` (foreground stays Turn only). Service tokens and `via tool:` are refused as today. The Task token pins user, channel and conversation and dies with the task. | high |
| B2 | The run's conversation and context | The parent task's conversation (channel instance, conversation id and ref from the task row). The context is the task's user, channel instance and conversation, so the channel ceiling is the user's real channel. Built like `background_context` with a fresh turn id; `TurnContext.started_via = Some("capability:<cap>")` (B16). (A `run:<id>` conversation on a system channel was rejected: it would swap the user's channel ceiling for a system channel's.) Sibling runs of one parent task share the parent task's conversation and, when the operator registers them, a task-scoped warm sandbox pod and task volumes (and nothing else); the run's scope task is the parent task (`docs/specs/2026-12-23-v2-task-workspaces.md`). | high |
| B3 | How is the link stored, and what does delete do? | Migration `0120_capability_background_runs.sql`: `task.parent_task_id UUID NULL REFERENCES task(id) ON DELETE CASCADE`, CHECK `parent_task_id IS NULL OR source = 'agent'`, index `task_parent_idx (parent_task_id) WHERE parent_task_id IS NOT NULL`. The child is its own task (as model runs): `id = run id`, `external_id = agent:<id>`, `capability = profile`, `parent_task_id =` the token's `task_id`, `origin_turn_id =` the parent's, `origin_tool` NULL. "Parent is a `source='capability'` task" is cross-row, so it is enforced by the start code under the parent lock (B8), not by a CHECK. Delete: `task.conversation_id` is ON DELETE SET NULL, so a conversation delete does not delete tasks (0072's trigger cancels them; the parent's cancel cascades through B7; the SET NULL is an UPDATE of `conversation_id`, not of `status`, so it does not fire B7). Task rows are deleted only by the cascade from `"user"` deletion, where parent and children share the principal, so the FK cascade is safe. Their `agent_run.task_id` goes NULL as for any deleted task. | high |
| B4 | No follow-up turn per run | In `task/delivery.rs` `attempt()`, the FIRST step, before the principal-active check: `row.parent_task_id.is_some()` gives `task::mark_undeliverable(.., "caller")` and a new `DeliveryOutcome::Caller` (terminal, silent, no audit row, no notice). A child cancelled by cascade is `delivery_status = 'none'` (shape CHECK) and never reaches `attempt()`. The report stays on the child task (no API-style preview copy). `TaskRow` gains `parent_task_id`. | high |
| B5 | Model-facing task tools | Children are hidden: `AND parent_task_id IS NULL` in the store functions the model tools use (`list_conversation_tasks`, `cancel_owned_task`, the member-id resolution of `task_group::join_group`), so every caller is covered, not only the tool handlers. The parent task stands for them. Admin and delegated views show children with `parent_task`. | high |
| B6 | Side effects of a child task | One rule: a child produces NOTHING keyed on the task itself toward the channel, the model or a hook. (1) The follow-up delivery: B4. (2) The `on_task_complete` hook: `store::task_event_outbox::enqueue_in_tx` gets `AND t.parent_task_id IS NULL` in its INSERT ... SELECT (it is the single fan-out, called from `complete_task_in_tx` for complete and timeout); `queue_notice` (`task/events.rs`) gets a belt check on the task row. (3) Any give-up or refusal notice from `attempt()`: avoided by B4's ordering. (4) The parked-approval notice (`task/agent.rs` `park`): an EXCEPTION to "a child produces nothing toward the channel", and only for a run of a capability whose `uses.agents` entry opted in (`approvals: true`, B17 as amended): one notice per park into the parent task's conversation, with the sentence naming the capability. A run that did not opt in never parks (amended by docs/specs/2026-12-22-v2-capability-run-approvals.md). (5) Model-facing tools: B5. Verified as not in play: `task_header` (delivery only; B4), join groups (children have `group_id` NULL and are not joinable). KEPT: inner guard notices of the run's tool calls (`turn/notice.rs`), as for model background runs, and admin and activity taps. | high |
| B7 | Cascade when the parent ends | Migration 0120 adds `task_cancel_children()` and `AFTER UPDATE OF status ON task FOR EACH ROW WHEN (OLD.status = 'running' AND NEW.status <> 'running' AND NEW.source = 'capability')`: cancels running children (`cancelled_by = 'task:' || NEW.id`, `cancel_reason = 'parent_ended'`, `group_id = NULL`) and writes `authz_audit` rows. Not recursive (children are `source 'agent'`). A new pattern (an UPDATE trigger; 0072's is a DELETE trigger), so it is tested for every ending writer. Running runs then stop through `watch()`, pending ones through `finish_pending_of_ended_tasks_detailed`. | medium |
| B8 | Atomic start | `NewTask` gains `parent: Option<ParentLink { id, max_children, min_remaining }>`. When set, `create_task_supervised` runs, INSIDE its transaction and BEFORE the principal advisory lock: (0a) read the parent's `conversation_id` and `principal` without a lock; (0b) `SELECT 1 FROM "user" WHERE id = $principal FOR KEY SHARE`, then `SELECT 1 FROM conversation WHERE id = $conv FOR KEY SHARE` (a missing row or a NULL `conversation_id` is `ParentNotRunning`, 409 `task_not_running`); (1) the parent row `FOR UPDATE`, re-checking `conversation_id` unchanged, `status = 'running'`, `source = 'capability'`, `capability` equal to the token's, and `deadline_at - now() >= 30 s`; (2) count the running children, refuse at the per-task cap; (3) `UPDATE task SET nested_calls = nested_calls + 1 WHERE id = $parent AND nested_calls < $max`, refuse if spent; (4) proceed as today (principal lock, per-user cap, global lock, agent cap), inserting the child with `parent_task_id` and `deadline_at = LEAST(now() + secs, parent.deadline_at)`. Any refusal rolls back, so nothing is spent. The parent row lock serializes starts per parent (cap and budget exact) and makes a concurrent parent-ending UPDATE wait, after which B7 cancels the child. The pending `agent_run` row is inserted LAST in the same transaction (`create_task_with_run`; review fix BR6): a crash or a failed insert leaves neither row, so no child task without a run holds a slot to its deadline, and a key whose start did not commit stays free. The model path (`start_agent`) keeps its separate insert under `StartGuard`. If the parent ends after the commit, the trigger cancels the child and `finish_pending_of_ended_tasks_detailed` ends the pending run. New `CreateOutcome` variants: `ParentNotRunning`, `ParentDeadlineTooClose`, `TooManyChildren`, `TaskBudgetExceeded`. | high |
| B9 | Deadline | Body `deadline_seconds` optional, `30..=86400`, default the profile's `default_deadline_seconds` clamped as `admit_core` does for background runs, then `min(.., limits.max_deadline_seconds)` (`KUBECLAW_AGENT_MAX_DEADLINE_SECONDS`). If `parent.deadline_at - now() < 30 s`: 409 `task_deadline_too_close`. Otherwise silently clamped: `deadline_at = LEAST(now() + secs, parent.deadline_at)`; the run view's `deadline_at` shows the effective value. | high |
| B10 | Limits | Children count toward the user's 20 running tasks, the global agent cap (`KUBECLAW_AGENT_MAX_BACKGROUND`) and the `agent_run` quota (principal and the parent's channel instance). New per-parent cap `KUBECLAW_AGENT_MAX_PER_TASK` (default 4, `1..=20`), counted under the parent row lock (B8). Each created run spends ONE unit of the parent's task nested budget, taken inside the B8 transaction; the route admits its Task token with NO budget charge (`charge = None` for the budget step of `admit_target_charge`), so the unit is never spent twice. A refused start spends none. The `agent_run` and `task_create` quotas are checked before the transaction, as on the API path (a token spent on a later refusal stays spent, documented there). Read and cancel routes charge nothing. | high |
| B11 | Idempotency | `Idempotency-Key` header (1 to 128 visible ASCII, as the admin API). Run id = UUIDv5(new `CAPABILITY_RUN_NAMESPACE`, `capability\0principal\0parent_task\0key\0profile`). Replay (an `agent_run` row with that id and this `parent_task_id`) returns 200 with the existing run. A burned key (the task `agent:<id>` exists, no matching run row) is 409 `idempotency_key_used`. Without a key: a v4 id and no idempotency. Starts of one principal are serialized by the existing start-lock helper (`lock_api_start`), generalized with a key-prefix parameter (`agent-run-start:` for capability starts, so a capability start and an API start of one user do not block each other); wait timeout gives 409 `request_in_progress` (same user) or 503 `start_busy` (gate full). | high |
| B12 | Start response | `202` with the run view (B14) on create, `200` on a key replay. Body `{profile, task, background: true, deadline_seconds?, attachments?}`; same limits as foreground (`validate_run_arguments`); `attachments` need `uses.attachments` and `tool:kubeclaw/read_attachment` as today. | high |
| B13 | Read routes and auth | Task token only, own runs only. `GET /v1/agent-runs/:id[?wait=0..25]`, `GET /v1/agent-runs[?status=&limit=&cursor=]` (the token's task's runs), `POST /v1/agent-runs/:id/cancel`. Ownership: `agent_run.task_id` is a task whose `parent_task_id = claims.task_id` AND principal = `sub`; else the same 404 as unknown. Cancel uses the new store function `cancel_task_labelled(pool, id, principal, cancelled_by, audit_via)` (same transaction and audit shape as `cancel_task_as`, `cancelled_by = 'capability:<cap>'`, audit `via 'capability:<cap>'`, principal = the run's user); `cancel_task_as` is unchanged. (Amended: `wait` returns when the run is terminal or moves into `waiting`; a wait that starts on `waiting` holds until terminal, a new park or the timeout.) `wait` polls the DB every 1 s with waiter permits (32 global, 8 per capability, else 429 `concurrency_cap`). Once the parent task ends its token is refused (`task_ended`), so reads end with it: engines MUST read every child result BEFORE completing the parent task. | medium |
| B14 | Run view | Reuse `run_view::base` and `agent_counters`, `api_key` null, plus `parent_task: {id, external_id}`, `started_via`, `profile`, `result` and `result_source`, and (amended) `pending_approval_id` (uuid while `waiting`, else null; `approvals` mirrors the stored flag). `?wait=` (B13) also returns on a transition into `waiting`. `result` is read from the child task's `result_content` text blocks (as `task::api_result_text`) once terminal; `result_source` is `"task"`. When retention has pruned it (`task.result_pruned_at IS NOT NULL`, set by `store/src/retention.rs`), `result` is null and `result_source = "pruned"`. Files are dropped with the fixed GW G8 line. No `task` text and no transcript. | high |
| B15 | Tool ceiling | `uses.agents` items are `"profile"` or `{"profile": "...", "tools": [..]}` (amended: `tools` is optional and `approvals` is added, 5.8; `tools`: 1..=64 unique item patterns as in profile tools: exact, `*`, `<cap>__*`). Untagged serde enum, `deny_unknown_fields` on the object; JSON schema `oneOf`. At most 20 entries, unique by profile. Applies to every capability-started run of that profile (foreground and background): `effective_tools` is intersected with the ceiling via `item_matches` right after it is computed in `admit_core`, so `agent_run.effective_tools` stores the narrowed list and a resume keeps it. Read live at START only; removing an entry or changing the ceiling does NOT stop in-flight runs (fail-open for running children, as the model path on a profile change, Q21). The operator's kill switches: cancel the parent, remove `uses.tasks` (the capability's tasks are cancelled on the next sweep, which cascades), disable the user. | high |
| B16 | `started_via` on background runs | `task/agent.rs` `background_context` sets `started_via` from `RunRow.started_via` (not None), so inner hook payloads carry `agent_started_via`. Only the background path changes; the foreground path already sets it (`launcher.rs`). The other `started_via: None` at `task/agent.rs` ~1002 is a test fixture `RunRow` (needs no change beyond compiling). | high |
| B17 | Approvals inside these runs | Amended: an operator opt-in per capability and profile, `uses.agents: [{"profile": "...", "approvals": true}]`, background runs only (docs/specs/2026-12-22-v2-capability-run-approvals.md). Without it, or for a foreground capability run, `approval_reachable = false` as before. | high |
| B18 | Admin and observability | `GET /admin/agent-runs` gains filters `capability` (the name; matches `started_via = 'capability:<name>'`) and `parent_task` (UUID) in `RunFilter`; run and task admin views show `parent_task` and `started_via`; `deadlines_of` stops being scoped to `kubeclaw-api` (reads the deadline through `task_id`). The metric `kubeclaw_agent_runs_total` gains the label `started_by` (`model`, `capability`, `api`; `record_run` takes it; the 11 call sites are updated). Gateway route label `agent_runs` also covers `/v1/agent-runs/*`. Start and cancel are audited `via capability:<cap>`; the cascade cancel is recorded in `cancelled_by` and `authz_audit`. | high |
| B19 | SDK | New feature `gateway = ["fetch"]` in `kubeclaw-capability-sdk` with `TaskDelegation` and `AgentRuns` and a typed `GatewayError` (section 5.9). Tests against a local axum fake. Example plus CHANGELOG. | high |
| B20 | e2e engine | The test process plays the worker, using the SDK on a tokio current-thread runtime (a runtime per worker thread). `capability-echo`'s `slow_task` creates the parent task. The e2e crate adds a path dev-dependency on `kubeclaw-capability-sdk` with feature `gateway`; Cargo unifies reqwest 0.12 features (blocking + json + rustls). Resume after a coordinator restart is covered at the coordinator integration level only (a second `TurnDeps` instance recovers the expired lease and finishes a capability-started background run with its `started_via`, `parent_task_id` and ceiling intact); existing e2e already covers generic background-run resume in `e2e/tests/subagents.rs`. | medium |
| B21 | e2e assertions | Both users concurrently: each run's principal, channel and conversation are that user's; `started_via capability:echo`; `parent_task_id` set; usage charged to that user; no follow-up for the runs, exactly one follow-up per parent into the right conversation; Bob's delegation reading Alice's run gets 404; the ceiling narrows `effective_tools`; cancelling the parent cancels a long-running child; an idempotent replay returns the same run. | high |
| B22 | Docs | Section 8. | high |
| B23 | Permits | The background start, read and cancel routes use the general `Other` pool (`state.take_route(Pool::Other, &claims)`), not the long agent-run pool: the start is a short DB transaction. The long pool stays for synchronous runs. | high |
| B24 | Start-transaction hardening and its tests (round 3) | The principal's `"user"` row is taken `FOR KEY SHARE` BEFORE the conversation row (part of B8 and B25), and the store tests interleave explicitly (section 7.2). (This id was unused in the earlier log; it is assigned here.) | high |
| B25 | Lock order (single statement) | (1) The per-principal start lock (session advisory, pinned connection: `lock_api_start`); (2) in the create transaction: the `"user"` row `FOR KEY SHARE`, then the `conversation` row `FOR KEY SHARE`, then the parent task row `FOR UPDATE`, then the `task_principal:<uuid>` xact advisory, then `task_background_global`. Verified: the only `task_principal` lock is in `create_task_supervised`, which takes no task row lock after it; the ending paths lock task rows (and `agent_run` rows) without advisory locks; the conversation-delete trigger holds the conversation row and then updates task rows (the same direction as this order); the principal erase holds the user row and then cascades. A Postgres deadlock (SQLSTATE 40P01) or serialization failure maps to 503 `Retry-After: 1`. | high |

## 4. Scope

In: the background start, read, list and cancel routes for a capability that holds a Task-mode token; the link, cascade, delivery and hook skips; the manifest
ceiling; the admin, metrics and SDK additions; docs and tests.

Out: section 9.

## 5. Design

### 5.1 Start route and order of checks

`POST /v1/agent-runs` keeps its path and handler (`gateway/agent_runs.rs`). A new module `gateway/agent_runs_bg.rs` holds the background start and the three
read routes; the Router (`gateway/mod.rs`, near line 1556) registers `GET /v1/agent-runs`, `GET /v1/agent-runs/:id` and `POST /v1/agent-runs/:id/cancel`
(each with `.fallback(method_not_allowed)`), and `route_label` maps `p.starts_with("/v1/agent-runs/")` to `agent_runs`.

Order (every refusal after the principal is known goes through `refuse()` and is audited, as GW):

1. `state.take_pre_auth()`, then `authenticate_with_exp`. The route permit follows the token's mode: Turn mode takes the dedicated pool
   (`agent_run_permits.take_total` and `take_capability`) as today; Task mode takes `take_route(Pool::Other, &claims)` (B23). (A small reorder: the foreground permit
   is taken after authentication, which `pre_auth` bounds; foreground behaviour is otherwise unchanged and the GW tests keep passing.)
2. `admit_session(state, &claims, RESOURCE, false)` (Task mode: task live, claims consistent, source not `agent`, active principal, service epoch). Task tokens
   have no child depth, so `needs_child_depth` is false for them.
3. Body: `read_capped_body_with` (64 KiB), `has_duplicate_top_level_key`, JSON parse, `validate_run_arguments` extended with `background` (bool, default
   false) and `deadline_seconds` (only with `background: true`, else `invalid_request_error`). Unknown keys are refused.
4. Mode check (B1): Task token requires `background: true`, Turn token requires `background` false or absent; otherwise `Reason::WrongKind`. `via` must start with
   `capability:`, and equal `capability:<parent.capability>` (the claims already agree with the row via `task_claims_consistent`); `claims.agent_run` must be None.
5. `live_uses(state, via)` and the entry for the profile (name or object; `Reason::NotDeclared` otherwise, also for attachments without `uses.attachments`).
6. A launcher is wired (`state.agent_launcher()`, else 503 `agent_runs_unavailable`), via the new `AgentLauncher::start_background` method.
7. `Idempotency-Key` parse (400 `invalid_request_error` when malformed).
8. Authorization (audited, with `via`, under the channel ceiling): `tool:kubeclaw/run_agent` and `agent:<profile>` (the new `AdmitOrigin::CapabilityTask { via, run_id,
   ceiling }`, a variant of `admit_core` beside `Capability` and `Api`), plus `tool:kubeclaw/read_attachment` with attachments. No turn slot: this origin has no
   turn (as `Api`: no slot, no end signal).
9. The per-principal start lock (`lock_api_start` with the capability prefix), then the idempotency lookup (B11).
    *Amendment (pre-flight F5, implemented in the start flow):* the start lock and the idempotency lookup run BEFORE the authorization of step 8, as in the external
    API, so a replay returns the caller's own existing run without authorizing again; every new start still authorizes before anything is spent.
10. Caps and quota read-only before the transaction: `agent_run::agent_headroom`-style reads, `consume_agent_run_quota` (`agent_run`, principal and channel) and
    `quota::check_and_consume(.., QuotaKind::TaskCreate)`; the profile, mode and model checks (`mode_allowed`, `model_allowed`) as `admit_core`.
11. The transaction (5.2), then `agent_run::insert` (`started_by capability`, `started_via capability:<cap>`, `mode background`, `approval_reachable false` (amended: the opt-in flag of B17),
    `effective_tools` = profile tools narrowed by user, channel and ceiling, `task_id` = the child, `parent_turn_id` = the parent's `origin_turn_id`,
    `parent_tool_use_id` ''), under `StartGuard`.
12. `audit_task(.., "allow", "task created")`, `deps.background.wake_agents()`, release the lock, answer 202 (or 200 for a replay) with the view. The response view
    falls back to `fresh` built from the insert's inputs if the read-back fails (as the API).

### 5.2 The start transaction and its lock order

`store::task::create_task_supervised` with `NewTask.parent = Some(ParentLink{ id, max_children, min_remaining })`. Lock order, one statement (B25):

1. start lock (session advisory, taken by the caller before the transaction);
2. `SELECT conversation_id, principal FROM task WHERE id = $parent` (no lock);
3. `SELECT 1 FROM "user" WHERE id = $principal FOR KEY SHARE`;
4. `SELECT 1 FROM conversation WHERE id = $conv FOR KEY SHARE`;
5. `SELECT status, source, capability, deadline_at, conversation_id FROM task WHERE id = $parent FOR UPDATE`;
6. `pg_advisory_xact_lock('task_principal:<uuid>')`;
7. `pg_advisory_xact_lock('task_background_global')`.

Between 5 and 6: child count, the budget `UPDATE`, and nothing else locks a task row. Refusals map: user or conversation row missing, NULL `conversation_id`, parent not
running or changed, capability mismatch -> `ParentNotRunning`; under 30 s left -> `ParentDeadlineTooClose`; count at cap -> `TooManyChildren`; budget -> `TaskBudgetExceeded`;
then the existing `Refused { task_limit }` and `CapacityReached`. A 40P01 or other lock error propagates as an error the route maps to 503 `Retry-After: 1`.

### 5.3 Migration `0120_capability_background_runs.sql`

```sql
-- Capability-started background runs (docs/specs/2026-12-22-v2-capability-background-runs.md B3, B7).
ALTER TABLE task ADD COLUMN parent_task_id UUID NULL REFERENCES task(id) ON DELETE CASCADE;
ALTER TABLE task ADD CONSTRAINT task_parent_shape CHECK (parent_task_id IS NULL OR source = 'agent');
CREATE INDEX task_parent_idx ON task (parent_task_id) WHERE parent_task_id IS NOT NULL;

CREATE OR REPLACE FUNCTION task_cancel_children() RETURNS trigger AS $$
BEGIN
  WITH upd AS (
    UPDATE task SET status = 'cancelled', ended_at = now(),
                    cancelled_by = 'task:' || NEW.id::text,
                    cancel_reason = 'parent_ended',
                    group_id = NULL
     WHERE parent_task_id = NEW.id AND status = 'running'
     RETURNING id, capability)
  INSERT INTO authz_audit (principal, verb, resource, verdict, reason, via)
  SELECT NULL::uuid, 'invoke', 'task:' || id::text, 'allow',
         'task cancelled: parent task ended',
         'agent:' || capability FROM upd;
  RETURN NEW;
END $$ LANGUAGE plpgsql;

CREATE TRIGGER task_parent_ended AFTER UPDATE OF status ON task
  FOR EACH ROW
  WHEN (OLD.status = 'running' AND NEW.status <> 'running' AND NEW.source = 'capability')
  EXECUTE FUNCTION task_cancel_children();
```

Notes. The index is not limited to running rows (a deviation from the first sketch) because the FK cascade, the list route and the admin filter read non-running
children too; the running-children count of B8 uses it as well. The existing constraints hold for the cancelled child (`task_ended_shape`, `task_cancel_shape`,
`task_delivery_shape`: a running child has `delivery_status = 'none'`). `authz_audit.principal` is NULL as in 0072's system cancel. `UPDATE OF status` fires for every
ending writer that sets `status` (B7's writer list); the erasure UPDATE is included in the tests. `NEW.source = 'capability'` makes the trigger non-recursive.

### 5.4 Run execution

Nothing new in the loop: `task/agent.rs` `start_pending` claims the pending row on any replica, `background_context` builds the context from the row (B2, B16),
`execute` runs it, `complete_run` completes the child task, and a lease expiry recovers it (`recover_expired`) with the stored transcript and the narrowed
`effective_tools`. The run's deadline is the child task's `deadline_at` (B9), so `watch()` ends it at the parent's deadline at the latest. `AdmitOrigin::CapabilityTask`
sets `approval_reachable = false` (amended: `true` for a background run of a capability whose `uses.agents` entry opted in with `approvals: true`, B17), never offers `kubeclaw/run_agent` (`nest = false`; a capability-started run has `started_via`, so `nests(..)` is already false),
and gives no per-user service credential (`TurnOrigin::not_direct`).

### 5.5 Delivery and side-effect skips (exact sites)

| Site | Change |
|---|---|
| `task/delivery.rs` `attempt()` (line 608) | New first step: `parent_task_id.is_some()` -> `task::mark_undeliverable(&deps.pool, row.id, "caller")`, `Ok(Attempt::Done(DeliveryOutcome::Caller))`. Before step 0. |
| `store::task_event_outbox::enqueue_in_tx` | `AND t.parent_task_id IS NULL` in the INSERT ... SELECT (single fan-out for complete and timeout). |
| `task/events.rs` `queue_notice` (line 323) | Belt: return when `task.parent_task_id.is_some()`. |
| `store::task::list_conversation_tasks`, `cancel_owned_task`, `store::task_group::join_group` member resolution | `parent_task_id IS NULL` predicate (B5). |
| `task/agent.rs` `background_context` (line 74) | `started_via` from the row (B16). |
| `turn/notice.rs` (line 102), `task/agent.rs` (line 599) | Unchanged: inner guard notices stay; the parked-approval notice is reachable only for an opted-in capability (B17 as amended); it is the one exception. |

The implementer greps every `API_CHANNEL_INSTANCE` skip and every `task_event_outbox::enqueue_in_tx` and `task::mark_undeliverable` call site once more and adds the parent
predicate wherever a skip is task-level; the list above is what was verified.

### 5.6 Read, list and cancel routes (gateway, Task token, `x-kubeclaw-delegation`)

Common: pre-auth permit, `authenticate_with_exp`, `Other` permit, `admit_session(.., RESOURCE, false)` (so a task that ended is `401 task_ended`), mode must be Task
and `via` `capability:`, else 403 `wrong_kind`. No budget is spent. Responses carry `Cache-Control: no-store`. Ownership (B13) is one store query joining
`agent_run r` to `task c ON c.id = r.task_id` and `task p ON p.id = c.parent_task_id`, with `p.id = claims.task_id AND r.principal = sub`; any miss is
`404 not_found_error` with the unknown-id text (no distinction between unknown, another task's and another user's).

`GET /v1/agent-runs/:id[?wait=<0..25>]`
- `:id` a UUID (400 `invalid_request_error` otherwise). `wait` digits only, `0..=25` (else 400). With `wait = n > 0` and a non-terminal run the handler polls the DB
  every 1 s until the run is terminal or `n` seconds pass (a deadline-bounded loop, not a held lock); a waiter permit is taken first (32 global, 8 per capability
  via the `ViaCounter` of `gateway/permits.rs`; none free: 429 `concurrency_cap` with `Retry-After: 1`). The Task token is not re-checked during the wait.
- 200 with the run view.

`GET /v1/agent-runs[?status=&limit=&cursor=]`
- The runs whose `parent_task_id = claims.task_id`, newest first, keyset on `(created_at, id)`. `status` one of the run statuses (`RunStatus::parse`; 400
  otherwise); `limit` `1..=500` default 100; `cursor` opaque (as `admin/pagination.rs`). 200 `{"items": [run view without result], "next_cursor": string|null}`.
  Items omit `result` and `result_source`.

`POST /v1/agent-runs/:id/cancel` (no body; a body is read and ignored under the cap)
- Owned run whose task is running: `store::task::cancel_task_labelled(pool, child, principal, "capability:<cap>", "capability:<cap>")`, then 202 with the run view
  (the run's own status settles within seconds through `watch()`). Already ended task: 200 with the view, unchanged (idempotent). Audited `via capability:<cap>`.
  A pending run needs no extra step (`finish_pending_of_ended_tasks_detailed`).

### 5.7 Run view (B14)

JSON object, from `run_view::base` (`id`, `kind` `agent_run`, `user`, `status`, `terminal`, `created_at`, `started_at`, `ended_at`, `deadline_at` (the effective
one), `approvals` (the stored flag; false unless the capability opted in, B17 as amended), `api_key` null) and `run_view::agent_counters` (`profile`, `iterations`, `tool_calls`, `model_calls`, `input_tokens`, `output_tokens`,
`approval_count`, `is_error`), plus:

```json
{"parent_task": {"id": "<uuid>", "external_id": "<capability's task id>"},
 "started_via": "capability:echo",
 "result": "<report text, at most API_RESULT_TEXT_CHARS, once terminal>" ,
 "result_source": "task"}
```

`result` and `result_source` are null until terminal; `result_source` is `"task"` (text blocks of `task.result_content`, framing header stripped as
`report_text` does for the admin API) or `"pruned"` (`result_pruned_at` set: the text is gone). The implementer confirms that `task.result_pruned_at`
(`store/src/task.rs` line 271) is the only pruned marker and that the admin API's `"preview"` fallback is NOT used here (the preview is not written for children, B4).
Start answers with `fresh_view`-style output (`pending`, no result). `user` is `{"id": "<uuid>"}` only (amended in final review): the gateway run view never carries `username` or `integration`, because a capability learns a username only through `identity_claims.username` on a verified channel. The admin views keep the full `UserRefs` reference.

### 5.8 Manifest `uses.agents` object form

- Amended: `tools` is optional and `approvals` is added to the object form (docs/specs/2026-12-22-v2-capability-run-approvals.md 5.1).
- Types (`store/src/registry.rs`): `Uses.agents: Vec<AgentUse>`;
  `#[serde(untagged)] enum AgentUse { Name(String), Scoped(ScopedAgentUse) }`, `#[serde(deny_unknown_fields)] struct ScopedAgentUse { profile: String, tools: Vec<String> }`;
  `AgentUse::profile()`, `AgentUse::ceiling() -> Option<&[String]>`. Serialization keeps the string form for `Name`, so a manifest without ceilings is byte-identical
  (existing JSONB rows and the `Vec::is_empty` skip are unchanged).
- Schema (`crates/proto/schemas/manifest-capability.schema.json`, `agents`): items `oneOf` the profile-name string and an object `{profile (name pattern), tools (array,
  minItems 1, maxItems 64, uniqueItems, item pattern as profile tools)}`, `additionalProperties: false`, required both; `maxItems 20`; the conformance fixtures gain both
  forms.
- Validation (`admin/validation.rs` `uses_name_errors`): at most 20 entries; each profile a valid profile name (`valid_agent_profile_name`); unique by profile across both
  forms; each tools item valid (the profile tool-item rule) and unique within the entry; 1..=64 items. A ceiling entry that lists no item matching any tool is not an error.
- Application: `gateway/agent_runs.rs` step 8 finds the entry by `profile()`; the ceiling travels in `AdmitOrigin::Capability`/`CapabilityTask` to `admit_core`, which, right
  after `effective_tools(..)`, retains only names `n` for which some ceiling item satisfies `item_matches(item, n, capability)`. Foreground and background alike (B15).
- Compatibility: an old binary's `Vec<String>` fails on an object entry: the manifest PUT is refused by an old replica and a stored object entry fails closed (the
  manifest reads as declaring nothing, with the existing warning). Rollout: roll all replicas before any operator writes an object entry (INSTALL "Operating subagents",
  rollout text extended).

### 5.9 Admin and metrics (B18)

- `GET /admin/agent-runs`: query keys `capability` (valid capability name; filters `started_via = 'capability:<name>'`) and `parent_task` (UUID; filters through the
  child task's `parent_task_id`); `RunFilter` gains both; invalid values 400 `invalid_id`/`invalid_capability`. `run_summary` and `run_full` add `parent_task`
  (`{id, external_id}` or null). `deadlines_of` reads the deadline through `agent_run.task_id` for any channel (a new store function replacing the `kubeclaw-api`
  scope for the admin path only). The task admin views (`admin/task_routes.rs`) show `parent_task`; `GET /admin/tasks` also accepts `parent_task`. `docs/openapi.json`
  is regenerated (`cargo test -p kubeclaw-coordinator --test docs_openapi regenerate -- --ignored`); the gateway routes are not in the OpenAPI document.
- Metrics: `kubeclaw_agent_runs_total{profile,mode,status,started_by}` (`record_run` and `runs_total` take `started_by`); `kubeclaw_gateway_requests_total` route
  `agent_runs` covers the new paths; the metric help text and `docs/INSTALL.md` metrics table are updated.
- Audit: the start is audited by the policy checks (allow rows with `via capability:<cap>`) and `audit_task`; cancel by `cancel_task_labelled`; the cascade by
  `cancelled_by` and the trigger's `authz_audit` rows.

### 5.10 SDK `gateway` feature (B19)

`crates/capability-sdk/Cargo.toml`: `gateway = ["fetch"]`; new module `src/gateway.rs` re-exported from `lib.rs` under `#[cfg(feature = "gateway")]`. No new dependency
(reqwest, tokio, serde, serde_json, tracing from `fetch`).

```rust
/// Errors of every gateway call.
#[derive(Debug)]
pub enum GatewayError {
    /// 409 `task_not_running` or 401 `task_ended` from the delegation or from a run route: the parent task is over. Do not retry.
    TaskEnded,
    /// Any other non-2xx: HTTP status, the gateway's code (the text before the first ':' of the error message, e.g. `not_declared`) and the full message.
    Refused { status: u16, code: String, message: String },
    /// 429 with `Retry-After` (seconds, default 1, clamped to 60) for `concurrency_cap`, `capacity_reached`, `task_budget_exceeded`, `too_many_runs`. (amended in final review)
    RateLimited { code: String, retry_after: std::time::Duration }, // amended in Task 14: `code` tells the permanent `task_budget_exceeded` from the transient 429s
    /// Network, TLS, timeout or a malformed body.
    Transport(String),
}
impl std::fmt::Display for GatewayError { /* .. */ }
impl std::error::Error for GatewayError {}

/// Mints and refreshes the Task-mode delegation of one task. Cheap to share (`&self`); refreshes are single-flight.
pub struct TaskDelegation { /* http, gateway_url, service_token (Mutex), external_id, cached (token, minted_at, ttl), refresh lock */ }
impl TaskDelegation {
    pub fn new(http: reqwest::Client, gateway_url: impl Into<String>, service_token: impl Into<String>, external_id: impl Into<String>) -> Self;
    /// Replaces the service token used for the next refresh (the capability rotates its own service token).
    pub fn set_service_token(&self, service_token: impl Into<String>);
    /// The current delegation; refreshes (`POST {gateway_url}/v1/tasks/{external_id}/delegation`) when less than 20% of its lifetime or 60 s is left.
    pub async fn token(&self) -> Result<String, GatewayError>;
    /// The task's deadline from the last delegation response (RFC 3339), if one was minted.
    pub fn deadline_at(&self) -> Option<String>;
}

#[derive(Debug, Clone, Default)]
pub struct StartRun {
    pub profile: String,
    pub task: String,
    pub attachments: Vec<String>,
    pub deadline_seconds: Option<u64>,
    /// Derive it from the task's external id and the step: e.g. `format!("{external_id}:{step}")`.
    pub idempotency_key: Option<String>,
}

#[derive(Debug, Clone, serde::Deserialize)]
pub struct ParentTaskRef { pub id: String, pub external_id: String }

/// The run view. Unknown fields are kept in `extra`, so a newer coordinator never breaks an older SDK.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct RunView {
    pub id: String, pub status: String, pub terminal: bool, pub profile: String, pub is_error: Option<bool>,
    pub created_at: String, pub started_at: Option<String>, pub ended_at: Option<String>, pub deadline_at: Option<String>,
    pub parent_task: ParentTaskRef, pub started_via: String,
    pub iterations: i64, pub tool_calls: i64, pub model_calls: i64, pub input_tokens: i64, pub output_tokens: i64,
    pub result: Option<String>, pub result_source: Option<String>,
    #[serde(flatten)] pub extra: serde_json::Map<String, serde_json::Value>,
}

pub struct Started { pub run: RunView, /** true on a 200 key replay */ pub replayed: bool }
pub struct RunPage { pub items: Vec<RunView>, pub next_cursor: Option<String> }
pub struct Cancelled { pub run: RunView, /** true when the task had already ended (200) */ pub already_ended: bool }
#[derive(Debug, Clone, Default)]
pub struct ListRuns { pub status: Option<String>, pub limit: Option<u32>, pub cursor: Option<String> }

pub struct AgentRuns { /* http, gateway_url */ }
impl AgentRuns {
    pub fn new(http: reqwest::Client, gateway_url: impl Into<String>) -> Self;
    pub async fn start(&self, delegation: &TaskDelegation, req: &StartRun) -> Result<Started, GatewayError>;
    /// `wait`: `None` or zero returns at once; otherwise the gateway holds the request up to that long (clamped to 25 s) until the run is terminal.
    pub async fn get(&self, delegation: &TaskDelegation, id: &str, wait: Option<std::time::Duration>) -> Result<RunView, GatewayError>;
    pub async fn list(&self, delegation: &TaskDelegation, query: &ListRuns) -> Result<RunPage, GatewayError>;
    pub async fn cancel(&self, delegation: &TaskDelegation, id: &str) -> Result<Cancelled, GatewayError>;
}
```

Behaviour: every call sets `x-kubeclaw-delegation` from `delegation.token().await?`; `start` sends `Idempotency-Key` when set and `background: true`; `get` with a wait applies a
per-request timeout of `wait + 10 s` (the caller's client timeout must not be lower; documented); a 401 `task_ended` or 409 `task_not_running` becomes `TaskEnded`; the
error `code` is parsed from the Anthropic-shaped body (`error.message` up to the first `:`); a response body over 1 MiB is a `Transport` error. `TaskDelegation` takes
the broker URL plus `/kubeclaw-gateway` as `gateway_url`. Example `examples/background_runs.rs` (feature `gateway`) shows start, wait, read, then complete.

### 5.11 Configuration

`KUBECLAW_AGENT_MAX_PER_TASK`: default 4, ASCII digits only within `1..=20`; anything else aborts startup. Parsed by `config.rs` `parse_agent_max_per_task` beside
`parse_agent_max_background`, carried in `AgentRunLimits` (`turn/control.rs`, `DEFAULT_AGENT_MAX_PER_TASK`), listed in the env-reference test array (`config.rs`
~line 1721), the chart values and `docs/INSTALL.md` (variable table and "Operating subagents"). No other new variable at first build; the waiter caps (32/8) were constants beside
`MAX_AGENT_RUN_REQUESTS`.

## 6. Error table (gateway routes)

Body shape: Anthropic-style `{"type":"error","error":{"type":..,"message":"<code>: <text>"}}` (`gateway/error.rs`). "audited" = a deny row with `via` before the response.

| Status | Code (message prefix) | Routes | Cause |
|---|---|---|---|
| 400 | `invalid_request_error` | all | malformed body, query, id, `Idempotency-Key`, `deadline_seconds` outside 30..=86400 or with a foreground body, unknown keys (audited) |
| 401 | `no_token`, `invalid_token` | all | no or bad delegation |
| 401 | `task_ended` | all (Task mode) | the task this token was issued for has ended, so reads end with the parent (not audited beyond the existing admission row) |
| 403 | `wrong_kind` | all | Turn token with `background: true` ("background runs need a task delegation"); Task token without it; service token; `via tool:` |
| 403 | `not_declared` | start | profile (or attachments) not in the live `uses` |
| 403 | `agent profile not available`, `attachment not available` | start | user, channel, profile or handle refuses (audited by the policy check) |
| 403 | `quota exceeded for agent_run; retry after <n>s`, `quota exceeded for task_create...` | start | quota (the token spent stays spent) |
| 403 | `principal_disabled`, `bad_token` | all | disabled user; forged or inconsistent claims, or a token that claims a task of `source 'agent'` |
| 404 | `not_found_error` | get, cancel | unknown id, another task's run, another user's run (one text) |
| 408 / 413 | `request_timeout`, `request_too_large` | start, cancel | body not received in time; body over 64 KiB |
| 409 | `task_not_running` | start | the parent ended, was not found, changed conversation, or the user/conversation row is gone (do not retry) |
| 409 | `task_deadline_too_close` | start | the parent has under 30 s left |
| 409 | `idempotency_key_used` | start | the key's run id exists as a task but no matching run row (burned) |
| 409 | `request_in_progress` | start | another start of the same user held the start lock for 10 s |
| 429 | `too_many_runs` | start | the parent already has `KUBECLAW_AGENT_MAX_PER_TASK` running children |
| 429 | `task_budget_exceeded` | start | the parent's nested-call budget is used up |
| 429 | `concurrency_cap` | all | route permit pool, or the waiter permits of `get` (`Retry-After: 1`; not audited) |
| 429 | `capacity_reached` | start | per-user or global cap; message `capacity_reached: too many running background tasks (limit 20)` or `capacity_reached: too many subagents are running; try later`; `Retry-After: 5`; audited with the code `capacity_reached`; the task row was refused, nothing written, quota tokens spent (amended in final review) |
| 503 | `start_busy` | start | the start gate's permits are all held by other users' starts (`Retry-After: 1`) |
| 503 | `agent_runs_unavailable` | start | no launcher |
| 503 | `database_busy` (`Retry-After: 1`) | start | 40P01 deadlock or lock failure in the start transaction (B25) |

The new reason codes `task_deadline_too_close`, `too_many_runs`, `idempotency_key_used`, `request_in_progress`, `start_busy` and `database_busy` are new `Reason`
variants with fixed status and type (`409 invalid_request_error`, `429 rate_limit_error`, `503 api_error`) and are added to `docs_error_codes.rs`'s table.

## 7. Testing

### 7.1 Unit

- `validate_run_arguments`: `background` and `deadline_seconds` (range, only with `background`), unknown and duplicate keys.
- `AgentUse` serde: string form round-trips byte-identical; object form; `deny_unknown_fields`; mixed list; old-shape `Vec<String>` JSON still loads.
- `uses_name_errors`: cap 20, invalid profile, duplicate across the two forms, empty/too many/duplicate tool items, bad item.
- Ceiling: `retain` via `item_matches` (exact, `*`, `<cap>__*`; ceiling never widens; empty intersection); the manifest schema accepts and refuses the right shapes.
- `capability_run_id`: stable, differs per principal, task, key and profile (and from `api_run_id`).
- Deadline clamp: `LEAST` and the 30 s floor as pure functions; `parse_agent_max_per_task` (unset, bounds, non-digits).
- `route_label` for the new paths; `Reason` status/type table for the new variants; `DeliveryOutcome::Caller` mapping.
- `RunView` assembly: `result_source` `task`/`pruned`/null, `parent_task`, no `task` text.
- SDK (`crates/capability-sdk/tests/gateway.rs`, feature `gateway`, local axum fake): `TaskDelegation` refreshes under 20% / 60 s, is single-flight under concurrent
  `token()`, returns `TaskEnded` on 409 and 401 and does not retry; `AgentRuns` request shapes (`x-kubeclaw-delegation`, `Idempotency-Key`, `background: true`, query),
  202 vs 200 `replayed`, `wait` clamp and timeout, 429 `RateLimited{code, retry_after}`, error code parsing, unknown response fields kept in `extra`, oversized body.

### 7.2 Store tests (`crates/store/tests/capability_background_runs.rs`, real Postgres)

- Migration 0120: column, CHECK (`parent_task_id` with `source <> 'agent'` refused), FK cascade on a parent delete, index present, trigger present; existing rows valid.
- Trigger fires for every ending writer, one test each: `cancel_owned_task`, `cancel_task_as`/`admin_cancel_task`, `cancel_task_system`, `timeout_overdue`,
  `complete_task_in_tx`, the sweep step that ends tasks, the erasure direct UPDATE, and a conversation DELETE (the 0072 trigger cancels the parent, which cascades).
  Each: running children are `cancelled` with `cancelled_by = 'task:<parent>'`, `cancel_reason = 'parent_ended'`, an `authz_audit` row; ended children are untouched; a
  `source 'agent'` child ending fires nothing; the parent's `conversation_id` SET NULL does not fire it.
- `create_task_supervised` with `parent`: success sets `parent_task_id`, `deadline_at = LEAST`, spends one `nested_calls`; every refusal (`ParentNotRunning` for ended,
  wrong source, wrong capability, deadline passed; `ParentDeadlineTooClose`; `TooManyChildren`; `TaskBudgetExceeded`; `Refused task_limit`; `CapacityReached`) writes and spends nothing.
- Exactness under concurrency: N concurrent child starts of one parent with cap 4 create exactly 4; with budget 3 remaining exactly 3.
- Explicit interleavings, two connections each, with advisory-lock or `pg_sleep`-free handshakes (hold the first transaction open on a held lock, release in order):
  - a concurrent conversation delete against a child start: the delete holds the conversation row, the start waits on its KEY SHARE and then refuses `ParentNotRunning` (the
    parent was cancelled and its `conversation_id` set NULL); the opposite order (start first) leaves the delete to cancel the new child; no deadlock either way;
  - a principal erase against a child start: the outcome is either a clean refusal/cascade or SQLSTATE 40P01 surfaced as an error that the start maps to 503 (the test accepts
    exactly these two and nothing else; no orphan child row, no leaked advisory lock);
  - a parent-ending UPDATE racing a start: the start holds the parent `FOR UPDATE`, the ending UPDATE waits, then the trigger cancels the new child; the reverse order refuses the start.
- `TaskRow.parent_task_id` round trip; `list_conversation_tasks`, `cancel_owned_task` and `join_group` ignore children; `enqueue_in_tx` writes no outbox row for a child and
  still writes for its parent; `mark_undeliverable(.., "caller")`.
- Retention: `result_pruned_at` set for a pruned child; the view query returns `pruned`.
- `RunFilter` with `capability` and `parent_task`; the ownership query (own, other task's, other user's, unknown all `None`); keyset list of a task's runs.
- `lock_api_start` with the capability prefix does not block an API start of the same user.

### 7.3 Coordinator integration (`crates/coordinator/tests/capability_background_runs.rs`, DB, fake LLM, in-process gateway)

- Admission matrix: Task token + `background: true` happy path (202, run view, task and run rows, audit rows with `via`); Turn token with background -> `wrong_kind`; Task token
  without background -> `wrong_kind`; Service token and `via tool:` refused; token claiming a `source 'agent'` task -> `bad_token`; `agent_run` claim -> refused; `not_declared`
  without a `uses.agents` entry; `agent:<profile>` and `tool:kubeclaw/run_agent` missing (each audited); channel ceiling denies; attachments path; quota refusals;
  profile unavailable; launcher unwired 503.
- Ceiling: an object entry narrows `effective_tools` (stored on the row), a string entry does not; foreground runs of the same profile are narrowed too; removing the entry
  mid-run does not stop the run; a resume does not widen.
- Idempotency: same key replays 200 with the same run; a different principal, task, key or profile gives a different run; a burned key 409; concurrent same-key starts yield one run;
  `request_in_progress` and `start_busy` under a held lock.
- Limits: per-task cap 429 `too_many_runs`; per-task budget 429 `task_budget_exceeded` and a refused start spends none; the 20-task and global caps; deadline floor 409
  `task_deadline_too_close`; deadline clamped to the parent's.
- Cascade: parent cancel (admin, model tool, capability complete route, timeout) cancels a running child; the run ends `cancelled` through `watch()`; a pending child is ended by
  the sweep; a start racing the parent's end leaves no running orphan.
- Execution: the run uses the parent's conversation, user and channel; `agent_started_via` in inner hook payloads (also after a resume); usage charged to the user; approvals
  excluded.
- Delivery and hooks: a completed child gets `delivery_status = 'undeliverable'` reason `caller`, no follow-up turn, no `on_task_complete` outbox row, no notice; the parent still gets
  exactly one follow-up; inner guard notices still delivered; a child is invisible to `kubeclaw/list_tasks`, `cancel_task`, `join_tasks`, visible in the admin views with `parent_task`.
- Read routes: get with and without `wait` (returns on terminal, times out at the bound, waiter permit 429), list with filter and keyset, cancel (202, 200 idempotent, audit
  `cancelled_by capability:<cap>`), 404 for another task's and another user's run, `task_ended` once the parent ended, `pruned` result after the retention pass.
- Resume after restart (the integration-level coverage of B20): a second `TurnDeps` instance recovers the expired lease of a capability-started background run and finishes it with
  its `started_via`, `parent_task_id` and narrowed ceiling intact, one result, one `complete_run`.
- Admin: `/admin/agent-runs?capability=&parent_task=` filters, `parent_task` keys in summary and full, deadline shown for a non-API run; metrics `started_by` label; OpenAPI parity test.
- Foreground regression: the GW tests (`gateway_agent_runs*`) still pass, including the permit-order change.

### 7.4 e2e (`e2e/tests/capability_background_runs.rs`)

Two concurrent users (two seeds: channel instance plus username), `capability-echo` as the capability, the test process as the engine worker. The worker is the SDK on a
tokio current-thread runtime (`tokio::runtime::Builder::new_current_thread()` per worker thread; Alice and Bob run in two threads). Per user: `slow_task` creates the parent task
through a normal chat turn; the worker mints a service token with the CLI as `background_tasks.rs` does, builds `TaskDelegation` and `AgentRuns` (gateway URL through the broker
`/kubeclaw-gateway`), starts runs (the fake LLM answers `echo: <task>`), `get(wait)` until terminal, reads the results, then completes the parent through the gateway. Assertions (B21):

- each run's principal, channel and conversation are that user's; `started_via capability:echo`; `parent_task_id` set; usage charged to that user;
- no follow-up for the runs, exactly one follow-up per parent into the right conversation;
- Bob's delegation reading Alice's run gets 404;
- the ceiling narrows `effective_tools` (an `{profile, tools}` entry in the echo manifest);
- cancelling the parent cancels a long-running child;
- an idempotent replay returns the same run.

Resume after a coordinator restart is covered at the integration level (7.3); generic background-run resume has existing e2e coverage in `e2e/tests/subagents.rs`. The new file is mapped in
`e2e/gate/affected.map` the way `agent_run_api` is (source files to test names); `e2e/Cargo.toml` gets the path dev-dependency (B20). Docs pins: `e2e/tests/docs_subagents.rs` (section 8).

## 8. Docs to change

- `docs/capability-author-guide.md`: rewrite 5q "Starting subagent runs" (two modes: foreground with a Turn token as today, background with a Task token; routes, requests, response,
  errors, idempotency, deadline, cascade, "read every child result BEFORE completing the parent", the object form of `uses.agents` and its reach semantics, `uses.agents` entry at section 1
  line and the 5r manifest reference); a NEW section "Porting an agent framework" with the engine checklist: keep state per task (never a process-global map keyed by anything but
  the task's external id); never reuse one user's delegation or results for another (a delegation, a run id and a result belong to one task and one user); derive idempotency keys from
  the task external id and step; read every child result before completing the parent; refresh the delegation with `TaskDelegation` and treat `TaskEnded` as final; cancel children
  on your own abort; handle `429` with `Retry-After`; use `wait` instead of a hot poll; a worked example with the SDK.
- `docs/ADMIN-API.md`: `GET /admin/agent-runs` filters and `parent_task`/`started_via` in the run and task views; manifest `uses.agents` object form; the `409/429` rows that the admin
  tables name (`docs_admin_api.rs` derives field and error sets from code).
- `docs/INSTALL.md`: `KUBECLAW_AGENT_MAX_PER_TASK` (table and "Operating subagents"), migration `0120` under "Upgrading", rollout note for the object form, the metric label, the operator
  kill switches (B15), accounting (children count toward the 20 running tasks and the global cap).
- `docs/PROJECT-STATE.md`: rewrite the risk 300 text (background runs from the gateway added; risk 114 and the remaining non-goals unchanged), status row and "Current numbers"
  (migration 0120); new residual risks numbered after finding the highest (it was 512 before this work; re-check before writing, then continue from it, so 513 onward): (a) the cascade is
  a trigger on every `task` status update (cost and a new pattern); (b) a running child survives manifest or ceiling changes (B15); (c) a child's result is readable only while the parent
  task lives and until retention prunes it; (d) reach: an engine's runs use the profile's whole tool set narrowed only by the optional ceiling (risk 312's counterpart); (e) a refused
  start after the quota check keeps the token spent; (f) `database_busy` on deadlock; (g) the engine's own state (not KubeClaw's) decides cross-user safety, hence the porting checklist.
- `CHANGELOG.md` `[Unreleased]`: Added (SDK `gateway` feature and the items in it; gateway background start and read routes; `uses.agents` object form), Operator change
  (`KUBECLAW_AGENT_MAX_PER_TASK`, migration 0120, `/admin/agent-runs` filters, metric label).
- `docs/scenario-gaps.md`: update the row(s) that say "no background runs started from the gateway" (the subagent row near line 168 and the external run-agent API row's cross-reference to
  5q) and add the capability-engine port as supported with its limits.
- `docs/openapi.json`: regenerate (5.9).
- Docs pins in `e2e/tests/docs_subagents.rs` (`gateway_started_runs_are_documented`): the pin `"no background runs started from the gateway"` in PROJECT-STATE is replaced (the risk 300
  text is rewritten) and the `"risk 114 stands"` pin is kept; the 5q headings and strings it pins are kept or updated with the rewrite; a new test `capability_background_runs_are_documented`
  pins the new 5q strings, the "Porting an agent framework" heading, the new risk numbers, `KUBECLAW_AGENT_MAX_PER_TASK` in INSTALL and the CHANGELOG entry. `docs/DOC-TESTS.md` names it.
  The other docs tests (`docs_admin_api.rs`, `docs_env_reference.rs`, `docs_error_codes.rs`, `docs_derived.rs`) are run and updated for the new keys, variable and codes.

## 9. Non-goals

- **Service-mode run-as user.** A Service token has no user and no task; letting an engine start runs "as" a user from a service identity would need a new identity-assertion rule and
  would widen what a service principal can do. The Task token already carries the right user.
- **Gateway `/events` (a stream of run events).** The engine polls with `?wait=`; the admin API's `/events` stream rides the admin listener and its session model, and a gateway stream
  would need a new permit pool and token-lifetime rules. YAGNI until an engine needs push.
- **Automatic retry of a failed run.** Retry policy belongs to the engine (it owns the idempotency key and the step); KubeClaw's resume already covers coordinator failure.
- **Delivery of run results to the conversation.** The result goes to the capability, which decides what the user sees; the parent task's completion is the one follow-up (B4, B6).
- **Turn-mode background runs.** The Turn token dies with the turn, so the engine could not poll or cancel; a Task token is the lifetime the engine already holds.

## 10. Accepted limits and residual risks

- A child's result is readable only through the engine's Task token: after the parent ends, the token is refused and children are cancelled. Engines must read first (B13); a
  crashed engine loses unread results, which stay on the child task row only for admins.
- The cascade is a database trigger on every `task` status update that leaves `running` for a capability task. It costs one index probe per ending task; the trigger is new
  (first UPDATE trigger on `task`), hence the per-writer tests.
- Running children outlive manifest, ceiling and profile changes (B15, Q21); kill switches are cancelling the parent, removing `uses.tasks`, or disabling the user.
- A refused start after the quota checks keeps the quota token spent (as the API path); a refused start inside the transaction spends nothing. A read-only pre-check of the parent runs before the quota and the listing and answers the same codes, so only a change after that read reaches the transaction.
- A start can fail 503 `database_busy` on a Postgres deadlock between a principal erase or conversation delete and a start; the engine retries (`Retry-After: 1`).
- Reach is an operator decision (risk 312 applies unchanged): listing a profile gives the capability a run with that profile's tool set; the optional `tools` ceiling narrows it.
- Children are not joinable and not visible to the model; a user cannot cancel one from chat, only by cancelling the parent task or through the admin API.
- Approvals inside these runs have their own accepted limits and residual risks (docs/specs/2026-12-22-v2-capability-run-approvals.md section 13; PROJECT-STATE risks 520 to 530).
- `wait` is a 1 s DB poll (as the admin API); 32 waiters gateway-wide, 8 per capability by default (`KUBECLAW_GATEWAY_MAX_RUN_WAITERS`, `KUBECLAW_GATEWAY_MAX_RUN_WAITERS_PER_CAPABILITY`).
- Delivery of a child is `undeliverable` (reason `caller`), so a retention pass prunes its result like any undeliverable task (`result_pruned_at`; view `pruned`).
- Single database truth: any replica can serve the routes; the start lock is a session advisory lock on one pinned connection per start (the API's cost and limits apply: the gate bounds
  pinned connections).
- The engine's own cross-user safety (state keyed per task, no shared delegation or result cache) is the author's responsibility; the porting checklist is the mitigation (residual risk
  in PROJECT-STATE).
- An old coordinator replica fails closed on an object `uses.agents` entry; roll every replica before using the object form.

## 11. Implementation order (for the plan)

1. Store: migration 0120, `TaskRow.parent_task_id`, `NewTask.parent`, `create_task_supervised` changes, `cancel_task_labelled`, hidden-children predicates, outbox predicate, queries and tests.
2. Manifest: `AgentUse`, schema, validation, ceiling application in `admit_core`, tests.
3. Coordinator: `AdmitOrigin::CapabilityTask`, `AgentLauncher::start_background`, gateway start route and reorder, read/list/cancel routes, permits, `Reason` variants, delivery and event skips,
   `background_context`, config, integration tests.
4. Admin and metrics: filters, views, `started_by` label, openapi regeneration.
5. SDK `gateway` feature, tests, example.
6. e2e test and fixture changes.
7. Docs and pins; run the docs tests and the workspace tests.
