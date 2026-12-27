# v2 capability task state, deadline extension, nested-call limit and admin task visibility

Status: built. Paths are relative to the repository root. It adds two capability gateway routes (`GET /v1/tasks/:external_id`, `POST /v1/tasks/:external_id/extend`), one request `_meta` key (`kubeclaw/tasks_allowed`), one manifest member (`uses.nested_calls_per_task`), four new keys on the admin views (`progress`, `progress_at`, `cancel_reason` and the tree), one admin route (`GET /admin/tasks/:id/tree`), one source-scan and one cluster test file, and the docs that go with them. It adds no migration, no environment variable, no RBAC rule, no network rule and no chart value. With no capability using the new routes, no manifest member and no reader of the new admin keys, nothing changes.

## 1. Context and request

Four small gaps in how a capability sees and bounds its own background task, and two in what an operator sees of it:

- **A capability cannot read its own task.** After a restart it cannot ask whether a task it started is still running, ended, or was cancelled, and why. The cancel notice is durable for 24 hours but is a push, not a read.
- **A capability cannot tell whether a task would be accepted.** A result may carry a task handle (`_meta["kubeclaw/task"]`), but inside a subagent run the handle is ignored with a warning. The capability learns that only by the later empty `404` of its completion.
- **A task's deadline is fixed at creation.** A long task has to ask for up to seven days at the start, whether it needs them or not.
- **The nested-call limit is one number for the whole deployment** (`KUBECLAW_GATEWAY_MAX_NESTED_CALLS_PER_TASK`, default 256), though capabilities differ a great deal in how chatty a task of theirs should be.
- **An operator cannot see what an engine task is doing.** The progress note is shown to the model and to the owning capability only; the admin task view hides why a task was cancelled; there is no view of a task together with the runs it started.

The work, in two parts:

- **State and limits (C):** a read of the capability's own task, an extend route, the `kubeclaw/tasks_allowed` hint, and `uses.nested_calls_per_task`.
- **Visibility (D):** the progress note and its time on the admin task and run views, the stored cancel reason on the admin task view, and one admin route that shows a task with its children.

Not part of this change: a list route for a capability's tasks, the kc-approval-ui page, activity that survives a restart, and client methods in the capability SDK (section 10).

## 2. Facts the design rests on (verified in the tree)

