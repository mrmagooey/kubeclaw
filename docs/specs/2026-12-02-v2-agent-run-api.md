# v2 external agent-run API (`/v1/agent-runs` on the admin listener)

> **Extended (API programme, cycle E):** progress is no longer only `?wait=` polling: `GET /v1/agent-runs/:id/events` streams the run's statuses on the shared stream protocol, and `GET /v1/agent-runs/:id/approval` shows the key that started a parked run the approval it waits on, arguments included (`docs/specs/2026-12-06-v2-api-consistency.md` O10, `docs/ADMIN-API.md`). A key without the `approvals` flag still cannot decide.

Status: approved r2 (auto-develop; coherent at round 2). Phase 3 scenario 6 ("external run-agent API") of the 2026-11-29 architectural-review
programme (integration branch `programme/arch-review`). Branch `feat/agent-run-api`. Builds on `docs/specs/2026-11-21-v2-subagents.md`,
`docs/specs/2026-11-23-v2-gateway-agent-runs.md` (cited as "GW"), `docs/specs/2026-11-24-v2-agent-run-approvals.md`,
`docs/specs/2026-11-20-v2-structured-approvals.md` (D12), `docs/specs/2026-12-01-v2-usage-budgets.md` and `docs/specs/2026-12-01-v2-data-governance.md`.

## 1. Request

User, verbatim: "Deliver all the architectural fixes using auto-develop, then fix all the docs, then sequentially fix the partial and absent
status scenarios". Scenario "External run-agent API" (`docs/scenario-gaps.md`, partial): a capability can start a run through the gateway
(`POST /v1/agent-runs`, capability author guide 5q); the admin API lists and reads runs (`GET /admin/agent-runs`). Absent: a public API for an
external (non-capability) client to start and follow a run.

Constraints: no outward-facing action; existing patterns (`admit_core`, background runs, the task tick, the access table, `/v1/approvals`);
every operator env var, route, CLI path and metric documented (`docs_admin_api.rs`, `docs_derived.rs`, `docs_env_reference.rs`); YAGNI. The
row becomes `present`, with its limits stated.

## 2. Scope

In: asynchronous background runs started by an authenticated user (session or API key) on the admin listener; list, get (with a bounded
long-poll), cancel and delete of the caller's own API runs; idempotent start; a system channel instance `kubeclaw-api` that carries the
run's anchor rows and lets operators cap the API with the usual levers; the CLI `kubeclaw-admin run ...`.

Out: attachments on a start (needs an upload route), reading a run's transcript (it is deleted when the run ends), a `/events` SSE stream
(sessions already see API runs in `GET /v1/activity/turns` as owner), a synchronous mode, result delivery to a channel, per-run webhooks,
nesting (an API run is not offered `kubeclaw/run_agent`), multi-replica coordination (one replica; risks 292, 321).

## 3. Facts the design rests on (verified in the tree)

- Every run row is anchored: `agent_run.conversation_id` NOT NULL FK `ON DELETE CASCADE`, `channel_instance_id` NOT NULL (no FK), `principal`
  NOT NULL FK (`0072_agent.sql`). `task.conversation_id` is `ON DELETE SET NULL`; task rows are scrubbed, never deleted, and
  `(source, capability, external_key)` is unique forever (`0030`), so an `agent:<run id>` key is never reusable.
- `turn/agent/mod.rs::admit_core(deps, ctx, given_visible, origin: AdmitOrigin, tool_use_id, arguments)` has two origins, `Model { tool }` and
  `Capability { via }`; its order is arguments, `agent:<profile>` authorization (audited), profile mode and model, depth, chain depth,
  attachments, per-turn slot (`consume_agent_slot_and_subscribe`), `agent_run` quota with `Some(&ctx.channel_instance)`, tool listing, then
  `effective_tools` with `approval_reachable = via.is_none() && user_present(ctx)` and `nest`. `run_id` is `Uuid::new_v4()` there. `via` is
  overloaded: audit label, "capability started" and "not model-started".
- `dispatch_background` (same file) is: `task_create` quota, `task::create_task` (`source "agent"`, `id` = run id, `external_id` =
  `agent_external_id(run id)`, per-principal cap `MAX_RUNNING_TASKS_PER_PRINCIPAL` = 20 over ALL task sources, then `global_cap` =
  `KUBECLAW_AGENT_MAX_BACKGROUND`), the pending `agent_run` insert under a `StartGuard` that cancels the task on failure, `audit_task`,
  `report_task_started`, `background.wake_agents()`. A `refuse` reason or the 20-cap inserts the task BORN CANCELLED (the id is burned);
  `CapacityReached` writes nothing. `CreateOutcome::{Created, Existing (same principal, instance, ref), InUse, Refused, CapacityReached}`.
- `task/agent.rs::background_context(row, nest)` builds the run's own context (`TurnKind::AgentRun { user_present: false, .. }`, fresh turn
  id); `execute` computes `nest` from `row.started_via.is_none()`, passes `row.approval_reachable` to the park logic, and `park` stores a
  channel notice (`approval_notice::ParkNotice`) when `KUBECLAW_PARKED_APPROVAL_NOTICES`; `enqueue_buffered` writes hook notices.
- The run's result: `complete_in_tx` writes `task.result_content` (content blocks: a framed text block, `resource_link` blocks, forwarded
  files) and `agent_run.result_preview` (<= 2000 characters, guarded). The report text is cut at `run::MAX_RESULT_CHARS` = 16000 and the
  first line is the header `[subagent run <id> (profile <p>) finished: ...]` (`result_block_with`, `guarded_preview_text` drops it).
  Cancelled or timed-out rows end through `end_stopped` with the fixed `stopped_preview`. A completed API run has no parent turn that consumes its result, so the delivery worker's `api_run` branch writes `result_preview` from the task's stored (already filtered) report, header line dropped, unless the run already has a preview.
