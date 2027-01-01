# v2 task-bound direct tool calls

Date: 2027-01-01. Status: built. Amends `docs/specs/2026-12-05-v2-tool-call-api.md` (the start body) and
`docs/specs/2026-12-24-v2-task-target-scope.md` (TS6, TS8, section 3). Migration `0135_tool_call_binding.sql`. Risks 633 to 637.

## 1. Request

An integration (a capability that calls tools for its users, through one shared API key user) starts direct tool calls
(`POST /v1/tool-calls`) for work that belongs to one of its end users' engagements. Two things were missing:

- the call ran unscoped: the engagement's target scope (the broker's scope checks and the task's per-task NetworkPolicy) did not
  apply, so a tool pod reached what its egress profile allowed, not what the engagement allows;
- the call was the integration user's alone: the end user's erase did not remove it, and every call of every end user counted
  against the integration user's API cap (5 by default), so one busy end user blocked all others.

## 2. Decisions

### D1. `bound_task: {capability, external_id}` (optional)

`POST /v1/tool-calls` takes `"bound_task": {"capability": "<name>", "external_id": "<id>"}`. Both members are required strings; no
other member (`400 unknown_field`, `field` `bound_task.<name>`). `capability` is a capability name; `external_id` is a task external id
(1 to 128 of `[A-Za-z0-9._:-]`, first alphanumeric), matched case-insensitively. Anything else is `400 invalid_bound_task`
(`field` `bound_task`; the text names the rule, never the value).

- The capability is part of the reference because an external id is unique only per capability, and because it lets the grant be
  checked before any task row is read (D4).
- The name is not `task`: on run objects `task` is the task text, and a view never retypes a key.
- Only `POST /v1/tool-calls` takes it; `POST /v1/agent-runs` does not (a model run bound to another user's task is a larger trust
  question).
- The tool-call object and list item gain `bound_task` (`{capability, external_id}`, the external id as stored) and `subject`
  (`{id}`), both `null` when unbound. The subject is named by id only. The operator views gain `bound_task` with its `id` and
  `subject` as a full user reference. Delegated run items inherit the owner's list item keys.
- CLI: `kubeclaw-admin tool-call start ... --bound-task-capability <name> --bound-task <external_id>` (both or neither).

### D2. Who may bind a call to which task

All of:

1. The caller holds `invoke task_call:<capability>` for the user AND in the `kubeclaw-api` channel ceiling (`via` `api`, audited like
   `api:tool_calls`). Nothing grants it by default and no other grant covers it (patterns never cross kinds). `task_call:*` is every
   capability: an operator choice with that reach.
2. The task is a running capability task of that capability inside its deadline. Job and agent tasks are never bindable.
3. The task's user (the subject) is an active human user and not the anonymous principal.
4. When the subject is not the caller, the caller is an integration user (`kubeclaw-admin user set-integration <u> on`). Acting on
   another user's engagement is an integration's act; a broad role that reaches humans does not make every member one.

Rejected: "the caller must own the task" alone (the shared integration user never owns end users' tasks; it stays covered, since rule 4
does not apply to one's own task); proving the capability by its delegation token (a second credential on every request, and the admin
listener does not verify gateway delegations); a key-level "acts for capability X" attribute (a key-creation change and a new escalation
rule, where a grant is audited, revocable, ceiling-bound and dominance-guarded today).

### D3. What binding changes, and what it never changes

Changes:

- The call's own task row is created with `scope_from` = the bound task: it carries a copy of the task's target scope and root
  (the existing copy path, TS8). Execution is unchanged: the run's scope task is its own task, whose copied scope gives the scoped broker
  token, the broker's scope checks, and (with `KUBECLAW_TASK_NETWORK_POLICIES` on) the task's `kc-task-<root>` NetworkPolicy for a
  `network: profile` pod, the same policy object as the task's own runs. With the gate off such a pod is refused (TS28).