- **Capability task routes.** `crates/coordinator/src/gateway/mod.rs` `router` registers `POST /v1/tasks/:external_id/{complete,delegation,progress}` and the Job-side `POST /v1/tasks/self/{progress,output,output/finish}`; the static `self` segment wins for those three paths only. Every route is `POST` with `.fallback(method_not_allowed)`; no `GET` exists under `/v1/tasks`.
- **Auth and the empty 404.** `crates/coordinator/src/gateway/tasks.rs`: `complete_run`, `progress_run` and `delegation_run` run `take_pre_auth`, `authenticate`, `take_route(Pool::Other, ..)`, `check_id`, `check_kind_and_via` (service mode, `via` = `capability:<name>`, depth 1, `sub` = that capability's own service principal) and `admit_caller` (live manifest, `uses.tasks`). The row is looked up by `(source = 'capability', the token's capability, external_key)` (`task::find_by_external_id`), so another capability's id and an unknown id take one path to `not_found(state, claims, caller)`: an empty `404`, with at most one probe audit row per capability per minute from an in-memory `ProbeLimiter`. A task that is not running is `Reason::TaskNotRunning`, `409 task_not_running` (`CompleteOutcome::NotRunning`, `ProgressOutcome::NotRunning`), with no end status.
- **Deadline.** `task.deadline_at` is written once by `create_task_with_run` (`deadline_seconds` in `1..=MAX_DEADLINE_SECONDS`, 604 800) and bounded by the table CHECK `task_deadline_max` (`deadline_at <= created_at + interval '7 days'`, migration `0029`; no later migration redefines it). Everything that decides liveness reads it from the row on the database clock: `running_task` (`status = 'running' AND deadline_at > now()`), `consume_task_budget`, `task_budget_remaining`, `record_progress`, `set_run_progress_note`, the completion statements and `timeout_overdue` (`deadline_at <= now()`).
- **What derives from a capability task's deadline.** A child agent run is clamped to its parent's `deadline_at` once, at its start (`lock_parent`, `PARENT_STATE_SQL`, in `crates/store/src/task.rs`). A task delegation is minted for `min(15 minutes, deadline_at - now - 50 ms)` (`task_delegation_ttl`) from `running_task`, so a re-mint follows the row. The caches of a deadline in `crates/coordinator/src/task/agent.rs` (the `remaining` of a run's own wait, the `park` deadline) belong to `source = 'agent'` rows. Sweeps for task workspaces, target scopes, warm pods and egress key on the task's end, not on its deadline.
- **Cancel notice vocabulary.** `crates/coordinator/src/task/cap_notice.rs`: `end_reason_and_actor(status, cancel_reason, cancelled_by)` maps a stored row to one `EndReason` (`deadline`, `cancelled`, `capability_removed`, `tasks_undeclared`, `conversation_deleted`, `refused`, `other`) and one `Actor` (`user`, `operator`, `capability`, `system`); `timed_out` maps to `deadline` and `system`; `pair_of(row)` applies it; `is_erased(row)` is true for `cancelled_by` `system:principal_erased` or a `self:` prefix, or `conversation_ref = 'erased:principal'`. The table is pinned by `end_reason_actor_table`.
- **Capability rows are not cascade-cancelled.** Migration `0120` (`task_parent_shape`: a parent link only on `source = 'agent'`) and its trigger cancel only agent child rows when a capability parent ends. A capability task row therefore never stores `parent_ended`.
- **Request `_meta`.** `crates/coordinator/src/capability/mod.rs` `CallContext` carries `turn_id`, `tool_use_id`, `max_response_bytes`, `agent_run_id` and `user_services`; `meta()` builds `params._meta`. The turn loop builds it in `capability_call_context` (`crates/coordinator/src/turn/mod.rs`), which returns `CallContext::default()` for an upstream capability. Hooks and the nested `/mcp` path build their own contexts and never set a flag the turn loop sets.
- **Where a returned task handle is honoured.** In the same function (`dispatch` arm `ToolSource::Capability`), `upstream = target.is_broker()`; for an upstream target `result_meta` is `None`, so no handle is read. For a direct target `crate::task::attach_task` runs only when `ctx.agent_run().is_none()`; inside a run a returned handle is ignored with one warning. `attach_task` can still refuse: no `uses.tasks`, no active service principal, a quota, an anonymous user, the per-principal cap or a target scope. Both targets reach the capability through `call_tool_with_meta` / `call_tool_at`, which share `call_route` and send the same `CallContext`.
- **`TurnContext::agent_run()`** (`turn/mod.rs`) is `Some` for a run of any kind (foreground, background, agent-run API) and `None` for a model turn and a scheduled turn.
- **Nested-call cap.** `GatewayConfig.max_nested_calls_per_task` (`KUBECLAW_GATEWAY_MAX_NESTED_CALLS_PER_TASK`, default 256) is passed as a parameter to the three places that spend or read the per-task count: `admit_target_charge` (`consume_task_budget`, `nested_calls < $2`) and `precheck_target_charge` (`task_budget_remaining`) in `gateway/mod.rs`, and `BackgroundRunRequest.max_nested_calls` set in `gateway/agent_runs_bg.rs`, which `lock_parent` compares with the parent's `nested_calls` and binds in the same statement that spends the unit. Task-mode tokens are minted for a capability task (`gateway/tasks.rs` `delegation_run`) and for job and agent tasks (`turn/delegation.rs`).
- **Manifest precedent.** `uses.task_budget` (`crates/store/src/registry.rs` `Uses`, `TaskBudgetDecl`) is operator-set, capability manifests only, narrowing only, validated in `crates/coordinator/src/admin/validation.rs` `task_budget_errors`, listed in `crates/proto/schemas/manifest-capability.schema.json` and absent from `manifest-tool.schema.json` (whose `uses` has `additionalProperties: false`). `Uses` is `deny_unknown_fields`; a coordinator that does not know a member reads the whole `uses` of that manifest as declaring nothing (`uses_from_db`, logged).
- **Admin task views.** `crates/coordinator/src/admin/task_routes.rs`: `task_object` builds the one object served by `GET /admin/tasks`, `GET /admin/tasks/:id` and `POST /admin/tasks/:id/cancel`; `cancelled_by` is shown as a resolved user reference (`users.actor`); `cancel_reason` and the progress note are not shown. `task_json` removes `description` and `result_preview` for a direct tool-call task (`is_tool_call_task`: `source = 'agent'` and `capability = kubeclaw-tool-call`); the OpenAPI schema `TaskToolCall` is the task schema `without` those keys. The ADMIN-API convention is that a restricted view omits the keys it withholds, never nulls or renames them.
- **Admin run views.** `crates/coordinator/src/admin/agent_routes.rs` `run_summary`/`run_full` build `GET /admin/agent-runs[/:id]` from `run_view::base`, the agent counters and the operator keys; `restrict_tool_call` omits `task`, `result_preview`, `result` and `attachments` for a tool call. The run's own task carries the note in `task.progress_note`/`progress_at`; `RunTaskLink`/`task_links_of` (`crates/store/src/agent_run.rs`) joins `agent_run` to its task and parent for deadline and parent. The owner-facing run view (`gateway/agent_runs_bg.rs` `progress_json`, `{note, at}`) and the delegated views are separate renderers.
- **Admin access table.** Every admin route is declared once with its `Access` (`admin/mod.rs`, `admin/access.rs`); a handler that checks a second grant must be added to the call-site list in `access.rs` and to `SECOND_CHECK_ROUTES` in `crates/coordinator/tests/admin_access_table.rs` (precedent: `GET /admin/users/:username/effective-permissions`, which reads three further grants with `require_admin_grant`).
- **Tree shape.** `lock_parent` requires the parent to be a running `source = 'capability'` row, and `task_parent_shape` allows a parent link only on `source = 'agent'`; the tree is therefore one level deep.
- **Docs and pins.** The cancellation text and the end-reason table of the author guide are in `### Cancellation and timeouts` (section 5g); `### Progress and activity today` of `## Guarding an agent engine` says the note and the tree are not in any admin view, and `e2e/tests/docs_guard_coverage.rs` pins those sentences. The highest migration is `0129`; the highest accepted risk is 586.

## 3. Requirements