- `task/delivery.rs::attempt` order: principal active (`end_refused(.., "principal_disabled")`, one deny audit row), give-up cap
  (`mark_undeliverable("deferred_too_long")`), conversation and channel exist, `outbound.has_session`, quota peek, slot, authorization,
  lease, run. A task joins a group only through the model tool `kubeclaw/join_tasks` (`task_group::join_group` requires the caller's
  principal, instance, ref and conversation), and no turn ever runs in an API conversation: no group can hold an API task.
  `DeliveryOutcome` is only logged (`task/mod.rs`: INFO `task delivery`); there is no delivery metric.
  `retention::prune_task_results_batch` clears `result_content` of `undeliverable` and `refused` tasks older than
  `KUBECLAW_RETENTION_TASK_RESULT_DAYS` (default keep).
- Admin listener: `route_table()` is generated from `AdminRoutes` (`admin/access.rs`); `Access::Authenticated { handler_enforced }` routes
  authorize in the handler; `/v1/approvals*` accept a session or an API key created with `approvals: true` (D12: any other key gets
  `403 approvals_key_required`) and refuse the anonymous principal. An `approvals: true` key is NOT restricted to approvals: the middleware
  (`access::enforce`) only authenticates, so every key reaches every route its user's grants allow. `DEFAULT_REQUEST_TIMEOUT` is 30 s.
- Policy (`crates/policy/src/sql.rs`): a request with `channel: Some(c)` is allowed when the user's grants AND the channel's ceiling (the union
  of roles bound with `subject_kind = 'channel_instance'`) allow it; for `verification` `none` the ceiling is additionally capped by the role
  `channel_instance.ceiling_role` or, absent, `unverified-ceiling` (empty by default). `channel: None` (admin routes) has no ceiling.
- Channel anchors: `channel_manifest.credential_mode` is `brokered|local`, `image` and `features` nullable (`0040`);
  `put_channel_instance` mints a credential on create and refuses a type change (`TypeChanged` -> 409); `claim_or_load` creates a
  conversation with `owner_principal`; `record_kind(conv, 1)` marks it DIRECT; user erase erases `owner_principal` conversations; usage
  records and budgets key on the run's `channel_instance` (`usage_context`); quotas evaluate the principal bucket and the channel bucket.
- `docs_admin_api.rs` keeps `POST /v1/agent-runs` in `OTHER_LISTENER_ROUTES` (the gateway route) and refuses a heading that is both listed
  there and in the access table, and duplicate headings; `every_409_code_is_in_the_conflict_table_and_back` derives the 409 codes from
  `AdminError::conflict("code", ..)` call sites; `admin_access_table.rs` pins `HANDLER_ENFORCED` and answers 401 to every non-public route
  without credentials.
- Highest migration `0095`; highest accepted risk 433 (next 434). `agent_run_started_by_check` (from `0075`) allows `model` and
  `capability`; `agent_run_started_via_consistent` is `(started_by = 'capability') = (started_via IS NOT NULL)`.

## 4. Decision table (effective set)