- The subject is stored on the run (`agent_run.subject_principal`, with snapshots of the bound task's id, capability and external id)
  and used for erase (D6), the API cap (`KUBECLAW_AGENT_RUN_API_MAX_PER_PRINCIPAL` counts a bound call for its subject, not the caller),
  the start quotas (`agent_run`, `task_create`) and attribution.
- The call's deadline is at most the bound task's (in SQL). The call ends `failed` with `the task this call was bound to is no longer
  running` when the task stops or its user is no longer active: checked when a pending call is claimed, when a parked call resumes after
  its approval, and by the run's watcher.
- While a call bound to an unscoped task still has its run row, a later scope on that task is `target_scope_too_late` (TS6: every run of
  a task shares its scope; the call was an unscoped sibling). The check reads the run rows: once the caller deletes an ended call
  (`DELETE /v1/tool-calls/:id`) or the call is erased, the task can be scoped again. Set the scope (the first background start) before
  binding calls.
- A call parked on an approval is not watched: it outlives its task until its approval is decided or expires (it still counts against
  the subject's API cap, and its own task row keeps the copied scope root, so the `kc-task-<root>` policy stays while that row runs); at
  the resume it ends with the fixed text. A running call keeps its scoped broker token until the watcher's next poll sees the task end.

Never changes: the admission and run principal is the caller. Every authorization (`api:tool_calls`, `task_call:<cap>`, `tool:<name>`,
credentials, the ceiling), the key's tool scope, the argument schema and guards, the approval gate (the caller decides, never the
subject), the output rules and the audit principal are the caller's. No subject grant or credential is used. The capability's `uses.*`
ceilings do not apply (this is no capability-started run): the operator scopes the integration user's grants. The record stays the
caller's (it reads, lists, cancels and deletes it); the idempotent id ignores the binding, and a replay returns the first call whatever
`bound_task` the repeat names. The `tool_invocation` quota and the running-task cap (`KUBECLAW_TASK_MAX_RUNNING_PER_PRINCIPAL`) stay the
caller's: moving them needs a second principal threaded through every dispatch site, where a mistake would authorize as the wrong
principal; the per-subject API cap is what fairness needs. No task budget is spent, and the bound task's child limit and nested-call
budget are not touched (the call is not a child). No network path is added: a profile pod reaches a task's host targets only through the
broker with the scoped token; there is no CONNECT route and no layer-3 rule for names.

### D4. Answers

| When | Answer |
|---|---|
| `bound_task` malformed | `400 invalid_bound_task`, `field` `bound_task` |
| unknown member inside it | `400 unknown_field`, `field` `bound_task.<name>` |
| no `invoke task_call:<capability>` (user or ceiling) | `403 task_not_permitted`, before any task is read, with its deny audit row |
| no running task of that capability with that id, or ended, past its deadline, a job or agent task, or its user disabled, anonymous or not human | `404 not_found`, `field` `bound_task`, one text: `no running task of that capability has this external id` |
| another user's task and the caller is not an integration user | `403 task_not_permitted` (after the lookup: the caller holds the grant) |
| the task stopped between the check and the insert | the same `404`; nothing written, the key not burned |

Order on the route: after `403 api_not_permitted` comes the grant check, then the idempotency step (a replay is served even when the
task has ended since), then the lookup and the integration rule, then the tool and the run refusals. Both new refusals count as
`denied` in `kubeclaw_agent_api_runs_total`.

### D5. Data and the start transaction

Migration `0135_tool_call_binding.sql`: `agent_run.subject_principal` (FK to the user), `bound_task_id` (no FK: task rows are scrubbed
and purged on their own schedule), `bound_task_capability`, `bound_task_external_id`, the check `agent_run_binding_shape` (all four set
or none, and only on `started_by = 'api'` rows) and two partial indexes.

`task::create_bound_task_with_run` inserts the call's task and its pending run in ONE transaction. In the place of the parent step of the
fixed lock order it reads the subject's user row `FOR SHARE` (active, human, not anonymous: a concurrent disable waits for this commit,
so an erase, which needs the user disabled first, always sees the call) and the bound task row `FOR SHARE` (running capability task of
the subject inside its deadline; this also serializes against a concurrent scope set, which holds the row `FOR UPDATE`). Either missing
is `ParentNotRunning`: nothing is written. The insert's existing `LEAST(..)` caps the deadline at the task's, and its `scope_from`
subselect copies the scope after the lock.

### D6. Erase of the subject

`erase_principal` of the subject: cancels the running own tasks of its bound calls with its own running tasks; deletes the egress rows
of its bound calls while their run rows still name them; erases each bound call's API conversation exactly as `DELETE /v1/tool-calls/:id`
does (`erasable_conversation_ids` and `still_erasable` include them), counted in `conversations_erased`. The store transaction backstops
it: the run select, the parked approval cancel and the run delete cover `subject_principal`, the call tasks are cancelled and scrubbed,
and their egress rows are deleted. The caller's erase removes its bound calls too (they are its runs).