| # | Area | Requirement |
|---|---|---|
| TV1 | Defaults | A capability that calls neither new route, a manifest without `uses.nested_calls_per_task`, and a reader that ignores the new admin keys see no change: no `kubeclaw/tasks_allowed` key is sent to a capability whose manifest does not declare `uses.tasks`, the nested-call cap is the deployment value, and no admin key or route is removed or renamed. No migration, no environment variable, no RBAC rule, no network rule, no chart value. |
| TV2 | Read route | `GET /v1/tasks/:external_id` on the workload gateway. It is the same pipeline as `progress_run` without a body: `take_pre_auth`, `authenticate`, `take_route(Pool::Other, ..)`, `check_id` (`400` for a malformed id), `check_kind_and_via`, `admit_caller`. Same auth (the capability's own service token), same route concurrency cap, no new knob. The answer is `200` with `Cache-Control: no-store` and `{external_id, status, deadline_at, ended_at, end_reason, actor}`; `external_id` is as stored, timestamps are RFC 3339, `ended_at`, `end_reason` and `actor` are `null` while the task runs. It never carries `cancelled_by`, `cancel_reason`, the description, the result or the progress note. Another method on the path is `405`. |
| TV3 | Effective status | `status` is computed in the SQL statement that reads the row, on the database clock: a row stored `running` with `deadline_at <= now()` reads `timed_out` with `ended_at = null`, `end_reason = deadline`, `actor = system`, the same instant at which the `409` routes refuse it. A later sweep writes the same status, so a reader never sees the status move back. No coordinator clock is used, so replicas agree. |
| TV4 | End vocabulary | A route-local function maps the stored row to `(end_reason, actor)`: `completed` gives (`completed`, none), `failed` gives (`failed`, none), `timed_out` gives (`deadline`, `system`), a `cancelled` row is delegated unchanged to `cap_notice::end_reason_and_actor` (through `pair_of`'s inputs). The cancel notice mapping and its vocabulary are NOT changed. The `end_reason` of the read is therefore `completed`, `failed`, or one of the seven values of the notice; the read's set is documented as its own table, apart from the notice's (section 4). |
| TV5 | One 404 | An unknown id, another capability's id and an erased row (`is_erased`, equivalently `cancelled_by` `system:principal_erased` or `self:`, or `conversation_ref = 'erased:principal'`) all answer through one function, `not_found` of `gateway/tasks.rs` (made visible to the new module), on both new routes: the same empty body, the same status, the same headers, and the same probe audit and limiter behaviour. Neither route has a second 404 path, and `complete`, `progress` and `delegation` answer an erased row through the same function. |
| TV6 | Extend route | `POST /v1/tasks/:external_id/extend` with `{"deadline_seconds": n}`, the same pipeline as `progress_run` and a 1 KiB body cap. The new deadline is `created_at + n seconds`, computed by the database. The answer is `200 {"deadline_at": <RFC 3339>}` with `Cache-Control: no-store`. The refusal order, so that a state-dependent `400` never reaches the caller of another capability's task: (1) malformed request (not JSON, not an object, a duplicate key, a missing `deadline_seconds`) is `400 invalid_request_error`, a property of the body alone; (2) empty `404` (unknown, foreign, erased: TV5); (3) `409 task_not_running` (not running, or `deadline_at <= now()`, or the task's user is no longer active or no longer holds `invoke` on `capability:<name>`, judged by the policy engine's dry run); (4) `400 invalid_deadline` (`deadline_seconds` not a JSON integer, below 1 or above 604 800; or earlier than the current deadline). |
| TV7 | Guarded update | After the owning-row read that drives the order of TV6, one `UPDATE` does the write: `WHERE id = $1 AND source = 'capability' AND status = 'running' AND deadline_at > now() AND deadline_at <= created_at + $2 * interval '1 second'`, setting `deadline_at = created_at + $2 * interval '1 second'`, `RETURNING` the row. Equal to the current deadline is an idempotent `200` (the same statement writes the same value). When the statement changes nothing, one read decides: a task that is no longer live answers `409 task_not_running`, a live task whose deadline is already later (a concurrent extension) answers `400 invalid_deadline`. A race between the read and the update never answers `200` for a task that ended. The table CHECK `task_deadline_max` backs the seven-day bound. |
| TV8 | Effects | An extension changes only the row's `deadline_at`. Running child runs keep the clamp of their start; a delegation already minted keeps its expiry (at most 15 minutes) and a re-mint follows the new deadline; the nested-call count, the budgets, target scopes, the network policy, task volumes and warm pods are unchanged and are released when the task ends. `timeout_overdue` reads the row, so a task extended past its old deadline is not timed out at the old one. One audit row `task deadline extended by capability <name>` (`allow`, `invoke` on `task:<id>`) is written when the deadline moved, none for an equal request, and at most one per task per minute (an in-memory limiter; the extension itself still applies). There is no request rate limit: the route concurrency cap applies and extend-only within seven days of `created_at` bounds the effect. |
| TV9 | `tasks_allowed` | `CallContext` gains `tasks_allowed: Option<bool>`; `meta()` writes `"kubeclaw/tasks_allowed": true|false` when it is `Some`; the constant `META_TASKS_ALLOWED` is `kubeclaw/tasks_allowed`. `capability_call_context` sets it to `Some(ctx.agent_run().is_none())` exactly when the capability's manifest declares `uses.tasks`, else `None`. So the key is `true` on a model turn and a scheduled turn and `false` in a foreground, background or agent-run API run, and absent for a capability that does not declare `uses.tasks`, for every upstream target, hook call, lifecycle call and nested `/mcp` call. |
| TV10 | Hint, not a promise | `true` means a returned handle MAY start a task; `attach_task` can still refuse (quota, no active service principal, anonymous user, the per-principal cap, a target scope). The documentation says so, and that absence means "not allowed here". No coded `404` is added; the empty-404 rule is unchanged. |
| TV11 | Broker path | The upstream (broker) target of the turn loop sends no flag and honours no returned handle: `capability_call_context` returns the default context for it and `result_meta` is `None` there. This is pinned by a test, so a later change that gave an upstream target a handle path would have to decide the flag at the same time. |
| TV12 | Where listed | `kubeclaw/tasks_allowed` is added to the request `_meta` table of the author guide (section 2 or 5i, where `kubeclaw/agent_run_id` is), to the conformance fixture's call meta (`conformance/capability/src/checks.rs` `meta()` and its test), and to the `capability-echo` reference (its `echo_meta` description and unit test, which already returns the request `_meta` unchanged). |
| TV13 | Manifest member | `uses.nested_calls_per_task`: an integer from 1 to 100 000, capability manifests only, operator-set, narrowing only. `Uses` gains `nested_calls_per_task: Option<u32>` (omitted from the JSONB when absent; `is_empty` ignores it, like `tasks` and `task_budget`); `manifest-capability.schema.json` gains it; `manifest-tool.schema.json` does not, so a tool manifest with it is refused; `uses_name_errors` names a member outside the range; the author guide's manifest reference lists it (a derived doc test requires every schema property there). |
| TV14 | Effective cap | The effective cap of a task is `min(member, KUBECLAW_GATEWAY_MAX_NESTED_CALLS_PER_TASK)` when the task row is `source = 'capability'` and its capability's manifest declares the member; in every other case (a job or agent row, a missing manifest, a manifest that does not parse, no member) it is the deployment value. It is computed once per call by one statement that joins the task row and its capability manifest (one indexed read, documented) and passed to every use: `consume_task_budget` and `task_budget_remaining` in the two gateway functions, and `BackgroundRunRequest.max_nested_calls` in `gateway/agent_runs_bg.rs`, whose value `lock_parent` compares with the parent's count and binds. A background start charges the PARENT capability's cap, which `lock_parent` already requires to be a capability row. |
| TV15 | Cap behaviour | The member is read on every call, not snapshot at task creation: lowering it below a running task's `nested_calls` refuses that task's further calls at once with the existing `429 task_budget_exceeded`, and raising it (never above the deployment value) frees them; a removed manifest falls back to the deployment value. Stated in the guide and INSTALL. A coordinator that predates the member reads the manifest as declaring nothing (logged), so the member is set only after every replica runs this release (INSTALL upgrade note). |
| TV16 | Admin progress | `progress` (text or `null`) and `progress_at` (RFC 3339 or `null`) are added to the admin task object (`GET /admin/tasks`, `GET /admin/tasks/:id`, the cancel answer) and to the admin run objects (`GET /admin/agent-runs[/:id]`, the cancel answer), taken from the run's own task row. They are omitted, with the other withheld keys, for a direct tool-call task and run (TV20). The owner-facing run API (`/v1/agent-runs`, `/v1/tool-calls`), the delegated views and the gateway's run view are unchanged. The note is capability-supplied text of at most 200 characters, already scrubbed on erase; it is shown as text and never interpreted. |
| TV17 | Admin cancel cause | `cancel_reason` (the stored text, or `null`) is added to the admin task object under that key. `cancelled_by` is untouched (still a resolved user reference). It is the cause of an end by `admin:tasks` readers, and is the child cause shown in the tree. |
| TV18 | Tree route | `GET /admin/tasks/:id/tree` (grant `read admin:tasks` in the access table, plus a second `read admin:agent_runs` checked in the handler before any row is read; either missing is `403`). Answer: `{task, children, truncated}`. `task` is the admin task object of `:id` (so it carries the new keys and the tool-call withholding). `children` are the tasks whose `parent_task_id` is `:id` with their agent run, oldest first, at most 256; `truncated` is `true` when more exist. A child is `{task_id, run_id, kind, profile, status, run_status, progress, progress_at, cancel_reason, created_at, ended_at}`: `run_id` and `run_status` are `null` when the row has no run, `status` is the task's, `kind` is `agent_run` or `tool_call`, and `progress` and `progress_at` are omitted for a `tool_call`. An unknown or malformed id is `404` / `400 invalid_id` as the task view. |
| TV19 | Tree root | The tree is one level. A root that is a job task, a child agent run's task or any non-capability row exists and answers `200` with `children: []` and `truncated: false`, not `404`; the children of a capability root that is a direct tool-call task are not special (it has none). Pinned by a test. |
| TV20 | Withholding | Everything the task and run views withhold for a direct tool call is withheld here: the new keys `progress` and `progress_at` join the omitted keys of the `TaskToolCall` schema and of `restrict_tool_call`, and a `tool_call` child of the tree omits them. `cancel_reason` is a system label, not task content, and stays. |
| TV21 | Route lists | `gateway/mod.rs` `router` and its doc comment, the metrics route labels (`/v1/tasks/x` and `/v1/tasks/x/extend` are `tasks`; `gateway/metrics.rs`), the HA forwarding scan (`gateway/forward_step.rs`: neither route is forwarded) and the in-module route tests are updated; the admin route is in `admin/mod.rs`, `admin/access.rs`' second-check list and its test table, and the OpenAPI generator. |
| TV22 | OpenAPI | `docs/openapi.json` is regenerated: the new admin route, the `progress`, `progress_at` and `cancel_reason` properties, the `TaskTree` and `TaskTreeChild` schemas, and the `TaskToolCall` and run schemas without the new keys where TV20 says. |
| TV23 | HA | Every new read uses the database clock and no replica state. The one write (TV7) is one guarded `UPDATE`; two replicas answering two extends at once are decided by the row, and neither can widen the deadline past `created_at + 7 days` or move it earlier. The nested-call lookup is a read. |
| TV24 | Docs | API reference and author guide section 5g (the read, the extend route, the end vocabulary of the read, `tasks_allowed`), the request `_meta` table, the manifest reference (`nested_calls_per_task`) and the corrected "Progress and activity today" text; ADMIN-API (progress, cause, tree); INSTALL (a "following an engine task" paragraph, the cap member and its upgrade note); CHANGELOG; DOC-TESTS; PROJECT-STATE status row, "Current numbers" bullet and risks 587 to 591 (section 8). |
| TV25 | Tests | Unit, integration, source-scan, cluster and docs tests as listed in section 9, each refusal and each branch of TV3, TV4, TV7 and TV14 covered with a control. |
| TV26 | Out of scope | The items of section 10. |

Coverage of the design decisions: the read and its vocabulary (TV2 to TV5); extend (TV6 to TV8); the hint (TV9 to TV12); the cap (TV13 to TV15); the admin views (TV16 to TV20); pinning and docs (TV21 to TV24); tests and scope (TV25, TV26).

## 4. The read: effective state and end vocabulary

`GET /v1/tasks/:external_id` reads one row with one statement and no lock:

```sql
SELECT status, deadline_at, ended_at, cancel_reason, cancelled_by, conversation_ref,
       (status = 'running' AND deadline_at <= now()) AS overdue
FROM task WHERE source = 'capability' AND capability = $1 AND external_key = $2
```

`task::own_view(pool, capability, external_id)` returns it as `OwnTaskView` (`None` for no row). The route-local pure function `state_view(&OwnTaskView) -> Option<TaskState>` returns `None` for an erased row, which the handler turns into the shared `404`.

| Stored status | `overdue` | `status` | `ended_at` | `end_reason` | `actor` |
|---|---|---|---|---|---|
| `running` | false | `running` | null | null | null |
| `running` | true | `timed_out` | null | `deadline` | `system` |
| `timed_out` | | `timed_out` | stored | `deadline` | `system` |
| `completed` | | `completed` | stored | `completed` | null |
| `failed` | | `failed` | stored | `failed` | null |
| `cancelled` | | `cancelled` | stored | from `cap_notice::end_reason_and_actor` | from the same call |

The `cancelled` row uses the notice's mapping unchanged, so its `end_reason` is one of `cancelled`, `capability_removed`, `tasks_undeclared`, `conversation_deleted`, `refused`, `other` and its `actor` one of `user`, `operator`, `system` (never `deadline`, and never `capability`, which nothing stores). The read's whole `end_reason` set is therefore `deadline`, `completed`, `failed`, `cancelled`, `capability_removed`, `tasks_undeclared`, `conversation_deleted`, `refused`, `other`, and its `actor` set is `user`, `operator`, `system` (or `null`). The guide documents this set in its own table beside the notice's, and says a client treats an unknown value as `other`. A test pins that `end_reason_actor_table` and the vocabulary strings of `cap_notice.rs` are unchanged (TV4).

An erased row (TV5) is a row whose principal's data was scrubbed. It answers the empty `404`, exactly as the notice skips it and exactly as another capability's id: a capability learns nothing about a user who was erased.

## 5. Extend

### 5.1 Order of work

1. `take_pre_auth`, `authenticate`, `take_route`, `check_id`, `check_kind_and_via`.
2. Read the body (cap 1 KiB, the slowloris deadline of `read_capped_body_with`) and parse its shape (`parse_extend_body`): JSON object, no duplicate top-level key, `deadline_seconds` present. Shape errors are `400 invalid_request_error` with fixed texts, before any database read, as in `parse_progress`.
3. `admit_caller`.
4. `task::own_view`: no row or erased is `not_found` (TV5); a row that is not live (`status != running`, or `overdue`) is `409 task_not_running`.
5. `check_deadline(created_at, current_deadline, value)` (pure): the value must be a JSON integer in `1..=604800`; the new deadline `created_at + n` must not be earlier than the current deadline. A failure is `400 invalid_deadline` with a fixed text per case (`deadline_seconds must be an integer from 1 to 604800`, `the new deadline cannot be earlier than the current one`).
6. `task::extend_deadline(pool, id, n)`: the guarded `UPDATE` of TV7. `Extended(row)` answers `200`; `NotLive` is `409 task_not_running`; `Earlier` is `400 invalid_deadline`.
7. If `row.deadline_at` moved from the value read in step 4, one audit row (TV8). The answer is `{"deadline_at": row.deadline_at.to_rfc3339()}`.

The new deadline is computed by the database from `created_at` inside the `UPDATE`, so the coordinator's clock never decides it. The pure check of step 5 uses the stored `created_at` only to give the capability the specific refusal; the statement re-checks every bound.

### 5.2 What the statement guards

`status = 'running' AND deadline_at > now()` (a task that ended, or timed out at the instant, is not extended), `source = 'capability'` (an agent row's deadline caches in `task/agent.rs` are never reachable), `deadline_at <= created_at + n` (extend-only, also against a concurrent extension). The seven-day bound is the table CHECK; a value that would break it is refused in step 5 and, if it ever reached the statement, by the database.

### 5.3 Interactions

- A running child run was clamped to the parent's deadline when it started and keeps that clamp, so it can end before its parent's new deadline; a child started after the extension is clamped to the new one.
- A task delegation already in a worker's hands expires as minted (at most 15 minutes); asking for a delegation again returns one that lasts to the new deadline.
- The notice sweep and the timeout sweep read the row: a task extended past its old deadline is not timed out and its notice is not sent. An integration test extends past the old deadline and runs the sweep.
- `kubeclaw/list_tasks` and the admin views show the new `deadline_at` because they read the row.

## 6. `kubeclaw/tasks_allowed`

`capability_call_context` gains the capability's `uses.tasks` as an input and sets `tasks_allowed` as TV9 says. `CallContext::meta()` writes the key last, as a JSON boolean. Because `call_tool_with_meta` and `call_tool_at` both send `call.meta()`, a direct and a broker target use the same wire path; the broker target gets the default context and so no key (TV11).

| Call | Key |
|---|---|
| Model turn, capability declares `uses.tasks` | `true` |
| Scheduled turn, capability declares `uses.tasks` | `true` |
| Foreground, background or agent-run API run, capability declares `uses.tasks` | `false` |
| Capability does not declare `uses.tasks` | absent |
| Upstream (broker) target | absent |
| Hook, lifecycle and listing calls | absent |
| Nested `/mcp` call from a capability | absent |

The documentation states what `true` promises: only that this call is of a kind that can start a task. Starting still needs `uses.tasks`, an active service principal and quota; creation can be refused and the capability learns it from the tool result text and from the empty `404` of a later completion.

## 7. `uses.nested_calls_per_task`

One store function, `task::nested_cap_member(pool, id) -> anyhow::Result<Option<u32>>`, runs

```sql
SELECT m.uses FROM task t JOIN capability_manifest m ON m.name = t.capability
WHERE t.id = $1 AND t.source = 'capability'
```

and decodes `uses` with `registry::uses_from_db`; a missing row, a non-capability task or a manifest without the member is `None`. A pure function `effective_nested_cap(member: Option<u32>, deployment: u32) -> u32` is `member.map_or(deployment, |m| m.min(deployment))`. A new helper of `gateway/mod.rs`, `task_nested_cap(state, task_id)`, composes them and is the only place the deployment value is combined; the three sites call it once per call and pass the result as the existing parameter. A store error is an internal error (`500`), never a silent fallback to a larger value. The cost is one indexed read (the task row by primary key, the manifest by name) per nested call and per background start.

`uses_name_errors` rejects a value outside `1..=100000` with `uses.nested_calls_per_task must be an integer from 1 to 100000`. The schema (`minimum: 1`, `maximum: 100000`, `type: integer`) and the Rust type agree.

## 8. Docs to change

### 8.1 Where

- `docs/capability-author-guide.md`: in 5g, `### Read your task` and `### Extend the deadline` after `### Report progress`, each with an answer table (TV2 to TV8), and the read's end-reason table beside the notice's (section 4); the request `_meta` table (`kubeclaw/tasks_allowed` row, TV12); the manifest reference 5r and section 1 (`nested_calls_per_task`, TV13 to TV15); the "Progress and activity today" text of `## Guarding an agent engine`, rewritten for the admin keys and the tree route, and its sentence about `cancelled_by` and `cancel_reason`; the gateway error table (`400 invalid_deadline`).
- `docs/capability-server-guide.md`: the request `_meta` mention, if it lists the keys (TV12).
- `docs/ADMIN-API.md`: `GET /admin/tasks[/:id]` (`progress`, `progress_at`, `cancel_reason`), `GET /admin/agent-runs[/:id]` (`progress`, `progress_at`), `### GET /admin/tasks/:id/tree` (shape, both grants, the cap of 256, the root rule), and the tool-call withholding list.
- `docs/INSTALL.md`: a "Following an engine task" paragraph (what an operator reads: `progress`, `cancel_reason`, the tree, and that the note is untrusted capability text), the `nested_calls_per_task` row and behaviours, the upgrade note (set the member after every replica is upgraded), the correction of "admin views do not show it".
- `docs/PROJECT-STATE.md`: a status row, a "Current numbers" bullet and accepted risks 587 to 591; `CHANGELOG.md` `[Unreleased]`; `docs/DOC-TESTS.md`; `e2e/gate/no-cluster.txt` (`docs_task_state_visibility`); `e2e/gate/affected.map` (the sources that run `task_state`).

### 8.2 Accepted risks

| # | Risk |
|---|---|
| 587 | `kubeclaw/tasks_allowed: true` is a hint: creation can still be refused, and a capability may start work on it that no task will ever track. The key is absent where the flag is not decided (hooks, nested calls, upstream targets). |
| 588 | A capability can extend its task repeatedly, up to seven days from creation, without a rate limit; the task keeps its running slot of the user's cap and its target scope and volumes for that long. The bound is the existing seven-day CHECK and the user's running-task cap. |
| 589 | The nested-call cap is read from the manifest on every call, so a lowered member refuses a running task's further calls at once, and each call and each start costs one more indexed read. A coordinator that predates the member reads the manifest as declaring nothing until it is upgraded. |
| 590 | The progress note and the tree show capability-written text (at most 200 characters) to operators; clients must render it as text. The note is not scrubbed beyond the existing length and character rule. |
| 591 | The read of a task reports an overdue running task as `timed_out` before the sweep writes it, with `ended_at` null; an admin view of the same row still says `running` until the sweep. |

## 9. Tests

Levels that do not apply: the docs changes are string-presence tests, not running code. The nested-call cap and the extension need a real database; the cluster covers the paths that need a real broker and a real capability pod.

### 9.1 Unit (no database, no cluster)

- `crates/coordinator/src/gateway/task_state.rs`: `state_view_table` (every row of section 4, including `overdue` and each `cancelled` cause mapped through the notice function), `an_erased_row_has_no_view` (`system:principal_erased`, `self:`, `erased:principal`, and not `admin:` or `tool:`), `the_read_vocabulary_is_closed` (every produced `end_reason` and `actor` is in the documented set), `parse_extend_body_table` (not JSON, array, duplicate key, missing member, extra member ignored, the good body as control), `check_deadline_table` (1, 604 800, 0, 604 801, a float, a string, `null`, earlier than the current, equal, later), `the_two_gateway_refusals_have_fixed_codes` (`invalid_deadline` is the prefix of both texts).
- `crates/coordinator/src/capability/mod.rs`: `meta_carries_tasks_allowed_only_when_set` (`None`, `Some(true)`, `Some(false)`; the other keys unchanged), and the constant spelling.
- `crates/coordinator/src/turn/mod.rs`: `tasks_allowed_follows_the_run_and_the_manifest` (no `uses.tasks` gives `None`; a model turn gives `true`; an agent-run context gives `false`; upstream gives the default context).
- `crates/store/src/registry.rs`: `uses_nested_calls_round_trips_and_omits_when_absent`, `nested_calls_range`.
- `crates/coordinator/src/admin/validation.rs`: `uses_nested_calls_validation_text`.
- `crates/coordinator/src/gateway/mod.rs`: `effective_nested_cap_is_the_minimum` (none, lower, equal, higher, zero deployment guarded by the config's own minimum).
- `crates/coordinator/src/task/cap_notice.rs`: unchanged; `end_reason_actor_table`, `the_vocabularies_are_closed` and `the_mapping_ignores_the_id_after_the_prefix` still pass untouched.
- `crates/coordinator/src/gateway/metrics.rs`, `forward_step.rs`: the route-label and route-scan tests gain `/v1/tasks/x` and `/v1/tasks/x/extend`.
- `crates/proto/tests/schemas.rs`: `a_tool_manifest_with_nested_calls_per_task_is_refused` and the bad values (`0`, `100001`, a float, a string, `null`, negative).
- `crates/coordinator/src/admin/task_routes.rs`: `tree_child_json_omits_progress_for_a_tool_call`, `task_object_has_progress_and_cancel_reason_keys`.

### 9.2 Integration (real Postgres)

- Gateway, `crates/coordinator/tests/background_tasks_gateway.rs` (existing, extended) or a new `crates/coordinator/tests/task_state_gateway.rs`:
  - Read: `a_running_task_reads_running_with_its_deadline`; `completed_failed_cancelled_and_timed_out_rows_read_their_end_vocabulary`; `an_overdue_running_task_reads_timed_out_without_ended_at_and_the_sweep_writes_the_same_status`; `the_read_never_carries_the_cancel_cause_or_the_result`; `read_refusals_match_progress` (missing token `401`, a turn token `wrong_kind`, a manifest without `uses.tasks` `not_declared`, a malformed id `400`, a depth-two token, `POST` on the read path `405`, `GET` on the extend path `405`).
  - One 404: `erased_foreign_and_unknown_ids_answer_alike_on_both_routes` over the three ids and both routes: status `404`, empty body, identical headers, and at most one probe audit row per capability per minute across the six requests; control: the capability's own live id answers `200`.
  - Extend: `extend_moves_the_deadline_to_created_at_plus_n_and_answers_it`; `extend_equal_is_a_200_no_op_with_no_audit_row`; `extend_earlier_is_400_invalid_deadline`; `extend_over_seven_days_is_400_and_the_row_is_unchanged`; `extend_bad_values_table`; `extend_on_a_finished_or_overdue_task_is_409_before_any_400` (an earlier value on an ended task is `409`, not `400`); `extend_on_a_foreign_id_with_a_bad_value_is_the_empty_404`; `an_extension_that_races_an_end_answers_409_never_200` (the row is ended between the read and the update through a hook in the store function or two interleaved connections); `a_concurrent_larger_extension_makes_a_smaller_one_400`; `extend_writes_one_audit_row_when_it_moved_the_deadline`; `extend_touches_only_capability_rows` (an agent row and a job row with the same ids are not extended; a source scan in `crates/coordinator/tests/task_extend_source_scan.rs` pins `source = 'capability'` in the statement).
  - Effects: `a_task_extended_past_its_old_deadline_survives_the_timeout_sweep`; `running_children_keep_their_clamp_and_new_children_use_the_new_deadline`; `a_remint_after_an_extension_lasts_to_the_new_deadline`.
- `tasks_allowed`: `crates/coordinator/tests/capability_mcp.rs` or the turn tests: `a_model_turn_call_carries_tasks_allowed_true`, `a_scheduled_turn_call_carries_true`, `an_agent_run_call_carries_false` (foreground, background and API runs), `a_capability_without_uses_tasks_gets_no_key`, `a_hook_call_and_a_nested_mcp_call_carry_no_key`, `an_upstream_target_gets_no_key_and_no_handle_is_read` (TV11), each against the recording fake.
- Nested cap: `crates/coordinator/tests/gateway_pipeline.rs` (existing, extended): `a_manifest_member_lowers_the_task_cap` (member 2, deployment 256: the third call is `429 task_budget_exceeded`), `a_member_above_the_deployment_value_is_ignored`, `a_job_task_uses_the_deployment_value`, `the_precheck_uses_the_same_cap`, `lowering_the_member_refuses_a_running_task_at_once_and_raising_it_frees_it`, `a_missing_manifest_falls_back_to_the_deployment_value`; `crates/coordinator/tests/capability_background_runs.rs`: `a_background_start_spends_against_the_member_cap` (the start that would be the member's `n + 1`th unit is refused `task_budget_exceeded`, nothing spent).
- Store: `crates/store/tests/task.rs`: `own_view_reads_status_and_overdue_on_the_database_clock`, `extend_deadline_outcomes` (extended, not live, earlier), `nested_cap_member_reads_only_capability_rows`.
- Admin: `crates/coordinator/tests/admin_tasks.rs` (existing, extended): `the_admin_task_view_shows_progress_and_cancel_reason` (a running task with a note; a cancelled task: `cancel_reason` text and `cancelled_by` still a user reference), `a_tool_call_task_omits_progress`, `the_task_list_has_the_same_keys_as_the_detail`; `crates/coordinator/tests/admin_agents.rs`: `the_admin_run_view_shows_progress`, `a_tool_call_run_omits_progress`, the owner view and the delegated view have the same keys as before (`run_view_key_sets_are_unchanged`); `crates/coordinator/tests/admin_task_tree.rs` (new): `the_tree_lists_the_task_its_children_and_their_runs`, `a_child_shows_cancel_reason_and_progress`, `a_tool_call_child_omits_progress`, `children_are_capped_at_256_and_truncated_is_true` (257 children; 256 and an exact-256 control), `a_tree_needs_both_grants` (each alone is `403`; the order: a missing second grant is `403` before an unknown id is `404`), `an_unknown_id_is_404_and_a_malformed_one_400`, `a_job_task_a_child_run_and_a_tool_call_task_as_root_have_no_children` (TV19, `200` with `children: []`).
- Access table: `crates/coordinator/tests/admin_access_table.rs`: the tree route is a Grant route and is listed in `SECOND_CHECK_ROUTES`; the call-site list of `crates/coordinator/src/admin/access.rs` names the new handler.
- HA: `two_replicas_extend_the_same_task_at_once` (two pools, two requests, the larger value wins and no `200` reports a value the row does not have).

### 9.3 Source scans

`crates/coordinator/tests/task_extend_source_scan.rs`: the `UPDATE` of `extend_deadline` names `source = 'capability'`, `status = 'running'`, `deadline_at > now()` and no coordinator-side clock (no `Utc::now()` in `gateway/task_state.rs` or in the store function); every non-test caller of `consume_task_budget`, `task_budget_remaining` and `BackgroundRunRequest { .. max_nested_calls` in `crates/coordinator/src/gateway/` takes its cap from `task_nested_cap`, so a future charge site that used the raw deployment value fails; each scan has a positive control.

### 9.4 Cluster e2e (`e2e/tests/task_state.rs`, one file)

The harness is the one of `task_budgets.rs`: the test process holds the `svc:echo` token and calls the gateway through the broker route; a chat turn calls `echo__slow_task`. A `gateway_get_via_broker` helper is added to `e2e/tests/support/mod.rs` beside `gateway_post_via_broker`.

- `a_capability_reads_and_extends_its_own_task`: reads `running` with `deadline_at`, extends to a longer `deadline_seconds`, reads the new deadline, sees the same value in `GET /admin/tasks/:id`, gets `400 invalid_deadline` for an earlier value and an empty `404` for an unknown id.
- `a_cancelled_task_reads_its_end_reason_and_actor`: the user cancels through `kubeclaw/cancel_task`; the read answers `cancelled`, `end_reason: "cancelled"`, `actor: "user"`, and no `cancelled_by` member.
- `the_echo_capability_sees_tasks_allowed`: a model turn calls `echo__echo_meta` and the returned request `_meta` has `"kubeclaw/tasks_allowed": true`.
- `an_operator_sees_progress_and_the_tree`: the worker posts a progress note and starts one background run under the task; `GET /admin/tasks/:id` shows `progress`, and `GET /admin/tasks/:id/tree` (a plain HTTP request with the admin session token) shows the task and the one child with its `run_id`.

It needs the echo fixture's manifest with `{"tasks": true}` through `--capability-uses` and, for the tree test, `uses.agents` and `uses.llm`; it is compile-checked on the host that writes it (`cd e2e && cargo test --test task_state --no-run`) and run by the controller on the e2e cluster only. It needs an `e2e/gate/affected.map` block.

### 9.5 Docs tests (no cluster)

- New `e2e/tests/docs_task_state_visibility.rs` (listed in `e2e/gate/no-cluster.txt`): the guide's `### Read your task` and `### Extend the deadline` headings and their pinned sentences (the effective status, the closed read vocabulary named apart from the notice's, the refusal order `404` then `409` then `400`, equal is idempotent, `tasks_allowed` is a hint); the request `_meta` row; the manifest reference row and range; the corrected "Progress and activity today" text; ADMIN-API (the new keys, the tree route, both grants, the cap of 256, the empty list for a non-capability root); INSTALL (the paragraph, the upgrade note); PROJECT-STATE (the row, the bullet, risks 587 to 591, highest 591, next 592); CHANGELOG; DOC-TESTS; the words the public docs avoid and the local-path and identifier checks over the new text; the read vocabulary compared with `state_view`'s source and the notice vocabulary compared with `cap_notice.rs` (unchanged).
- The derived tests (`docs_derived.rs`, `docs_admin_api.rs`, `docs_openapi.rs` with `regenerate`, `api_conventions.rs`) pass with the new route, schema property and manifest member.

### 9.6 Pins that move

- `e2e/tests/docs_guard_coverage.rs`: `the_section_names_the_progress_and_activity_deferral` and the `cancelled_by` sentence are rewritten to the new text; `assert_eq!(highest_risk(&raw), 586, ..)` becomes `>= 586`.
- `e2e/tests/docs_governance.rs` (range `481..=586` becomes `481..=591`, highest 591), `docs_runtime_safety.rs` (highest 591), `install_render.rs` (the first unused risk becomes 592 and `587-591 in docs_task_state_visibility.rs` joins the list), `docs_task_budgets.rs` (already `>= 581`). Re-check with `grep -n 'highest_risk' e2e/tests/docs_*.rs` before editing.
- `e2e/tests/docs_tool_call_meta.rs`: the guide's meta-key list gains `META_TASKS_ALLOWED`.
- The conformance crate test `c5_meta_and_shape` expects the new key.

## 10. Out of scope and residuals

- A list route for a capability's tasks (`GET /v1/tasks`): a capability keeps its own ids, and the cancel notice is durable for 24 hours. A recorded follow-up.
- Client methods for the two routes in `kubeclaw-capability-sdk` (`TaskDelegation`'s neighbours): documented with `curl`; a follow-up.
- A `kubeclaw-admin task tree` subcommand and the kc-approval-ui tasks page: the route is the contract; the page is a second repository.
- Activity that survives a restart (in memory by design, risk 390).
- Changing the notice vocabulary or adding any value to it; a `parent_ended` value (capability rows are never cascade-cancelled).
- A rate limit or a count limit on extension; moving a deadline earlier; extending a task of another source.
- A per-capability environment variable for the nested cap; raising the cap above the deployment value.

## 11. Rollout

- One release, no migration. Replicas can be upgraded one at a time: a replica without the routes answers `404`/`405` for them; a replica that does not know `uses.nested_calls_per_task` reads such a manifest as declaring nothing, so the operator sets the member only when every replica is upgraded (TV15).
- Implementation order, each step compiling and gated on its own: (1) the read route, the shared `404` and the end vocabulary wrapper; (2) the extend route; (3) `kubeclaw/tasks_allowed` and the upstream-target check; (4) `uses.nested_calls_per_task`; (5) admin progress and `cancel_reason`; (6) the tree route; (7) docs, OpenAPI, route lists and docs tests; (8) the cluster test and the whole-workspace checks.