The ids are those of the approved log; round-2 rows replace round-1 rows of the same number (marked '). R20-R27 settle the round-2 review
items and the gaps found while verifying section 3.

| # | Decision |
|---|---|
| R1 | Background (asynchronous) runs only. A start returns the run id at once; the client polls, optionally with a bounded long-poll. |
| R2' | Anchor: the system instance `kubeclaw-api` (channel type `api`, no adapter) and ONE conversation per run (`conversation_ref` `run:<run id>`, `owner_principal` = caller, DIRECT). All NOT NULL, cascade, retention, erase and usage paths stay unchanged. |
| R3' | Startup ensure with `KUBECLAW_AGENT_RUN_API=true`: INSERT-IF-ABSENT of channel type `api` and instance `kubeclaw-api` (`ON CONFLICT DO NOTHING`, never an overwrite). Reservation rules in section 6. |
| R4' | Ceiling: effective permissions = user grants INTERSECT (channel ceiling from `role_binding` rows with `subject_kind = 'channel_instance'` for `kubeclaw-api`) INTERSECT (the cap role: the instance's `ceiling_role`, default `unverified-ceiling`). Fail-closed by default; both operator steps are documented and done by INSTALL and the e2e. |
| R5' | Auth: sessions and API keys of any kind (an `approvals: true` key is a full key, see section 3); anonymous refused (401). There is no approvals-only key, so there is no `approvals_key_only` refusal. |
| R6' | Routes: `POST /v1/agent-runs`, `GET /v1/agent-runs`, `GET /v1/agent-runs/:id?wait=<0..25>`, `POST /v1/agent-runs/:id/cancel`, `DELETE /v1/agent-runs/:id`. No `/events` route. |
| R7 | Same path as the gateway route, different listener (gateway: capability delegation token, synchronous; admin listener: user credential, asynchronous). Documented in ADMIN-API, INSTALL and guide 5q. |
| R8' | No channel delivery: the delivery worker ends an API task `undeliverable` with reason `api_run` (section 10.4). The result stays readable until task-result retention clears it (then the 2000-character preview), agent-run retention, or an erase (then 404). |
| R9' | Request field `approvals` (default false): false -> `approval_reachable = false` (gated tools are absent from the run); true -> gated tools park and the owner decides on `/v1/approvals` with a session or an `approvals: true` key. Channel and hook notices are skipped for `kubeclaw-api`. |
| R10, R11 | Attachments and transcript reads are out. |
| R12' | Every read, cancel and delete filters `channel_instance_id = 'kubeclaw-api'` AND `principal` = caller. `DELETE` (terminal runs only) erases the run's conversation (and so the run) with `EraseBy::Api(principal)`, audited `via` `api`. |
| R13 | CLI `kubeclaw-admin run start|list|get|wait|cancel|delete` (no `events`), usable by non-admin users with their own token or key. |
| R14 | Authorizations audited with `via` `api`; metric `kubeclaw_agent_api_runs_total{outcome}`. |
| R15 | Tests at three levels (section 14). |
| R16, R19 | Docs (section 13), including the statement that the two `POST /v1/agent-runs` routes are different listeners. |
| R17' | Idempotency: run id = UUIDv5(fixed namespace, principal, `Idempotency-Key`, profile); the existing run is looked up BEFORE any quota or conversation; a repeat returns 200 with it; a race maps to the existing run. |
| R18 | `agent_run` and `task_create` quotas and usage budgets apply with channel `kubeclaw-api`; none seeded = unlimited apart from the caps. |
| R20 | The synthetic admission context uses `TurnKind::Scheduled` (no new variant): only admission and dispatch use it; the run executes through `background_context` (`TurnKind::AgentRun`). `admit_core` gains `AdmitOrigin::Api { approvals, run_id }`: Background mode, no `tool:kubeclaw/run_agent` check, `approval_reachable = approvals`, chain depth 0, per-turn slot skipped, audit `via` `api`, `StartedBy::Api`. |
| R21 | The delivery worker's `api_run` branch (10.4) and the reservation of the type and instance (section 6) are part of the design, not an option. Credential rotation and channel-token minting for the reserved instance are refused too. |
| R22 | An API-specific per-principal cap on non-terminal API runs, `KUBECLAW_AGENT_RUN_API_MAX_PER_PRINCIPAL` (default 5), on top of the shared 20 running tasks per user and `KUBECLAW_AGENT_MAX_BACKGROUND` (both shared with model-started runs). |
| R23 | A disabled API answers `404 agent_run_api_disabled` AFTER authentication (so `admin_access_table.rs` keeps its 401 rule), from every route. |
| R24 | API runs do not nest: `nest` is true only for `started_by = 'model'` (today `started_via.is_none()`, which API rows would satisfy). |
| R25 | Reads, cancel and delete need only authentication and ownership, no grant (a user whose grant was removed can still cancel and delete). Only a start needs `invoke api:agent_runs` and `invoke agent:<profile>`. |
| R26 | The start never writes a born-cancelled task: quota and cap refusals are decided BEFORE `create_task`, so a refusal does not burn the idempotency key. A race that still gets `Refused` burns it (409 `idempotency_key_used` on a retry; use a new key). |
| R27 | Migration `0096`: `agent_run_started_by_check` allows `api`; `StartedBy::Api` (`"api"`), `started_via` NULL. |

## 5. Configuration (coordinator, read once at startup, documented in INSTALL's variable table)

- `KUBECLAW_AGENT_RUN_API` (`true|false`, exact lowercase, default `false`; anything else aborts startup; `parse_true_false`): enables the
  routes' behaviour and the startup ensure. `CoordinatorConfig.agent_run_api`.
- `KUBECLAW_AGENT_RUN_API_MAX_PER_PRINCIPAL` (default 5, `1..=20`, digits only; anything else aborts startup): non-terminal
  (`pending`, `running`, `waiting`) API runs per user. Carried in `AgentRunLimits.api_max_per_principal` beside `max_background`.
- Both are added to the known-variable list in `config.rs` and to `Debug`. Disabled: the routes stay in the table and answer 404 (R23);
  existing rows and the instance stay untouched.

## 6. The system channel

**Type manifest** (`channel_manifest`): `{"type": "api", "credential_mode": "local", "verification": "none", "allowed_entries": []}`; `image`
and `features` NULL, `verification_config` NULL. **Instance**: `id` `kubeclaw-api`, `type` `api`, `config` `{}`, `ceiling_role` NULL,
`system_prompt` NULL, default `group_policy` and `output`, `conversation_retention_days` NULL, `credential_ref` the hash of a random
credential that is never shown or stored (no adapter can attach).