Not erased with the subject: the caller's `authz_audit` rows (tool and resource names, run ids, never arguments), the task audit row
(ids only) and metrics. An egress event that the broker reports after the erase for a bound call's Job finds no workload row and is
stored as an event of the principal the broker reports (the caller). Rows written in the window of the erase itself can also survive
under the caller with the deleted run's id: an ingest that committed after the bound rows were deleted, or a Job's workload row
registered by a call still starting. They name no subject and hold no arguments.

### D7. Audit

- `authz_audit`: the `invoke task_call:<capability>` decision (allow or deny, principal the caller, channel `kubeclaw-api`, `via`
  `api`), next to `api:tool_calls` and `tool:<name>`.
- The call's task row: `task created (bound to task <uuid>, subject <uuid>)` (ids only).
- The bound-task stop: the run ends `failed` with the fixed text and the task's normal end audit.
- The 404 and the integration 403 after an allowed grant write no extra row (as `tool_not_available`); they are counted and logged.

## 3. Threats

- T1 Confused deputy across users. A `task_call:<cap>` holder acts in every running task of that capability, for every user; it cannot
  be narrowed to one engagement; `task_call:*` is every capability. Mitigated by the default-deny grant under the ceiling, running
  capability tasks only and the integration rule. Risk 633.
- T2 Egress change. Binding moves a profile pod from its egress profile to the task's per-task policy (the task's `cidr` targets inside
  the operator's allow ranges, plus the broker) and away from the profile's other egress. Broker-side the scope only narrows. This is why
  T1's rule is a grant. Host targets stay broker-only.
- T3 Existence oracle. The grant is checked before any task read; one 404 text; the integration 403 only after the grant passed.
- T4 Resource use against the subject. The integration spends the subject's `agent_run` and `task_create` quota and API cap and can
  block the subject's own API runs, limited to subjects with a running task of a granted capability. Tokens spent on a start that then
  loses the race (the task stops, or the caller's running cap fills, between the check and the insert) are not refunded. A call bound
  early to an unscoped task also keeps the capability from scoping that task while its run row exists. Risk 633 (with T1).
- T5 Erasure completeness. D6 and the `FOR SHARE` lock on the subject's user row. Residuals in D6.
- T6 Lifetime. Deadline capped in SQL; checked at claim, at resume and by the watcher. The copied-scope task keeps `kc-task-<root>` only
  while the call runs.
- T7 Scope integrity. A binding never sets, widens or changes a scope; the copy is read under the bound row's lock; an unscoped bound call
  blocks a later set.
- T8 Grants unchanged. The subject's grants and credentials are never used; the capability's `uses` ceilings do not apply. Approvals of a
  bound call are decided by the caller, never the subject. Risk 634.
- T9 Revocation. Revoking `task_call:<cap>` or clearing the integration flag does not stop running bound calls (checked at start only,
  as every start grant). Risk 635.
- T10 Fairness limits. The per-subject API cap is read under the caller's start lock: starts through different key users for one subject
  can exceed it by the number of concurrent starts. `tool_invocation` and the running-task cap stay the caller's. Risks 636 and 637.
- T11 Information exposure. The caller sees the subject's id, never the username; operators see both.
- T12 Idempotency. A replay ignores `bound_task`.
- T13 Lock contention. `FOR SHARE` on the subject's user row and the task row for one short insert transaction: an update of either
  waits milliseconds.

## 4. As built

- Store: `agent_run::BoundTask`, `RunRow` binding fields and `RunRow::binding`, `task::create_bound_task_with_run`, `task::bound_candidate`,
  `task::bound_call_live`, `agent_run::running_bound_task_ids_of_subject`, `egress::erase_runs_of_subject`; `count_active_api_runs`
  counts a bound call for its subject; `has_agent_child` includes bound calls.
- Coordinator: `turn::agent::BoundTaskRef` and `validate_tool_call_start`; `turn::agent::api` (`TASK_CALL_KIND`, `TaskNotPermitted`,
  `BoundTaskNotFound`, `resolve_binding`); `task::agent::BOUND_TASK_ENDED_TEXT` (`run_context_or_end`, `watch`, `end_watched_stop`);
  the views in `admin/tool_call_api.rs` and `admin/agent_routes.rs`; `principal_erase.rs`.
- Tests: `crates/store/tests/tool_call_binding.rs`, `crates/store/tests/migrations_tool_call_binding.rs`, the task-bound cases of
  `crates/coordinator/tests/tool_call_api_routes.rs`, `admin_tool_call_operator_view.rs`, `admin_user_erase.rs` and
  `hook_scope_own_runs.rs`, and the cluster case `a_task_bound_call_runs_in_the_tasks_scope_for_its_subject` in
  `e2e/tests/tool_call_api.rs`.
