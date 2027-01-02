# Direct tool calls and tool-call API keys

> **Extended (API programme, cycle E):** `GET /v1/tool-calls/:id/events` and `GET /v1/tool-calls/:id/approval` follow a call and show the key that started it (a tool-scoped key included) the approval it is parked on, arguments included (`docs/specs/2026-12-06-v2-api-consistency.md` O10, `docs/ADMIN-API.md`). A tool-scoped key is confined to `/v1/tool-calls*` plus `GET /v1/session` (every other route answers `403 key_scope`); it starts calls only for the tools it names, and its reads, cancels, deletes, events and approval reads cover all of the user's calls.

> **Extended (API programme, cycle F):** `GET /v1/tools` lists the tools a caller may call (D6's decision, `turn::agent::tool_callable`, shared with the start; a tool-scoped key reaches it, narrowed to its scope) and `GET /v1/agent-profiles` the profiles an API run may name (`docs/ADMIN-API.md`).

> **Amended (task-bound calls):** a start may bind the call to a running capability task with `bound_task` (`{capability, external_id}`); the call then runs under a copy of the task's target scope, is charged to and erased with the task's user, and ends with the task, while the caller's grants still decide what may be called (`docs/specs/2027-01-01-v2-task-bound-tool-calls.md`).

Date: 2026-12-05. Status: built (branch `feat/tool-call-api`). Related: `2026-12-02-v2-agent-run-api.md` (the API this extends),
`2026-11-24-v2-agent-run-approvals.md` (parking), `2026-11-20-v2-structured-approvals.md` (API keys and approvals).

## 1. Problem

An external agent that keeps its own loop (the OpenClaw client in `e2e/openclaw`) can hand work to KubeClaw only as an agent run:
KubeClaw's model then chooses the tool calls, and every delegated call costs a model turn. Such a client wants KubeClaw as a governed
tool runner: "run THIS tool with THESE arguments under my user's rules". The only route that runs a single tool call is the workload
gateway's `/mcp`, which serves capabilities (not users), capability tools (not registry Jobs), and skips the argument guards for a
service token. API keys are also all-or-nothing: a key is its whole user.

## 2. Decisions

| # | Decision |
|---|---|
| D1 | A direct tool call is an **API run** (`agent_run`, `started_by` `api`) of the reserved profile `kubeclaw-tool-call`, whose model is `kubeclaw/direct-tool-call`. No second execution path: admission, the agent pass, leases and restart resume, parking on approvals, cancel, delete, the long-poll, the caps and the quotas are the run's. |
| D2 | The model of such a run is answered **in process** by `llm::direct::DirectCallProvider`, which wraps the deployment's provider. First request (the task is the only message): exactly the tool call the task names. A request carrying a tool result: that result, as the final text. Anything else: an error result and **never** a tool call, so no history shape can run the tool twice. |
| D3 | The run's task is `{"tool": ..., "arguments": {...}}` (JSON). The final text is `{"is_error": bool, "text": ..., "truncated"?: true}`; the text is cut so the JSON stays inside a run's report limit (16000 characters). |
| D4 | Routes: `POST /v1/tool-calls`, `GET /v1/tool-calls`, `GET /v1/tool-calls/:id?wait=`, `POST /v1/tool-calls/:id/cancel`, `DELETE /v1/tool-calls/:id` on the admin listener. Read, list, cancel and delete are the agent-run handlers restricted to this kind; each API answers 404 for the other's ids. |
| D5 | Permission: `invoke api:tool_calls`, for the user and in the `kubeclaw-api` ceiling. Independent of `api:agent_runs` in both directions. No new switch: `KUBECLAW_AGENT_RUN_API` gates the start. |
| D6 | Callable tools: what a run of a one-tool profile would be offered (`effective_tools`), further restricted to **foreground registry tools**. Decided before the cap and the quota. Every "no" is one refusal, `403 tool_not_available`, that writes and spends nothing. |
| D7 | Approvals as for API runs: `approvals: false` (default) makes a gated tool unavailable; `true` parks the call until its owner decides on `/v1/approvals`. |
| D8 | Argument guards run (the call is a run with a user behind it), unlike service-mode `/mcp`. |
| D9 | **Tool-call keys**: `admin_api_key.tool_scope TEXT[]` (migration 0100), 1 to 64 names, never with `approvals`. Such a key authenticates only `/v1/tool-calls*` (enforced in the access middleware: every other route is `403 key_scope`) and starts calls only for the tools it names (checked before anything is authorized or written). Reads, cancels and deletes are not narrowed. The scope narrows and never grants. |
| D10 | A tool-call key cannot start agent runs: a run would use tools the scope does not name, and intersecting a run's tools with a key scope would have to be stored on the run to survive a resume. |
| D11 | The reserved profile cannot be an operator profile (its name has hyphens, which a profile name cannot) and cannot be named by a model run or on `/v1/agent-runs` (`403 agent_not_available`). |

## 3. Not built

- Capability tools, built-ins, the sandbox tool and background tools as direct calls.
- Results larger than a run's report (cut, `truncated: true`).
- A per-key scope on agent runs, and scopes other than tool names.
- A synchronous route: a call is started and polled, and is picked up by the agent pass like any background run.

## 4. Where it lives

`crates/coordinator/src/llm/direct.rs` (provider), `turn/agent/mod.rs` (`ApiStart.tool_call`, `tool_call_profile`,
`validate_tool_call_start`, the direct branch of `admit_core`), `turn/agent/api.rs` (`api:tool_calls`), `admin/tool_call_api.rs`
(routes and views), `admin/agent_run_api.rs` (`Kind`), `admin/access.rs` (the key-scope gate), `admin/api_key_routes.rs` and
`crates/store/src/api_key.rs` (scopes), `crates/store/src/agent_run.rs` (`TOOL_CALL_PROFILE`, kind filters),
`bin/kubeclaw-admin.rs` (`tool-call ...`, `api-key create --tool`).

## 5. Tests

- Unit: `llm::direct` (the three answers, never a second call, the cut), `admin::tool_call_api` (views).
- Integration, real Postgres and admin listener: `crates/coordinator/tests/tool_call_api_routes.rs` (no model request, the tool's
  error flag, the permission matrix, the unavailable-tool refusal, parking and cancel, kind separation, idempotency and validation,
  tool-call keys, scope validation).
- e2e, real cluster: `e2e/tests/tool_call_api.rs`.

## 6. Risks

1. A tool call inherits the run's start latency (the agent pass) and its caps; a client that fires many small calls meets
   `429 too_many_runs` at `KUBECLAW_AGENT_RUN_API_MAX_PER_PRINCIPAL`.
2. A spent usage budget refuses a direct call although it spends no tokens (the run path checks the budget before a model call).
3. The admin listener now starts Jobs for any holder of `api:tool_calls`: exposure of 9002 and key handling matter more
   (INSTALL, "Direct tool calls").

## 7. Which key made the request (added 2026-12-05)

A key was resolved to its user at authentication and then forgotten: a run, a tool call, its approval and its audit rows named the
user and `via` `api`, never the key. A user with several keys (or several clients) could not tell them apart.

| # | Decision |
|---|---|
| K1 | `agent_run.api_key_id UUID` and `api_key_name TEXT` (migration 0101): the key that started an API run or a direct tool call, both set or both NULL. NULL for a session start and for every non-API run. |
| K2 | The name is a **snapshot** taken at the start and there is no foreign key: the attribution outlives a revoked key and a deleted user's keys. The key itself is never stored or shown. |
| K3 | Written by the run insert itself (`NewRun::api_key`, resolved by `turn::agent::api::resolve_api_key` before anything is created). Never best effort: a key that cannot be read refuses the start (500) and creates nothing, because C3 reads a NULL `api_key_id` as "no key scope". |
| K4 | Shown as `api_key: {id, name} | null` on the run object (`/v1/agent-runs`), the tool-call object (`/v1/tool-calls`), their list items and the operator's `GET /admin/agent-runs`. |
| K5 | Shown on the approval of a parked run or call as `agent_run.api_key` (absent when there is none), from the approval's join of its run: on `/v1/approvals`, `/v1/approvals/:id` and the operator's approval views. |
| K6 | Audit rows are unchanged (`via` stays `api`): they carry `agent_run_id`, which leads to the run and its key. |

Not built: a key filter on the lists; the key on the live `approval.created` event of a foreground request (API runs park, and a
parked request's views are read from its row, so they carry it).