**Ensure**: `registry::ensure_api_channel(pool) -> anyhow::Result<EnsureOutcome { manifest_created, instance_created }>`, one transaction
under the advisory locks `channel:api` then `channel_instance:kubeclaw-api` (the keys `put_channel` and `put_channel_instance` take):
`INSERT INTO channel_manifest (...) ON CONFLICT (type) DO NOTHING`, `INSERT INTO channel_instance (...) ON CONFLICT (id) DO NOTHING`, then a
read: an existing `kubeclaw-api` of another type aborts startup with an error naming it; an existing manifest `api` with `verification`
other than `none`, or another instance of type `api`, is left alone and logged at WARN (operator-created before the reservation). It runs
once at startup after migrations and before any listener, only when `KUBECLAW_AGENT_RUN_API=true`; an error aborts startup (fail closed).
Operator edits made through `PUT /admin/channel-instances/kubeclaw-api` (`ceiling_role`, `conversation_retention_days`; `output`,
`system_prompt` and `config` are stored but have no effect on background runs, which use the profile's prompt) persist across restarts.
A PUT replaces the whole instance, so read it first and send `"type": "api"` again.

**Reservation** (always, whether or not the API is enabled; `AdminError::conflict("reserved_channel", ..)`, 409, added to the 409 table):
`PUT` and `DELETE /admin/registry/channels/api`; `PUT /admin/channel-instances/:id` unless it edits the EXISTING instance `kubeclaw-api` with
`"type": "api"` (so creating any other instance of type `api`, creating `kubeclaw-api` when it is absent, and creating `kubeclaw-api`
with another type are refused; a type change of the existing one is already the generic 409); `POST /admin/channel-instances/kubeclaw-api/credential`
and `POST /admin/channel-tokens` for `channel_type` `api` or `workload` `kubeclaw-api` (no credential can ever attach an adapter to it).
`DELETE /admin/channel-instances/kubeclaw-api` is allowed: it cascades the instance's conversations and with them the API runs
(`cancel_tasks_of_conversation` cancels running tasks); until the next coordinator start the instance is absent and a start answers
`503 agent_run_api_unavailable`. There is no re-create mid-process. Bindings need the instance to exist, so enabling the API and starting the
coordinator comes before the operator steps of 8.1.

## 7. Data model (migration `0096_agent_run_api.sql`)

```sql
ALTER TABLE agent_run DROP CONSTRAINT agent_run_started_by_check;
ALTER TABLE agent_run ADD CONSTRAINT agent_run_started_by_check CHECK (started_by IN ('model', 'capability', 'api')) NOT VALID;
ALTER TABLE agent_run VALIDATE CONSTRAINT agent_run_started_by_check;
```

NOT VALID then VALIDATE as `0075` did (`VALIDATE` takes only a SHARE UPDATE EXCLUSIVE lock; the DROP/ADD is brief). `agent_run_started_via_check`
and `_consistent` need no change (`api` with `started_via` NULL satisfies `(started_by = 'capability') = (started_via IS NOT NULL)`). No new
table, column or index: lists use `agent_run_principal_created_idx (principal, created_at DESC, id DESC)` plus the instance filter. Rows
older than the migration read exactly as before. Store additions (`crates/store`), all SQL in the store crate:

- `agent_run::StartedBy::Api` and `RunRow.started_by` doc; `agent_run::ApiRunState { Free, Existing(RunRow), Burned }` from
  `api_run_state(pool, id, principal)` (the row for `id` with `channel_instance_id = 'kubeclaw-api'` and that principal; else a task with
  `source = 'agent'`, `external_key = agent:<id>` means `Burned`); `get_api_run(pool, id, principal)` (the row plus the task's `deadline_at`);
  `list_api_runs(pool, principal, status, profile, after, limit)` (keyset as `list_page`); `count_active_api_runs(pool, principal)`;
  `task::api_result_text(pool, id) -> Option<String>`: only the `text` blocks of `result_content`, joined by newline, cut to 16400 characters (the 16000-character report plus its header line) in
  SQL, each block cut inside the lateral before the aggregate (the stored blob may hold 10 MiB of forwarded files and is never loaded); `task::agent_headroom(pool, principal, global_cap) -> Headroom
  { Ok, PrincipalCap, GlobalCap }` (read-only, the same counts `create_task` takes).
- `conversation::create_api_conversation(pool, instance, ref, principal) -> ApiConversation { Created(id), Existing(id), PrincipalInactive }`
  (`INSERT ... ON CONFLICT DO NOTHING RETURNING id` with `owner_principal`, active principal checked as `claim_or_load` does, then DIRECT);
  `conversation::delete_orphan(pool, id)` (plain DELETE of a conversation with no `agent_run`, no audit); `EraseBy::Api(uuid)` (audit
  `principal` = the user, `via` `'api'`, text `api`), usable through `erase_by_id_as`.
- `registry::{API_CHANNEL_TYPE = "api", API_CHANNEL_INSTANCE = "kubeclaw-api", ensure_api_channel}`.

## 8. Admission and dispatch

### 8.1 Operator setup (fail-closed by default)

A start authorizes under the channel `kubeclaw-api`, so BOTH operator steps are needed: (1) bind a role to the channel instance carrying
`invoke api:agent_runs`, the `invoke agent:<profile>`s and the profiles' tools (`kubeclaw-admin binding create --role api-runner
--subject-kind channel_instance --subject kubeclaw-api`), and (2) set `kubeclaw-api`'s `ceiling_role` to a role with the same permissions
(the unverified cap would otherwise remove everything; `PUT /admin/channel-instances/kubeclaw-api`). Users additionally hold `invoke
api:agent_runs` and `invoke agent:<profile>` (and the tools). Without step 1 or 2 every start is `403 api_not_permitted`; the audit row says
which cap denied. INSTALL and the e2e fixture perform both steps.

### 8.2 Order of checks (`turn/agent/api.rs::start_api`, after the route's own checks)

Route (`admin/agent_run_api.rs`), in order: authentication (401; the anonymous principal 401); the gate (404 `agent_run_api_disabled`, `the
agent runs API is disabled`); the `Idempotency-Key` header (400 `invalid_idempotency_key`, field `Idempotency-Key`: 1 to 128 visible ASCII
characters); the body (400 `invalid_request`, text of `parse_args` plus `field`); a live starter and an existing instance (503
`agent_run_api_unavailable`, `the agent runs API is not available`). Then the starter, with the synthetic context `TurnContext { conversation:
nil placeholder (admission never reads it), principal, channel_instance: "kubeclaw-api", conversation_ref: "run:<id>", turn_id: fresh, origin:
not_direct, kind: Scheduled, started_via: None }`:

The whole start runs in a detached task (a client that disconnects cannot stop it between `create_task` and the run insert); the route's future only awaits it.

1. Run id: UUIDv5(`API_RUN_NAMESPACE`, `<principal>\0<key>\0<profile>`) with a key, else v4.
2. Authorize `invoke api:agent_runs` (channel `kubeclaw-api`, `via` `api`, audited) -> 403 `api_not_permitted`, `this account may not start agent runs through the API`.
2a. **Start lock.** A permit of a process-wide gate (a quarter of the pool, at least 1) and a Postgres session advisory lock on the key `agent-run-api-start:<principal>`, taken with `pg_try_advisory_lock` on a dedicated pooled connection (a short retry loop of 10 s in all; the waiter gives its connection back between tries) and held from step 3 through the `agent_run` insert (step 12), always released (a connection dropped with the lock is closed, which releases it). Not obtained in time -> 409 `request_in_progress`. Under it the API cap (step 5) is exact and no other API start of the same user interleaves.
3. Idempotency: `api_run_state`: `Existing` -> 200 with that run (nothing else is touched); `Burned` -> 409 `idempotency_key_used`, `this Idempotency-Key was used for a run that no longer exists; use a new key`. A `Burned` key whose task still runs with no run row is a start whose process died (the lock rules out a start in flight): that task is cancelled as the API (`cancelled_by` `api:<principal>`) before the 409.
4. `admit_core(.., AdmitOrigin::Api { approvals, run_id })`: profile name valid; authorize `invoke agent:<profile>` (audited, `via` `api`); profile exists; `modes` allows background; model allowed. Every failure is 403 `agent_not_available`, `agent profile not available` (unknown, forbidden and wrong mode are indistinguishable, as on the model path).
5. API cap: `count_active_api_runs >= api_max_per_principal` -> 429 `too_many_runs`, `too many agent runs are in progress; wait for one to finish`.
5a. `agent_headroom` (read-only; moved ahead of every quota charge so a refusal that can be seen without writing spends no token): `PrincipalCap` or `GlobalCap` -> 429 `capacity_reached`, `too many subagents are running; try later` (the 20-per-user cap says `too many running background tasks (limit 20)`).
6. `agent_run` quota (principal and channel buckets): exceeded -> 429 `quota_exceeded`, `quota exceeded for agent_run; retry after <n>s` (the token stays spent, as on the model path).
7. Tool listing for the context and `effective_tools(visible, .., EffectiveRules { approval_reachable: approvals, nest: false })`; deadline = request `deadline_seconds` else the profile default, clamped to `30..=KUBECLAW_AGENT_MAX_DEADLINE_SECONDS`.
8. `task_create` quota: exceeded -> 429 `quota_exceeded` (no task row is written, R26).
9. (The headroom read is step 5a, before the quotas.)
10. `create_api_conversation` (`Created` or `Existing`; `PrincipalInactive` -> 403 `agent_not_available`).
11. `create_task` (`source agent`, `id` = run id, `external_id` `agent:<id>`, `capability` = profile, `conversation_ref` `run:<id>`, `origin_turn_id` `api:<id>`, `origin_tool` `kubeclaw/start_agent`, no `refuse`): `Created` continues; `Existing` -> read the run (3 reads, 100 ms apart): found -> 200 with it, else 409 `request_in_progress`, `a request with this Idempotency-Key is still starting; retry`; `InUse` -> 409 `idempotency_key_used`; `Refused` (the running cap was taken by another task source after the headroom read; the task row is born cancelled) -> 429 `capacity_reached` naming the limit, and, when a key was sent, that the key is used up so a retry needs a new `Idempotency-Key` (`kubeclaw_agent_api_runs_total` `capped`); `CapacityReached` -> 429 `capacity_reached`.
12. Insert the `pending` `agent_run` (`started_by` `api`, `started_via` NULL, `approval_reachable = approvals`, `run_depth` 0, `parent_turn_id` `api:<id>`, `parent_tool_use_id` `""`, `chain_depth` 0, `task_text`, profile snapshot, effective tools) under the `StartGuard`.
13. `audit_task(.., "allow", "task created")`, `wake_agents()`; metric; 202 with the run view of a fresh run (`pending`, no result, no pending approval: built without a fallible read; a replay's view reads the result and a failed read is a 500). The lock is released.

**Cleanup**: a failure after step 10 cancels the task (`StartGuard`) and, only when this request created the conversation (`Created`), deletes it
with `delete_orphan` (which also leaves a conversation a running task is anchored to); an `Existing` conversation belongs to the winner of a race and is never deleted by the loser. The activity tap `report_task_started` is
skipped (the origin turn `api:<id>` has no entry); the run still opens its own activity entry (`open_run_entry`), visible to its owner in
`/v1/activity`.

## 9. Routes (admin listener, `AGENT_RUNS: Access::Authenticated { handler_enforced: Some("session or API key; own API runs only; a start needs invoke api:agent_runs") }`)

Responses carry `Cache-Control: no-store`. The run view `V` (all timestamps RFC 3339 UTC):
`{id, profile, status, created_at, started_at, ended_at, deadline_at, iterations, tool_calls, model_calls, input_tokens, output_tokens,
approvals, approval_reachable, pending_approval_id, task, is_error, result, result_source}`.

- `status` is a run status (`pending`, `running`, `waiting` non-terminal; `completed`, `max_iterations`, `context_exhausted`, `timed_out`,
  `cancelled`, `failed` terminal). `waiting` = parked on an approval, `pending_approval_id` names it (id only, never the arguments).
- `is_error` is `null` until terminal, then true for `timed_out`, `cancelled`, `failed`. `result` is `null` until terminal; then the report
  text (the `text` blocks of the task's `result_content` joined by newline, the framing header line removed, at most 16000 characters,
  already filtered by the tool output rules) with `result_source` `"task"`, or, when the task content is gone (cleared by task-result
  retention, scrubbed) or was never written (cancelled or timed out before completion, a failure), `result_preview` (at most 2000
  characters) with `result_source` `"preview"`, or `null`/`null` when empty. Files and `resource_link` blocks are not returned.

### 9.1 `POST /v1/agent-runs`

Headers: `Idempotency-Key` optional. Body, a strict JSON object (unknown keys 400 `invalid_request`, `attachments` with the text
`attachments are not supported by this API`): `profile` (string, profile-name syntax), `task` (string, 1 to 16000 characters),
`deadline_seconds` (optional integer `30..=86400`), `approvals` (optional boolean, default false). Success: `202` with `V` (status
`pending`, `result` null) and `Location: /v1/agent-runs/<id>`; a replay `200` with the CURRENT view of the existing run (the repeated body
is not compared: the same key and profile with another task returns the first run). Without the header a start is not idempotent.
Errors in order: 401, 404 `agent_run_api_disabled`, 400 `invalid_idempotency_key`, 400 `invalid_request`, 503 `agent_run_api_unavailable`,
403 `api_not_permitted`, 409 `idempotency_key_used`, 403 `agent_not_available`, 429 `too_many_runs`, 429 `quota_exceeded`, 429
`capacity_reached`, 409 `request_in_progress`, 500.

### 9.2 `GET /v1/agent-runs[?status=&profile=&limit=&cursor=]`

The caller's API runs, newest first, in the standard `{items, next_cursor}` page; unknown parameters are `400 invalid_query`, a bad `status`
`400 invalid_status`. An item is `V` without `task`, `result`, `result_source`, `pending_approval_id` and `approvals`.

### 9.3 `GET /v1/agent-runs/:id[?wait=<0..25>]`

`id` not a UUID: `400 invalid_id`. Unknown, another user's, a chat-started run and a run of another channel are one `404 not_found`
(`no agent run <id>`). `wait` is an integer `0..=25` (else `400 invalid_query`, field `wait`; `0` and absent are the same). A terminal run
answers at once. Otherwise the handler polls the row once per second until it is terminal or `wait` seconds passed and answers `V` as it then
is (a still non-terminal run is a normal 200, the client calls again). A long-poll holds one permit: at most 4 per user and 64 per process
(`AgentRunWaiters`, the `ApprovalStreams` shape with an RAII permit), otherwise `429 too_many_waiters`. The permit is taken after the
terminal check, so a read of a finished run never needs one. The whole request stays under the 30 s request timeout (25 s plus one poll).

### 9.4 `POST /v1/agent-runs/:id/cancel`

Empty body. Cancel is the task's cancel: `task::cancel_task_as(pool, id, principal, "api")` (`cancelled_by` `api:<user>`), one audit row
`task:<id>` (`allow`, `task cancelled via api`, `via` `agent:<profile>`) and the activity `task.settled` tap. The run row is ended by its
watcher or the agent pass within seconds (`pending` and `waiting` runs by `finish_pending_of_ended_tasks_detailed`, which also cancels the
parked approval). Response: `202` with `V` when this call cancelled the task (the status may still read `running` or `waiting`; poll or
`wait`), `200` with `V` when the task had already ended (idempotent); 404 as above.

### 9.5 `DELETE /v1/agent-runs/:id`

Terminal runs only: a non-terminal run is `409 run_not_terminal`, `cancel the run first`. Then, as the admin conversation delete does:
`conversation_slot`, `acquire_slot(Canceller::Principal)` (`409 conversation_busy` on timeout), `erase_by_id_as(id, EraseBy::Api(principal))`
(the conversation, its tasks scrubbed in place, the run by cascade), the post-commit announcements and PVC and pod deletes, `204`. One
`authz_audit` row `conversation:<uuid>` with `via` `api` (written by the store). The Idempotency-Key of the run is burned (409 on reuse).

## 10. Run lifecycle

1. **Execution** is the existing background path: the agent pass claims the pending row; `execute` rebuilds the context with
   `background_context` (R20: no `TurnKind` is added), re-lists the tools for THIS context (so a grant or ceiling removed since the start only
   narrows the run) and narrows them to the stored names; lease, fencing, transcript, resume after a restart (`KUBECLAW_AGENT_RUN_MAX_RESUMES`),
   deadline, `watch` (a cancelled task or a disabled user stops the run) are unchanged. `nest` is `row.started_by == "model"` (R24).
2. **Result**: `complete_run` writes `agent_run` and the task result in one transaction; `store_result` applies the tool output rules (rules
   that select `kubeclaw/start_agent` apply to API runs).
3. **Approvals** (R9'): `approvals: false` stores `approval_reachable = false`; a gated tool or a guard `ask` is refused as for any run with
   no user. `approvals: true`: the run parks (`waiting`), the owner sees the request in `/v1/approvals` and its SSE stream and decides with
   a session or an `approvals: true` key (D12); an undecided request expires after `KUBECLAW_AGENT_RUN_APPROVAL_SECONDS`. `park` stores no
   channel notice and `enqueue_buffered` writes no hook notice when the instance is `kubeclaw-api` (no adapter could show them).
4. **Delivery** (`task/delivery.rs::attempt`): after the principal-active check and BEFORE the give-up and conversation checks, `if
   row.channel_instance == API_CHANNEL_INSTANCE`: `task::mark_undeliverable(pool, id, "api_run")` directly, no deny audit row, no notice, and
   return the new `DeliveryOutcome::ApiRun`, which `task/mod.rs` does not log (no delivery metric exists to skip). A disabled owner is still
   `refused` first with its one `principal_disabled` deny row (accepted). Group delivery cannot batch API tasks (section 3).
5. **Usage, budgets, quotas**: the run's model calls record with `channel_instance = kubeclaw-api`, so channel budgets
   (`kubeclaw-admin usage budget set --channel-instance kubeclaw-api`), user and group budgets and `agent_run`, `task_create` and
   `tool_invocation` channel buckets (`kubeclaw-admin quota set --channel-instance kubeclaw-api`) cap the API. A budget refusal ends the run as
   it ends any run. Operators SHOULD seed a channel `agent_run` bucket and a budget before enabling the API.
6. **Retention**: one conversation, task and run row per run, plus audit rows, until removed. Advice: set `conversation_retention_days` on
   `kubeclaw-api` (the conversation has no messages, so it ages from `created_at`; non-terminal runs are skipped as open work),
   `KUBECLAW_RETENTION_AGENT_RUN_DAYS` and `KUBECLAW_RETENTION_TASK_RESULT_DAYS`. A user erase erases the user's API conversations
   (`owner_principal`).

## 11. CLI

`kubeclaw-admin run start --profile P (--task TEXT | --task-file PATH|-) [--deadline-seconds N] [--approvals] [--idempotency-key K] [--wait N]`,
`run list [--status S] [--profile P] [--limit N] [--cursor C]`, `run get ID [--wait N]`, `run wait ID [--timeout SECONDS]` (loops
`wait=25` until terminal; exit 0 for `completed`, 1 for any other terminal status or the timeout), `run cancel ID`, `run delete ID`. Each prints
the JSON view. Credentials as everywhere (`--token`/`KUBECLAW_ADMIN_TOKEN` session or `--api-key`/`KUBECLAW_ADMIN_API_KEY`); no admin grant is
needed, so an ordinary user runs it with their own token. The existing `agent-run` command (`/admin/agent-runs`, `admin:agent_runs`) is
unchanged. A new `v1_url` helper builds `/v1/...` URLs beside `admin_url`.

## 12. Audit rows and metrics

Audit (`authz_audit`, `via` `api` unless noted): `invoke api:agent_runs` allow or deny; `invoke agent:<profile>` allow or deny; one row per
tool authorized while listing (the tool-listing rows are written like any listing, with the listing's own `via`, not `api`); `invoke task:<id>` `task created` (`via` `agent:<profile>`, as a model start); cancel
(9.4); the conversation erase (9.5, principal = the user). Refusals before an authorization (400, 404, 429) write no row (as quota refusals
elsewhere). The run's own calls keep their usual rows with `agent_run_id`.

Metric `kubeclaw_agent_api_runs_total{outcome}`, one count per start attempt that passed authentication and the gate, series at 0:
`started`, `replayed`, `invalid` (400), `denied` (403), `capped` (429 `too_many_runs` or `capacity_reached`),
`quota`, `conflict` (409), `unavailable` (503), `error` (500). Run ends are counted by the existing `kubeclaw_agent_runs_total{profile,mode,status}`
(`mode` `background`). Logs carry ids and outcomes, never task text or results.

## 13. Docs to update (T3 rows required by tests, T4 prose)

- `docs/ADMIN-API.md`: a `## Agent runs API` group (intro: auth, ceiling, `V`, errors) with the five route headings; the single heading
  `### POST /v1/agent-runs` now documents the admin-listener route first and keeps the gateway paragraph as a `#### The workload gateway
  route` subsection (the heading cannot appear twice); `started_by` `api`; error-code and 409 table rows (`reserved_channel`,
  `idempotency_key_used`, `request_in_progress`, `run_not_terminal`); notes in the channel manifest, channel-instance and channel-token
  sections. `OTHER_LISTENER_ROUTES` loses `("POST", "/v1/agent-runs")` in `docs_admin_api.rs`.
- `docs/INSTALL.md`: "Operating subagents" gains "The agent runs API": enable, the two-step ceiling setup with commands, user grants, caps,
  channel budgets and quotas, retention and growth advice, approvals, the CLI table row (`run`) and the paragraph naming each `kubeclaw-admin
  run` path; the two variables and the metric in their tables; a migration `0096` note under "Upgrading"; the sentence "`agent_run` is charged
  to the principal only (never the channel)" is corrected (channel buckets apply, section 3).
- `docs/capability-author-guide.md` 5q: a note that the gateway route is synchronous and for capabilities, and the admin-listener route of the
  same path is for users (asynchronous, `docs/ADMIN-API.md`).
- `docs/scenario-gaps.md`: the row becomes `present` with its limits (out of scope list, section 2); `docs/PROJECT-STATE.md`: status row,
  "Current numbers" (migration `0096`, next risk), risks 434-440; `CHANGELOG.md` `[Unreleased]` operator entry; `docs/DOC-TESTS.md` names the new doc test.

## 14. Tests

**Store** (`crates/store/tests/agent_run_api.rs`): migration `0096` (an `api` row is accepted, `bogus` refused, existing rows valid);
`api_run_state` (Free, Existing for the owner only, another principal's id Free-by-scope, Burned after the run is erased); list scoping and
keyset; `count_active_api_runs`; `agent_headroom`; `api_result_text` (text blocks only, bounded); `create_api_conversation` (Created, Existing,
inactive principal, owner and DIRECT set); `delete_orphan`; `EraseBy::Api` audit row; `ensure_api_channel` (creates both, second call a
no-op, preserves an operator-edited `ceiling_role`, a `kubeclaw-api` of another type is an error).

**Coordinator integration** (`crates/coordinator/tests`, DB, fake LLM; `agent_run_api_start.rs`, `agent_run_api_routes.rs`,
`agent_run_api_channel.rs`): the ceiling matrix (user grant missing, channel binding missing, `ceiling_role` unset, each is a 403 with the
audit row; all present is 202); start, run to completion with the fake model, `GET` result and `result_source`; list scoping (owner
isolation, a chat-started run and another user's run are 404); long-poll (returns at completion, returns after `wait` while running, 429
over the waiter cap, `wait=26` is 400); cancel (`pending`, `running`, `waiting`; 200 on a repeat); delete (409 while running, 204, audit row,
404 after); idempotent retry (200 same id, no second quota token, no second conversation; sequential and concurrent; a delete then the same
key is 409 `idempotency_key_used`; a start that fails after the conversation claim leaves no conversation; a race loser never deletes the
winner's); caps (API cap 429, 20-task cap and global cap 429 write no task row, so the key is not burned); quotas and a channel budget on
`kubeclaw-api`; `approvals: false` omits a gated tool, `approvals: true` parks and a decision through `/v1/approvals` finishes the run; no
channel notice row for a parked API run; a restart (second `TurnDeps` with the same pool) resumes a running API run; no delivery is attempted
(task `undeliverable`/`api_run`, no deny audit row, no follow-up turn, `join_tasks` cannot name it); auth matrix (session, key, approvals
key, no credential 401, anonymous 401, disabled API 404 after auth); the reservation rules (every refusal of section 6, edit of
`ceiling_role` and `conversation_retention_days` allowed, the ensure does not overwrite them across a second ensure); user erase removes
the user's API runs; `admin_access_table.rs` (five routes in `HANDLER_ENFORCED`), `docs_admin_api.rs`, `docs_derived.rs`,
`docs_env_reference.rs` (variables, metric, `run` paths).

**e2e** (`e2e/tests/agent_run_api.rs`, cluster; `KUBECLAW_AGENT_RUN_API=true` in `e2e/manifests/kustomization.yaml`): the fixture seeds a
user with `api:agent_runs`, `agent:general` and `tool:http_get` grants (`seed_e2e_fixture_with_capability_and`), then performs the two
operator steps with the real admin CLI as the seeded admin (`role put`, `binding create --subject-kind channel_instance`,
`channel-instance put` with `ceiling_role`) and creates an API key for the user. Through the real `kubeclaw-admin run` with that key and the
fake LLM (task `CALL_TOOL:http_get:{"path":"/get?m=<marker>"}`): `run start --wait` then `run get` shows `completed` and a `result`
containing the marker; the same `--idempotency-key` twice returns one id and one conversation; `run start` of `slowfg` then `run cancel`
ends `cancelled`; `run delete` removes it (`run get` is 404); a user without the grant gets the 403. Cleanup removes the rows the test
created and restores the `kubeclaw-api` instance. Docs pins: `e2e/tests/docs_agent_run_api.rs` (no-cluster, listed in `e2e/gate/no-cluster.txt`).
Full e2e tier at the end (a migration changed).

## 15. Residual risks (PROJECT-STATE 434-440)

434. Idempotency compares only the key and profile: the same key with another task returns the first run; a key is burned for good by a
delete, an erase, retention or a start that lost the running-task cap to another task source (`409 idempotency_key_used`, `429` for the cap).
435. The API cap and the headroom check read counts before the insert. They are exact against other API starts of the same user (the
per-user start lock serializes them) but not against the user's other task sources or other users' starts for the global cap: those can
take the last slot between the read and the insert, `create_task` enforces the hard bounds (20 running tasks per user and the global cap)
and a refusal there is a 429 that burns the key. A start that cannot get its lock within 10 s is `409 request_in_progress`. Lock holders pin a pool connection each, so a process-wide gate of a quarter of the pool (at least 1) bounds them; the wait for the gate counts against the same 10 s. The cleanup of a dead start (the burned-key cancel) leaves its conversation until retention or an erase removes it.
436. Approvals: a run started with `approvals: true` waits for a decision that only a session or an `approvals: true` key can give; an
automation holding a regular key cannot decide and the run ends at the approval expiry. Progress is polling only (no push).
437. The two-step ceiling setup is easy to half-do; the failure is closed (`403 api_not_permitted`) and the audit row names the cap. A wide
`ceiling_role` widens the API only up to each user's own grants.
438. Growth: one conversation, task, run row and audit rows per run, kept until the retention variables (all default keep) or an explicit
delete remove them; the budget and quota levers must be set by the operator.
439. Results are text: files and links are dropped, a result is at most 16000 characters, and after task-result retention only the 2000-character
preview remains (`result_source` `preview`). The tool output rules apply.
440. One replica: the per-user start lock is a database lock, so starts of one user are serialized across replicas, but the long-poll waiter caps are per process, deleting `kubeclaw-api` cascades every API run and the API answers 503
until the next start, and `KUBECLAW_AGENT_RUN_API=true` is read at startup only.

## 16. Corrections to the decision log (found while verifying)

(a) R5'/R9' "approvals-only keys refused (403 `approvals_key_only`)": there is no approvals-only key; every key works, so nothing is refused.
(b) Item 4 "skip the undeliverable metric": no such metric exists; the only trace is the INFO line, which the new `DeliveryOutcome::ApiRun`
skips. (c) R6' "result = `task.result_content` (<= 16000 chars)": the 16000 is the run's own report cap; the stored blob can also hold files
and links, so only its text blocks are served. (d) R17' omitted that task keys are permanent: a deleted run burns its key (409), and quota or
cap refusals must not write born-cancelled task rows (R26). (e) R18: INSTALL claims `agent_run` is never charged to the channel; the code
charges both buckets. (f) `docs_admin_api.rs` currently forbids the gateway heading `### POST /v1/agent-runs` once the route is in the table
(section 13).
