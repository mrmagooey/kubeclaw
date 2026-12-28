# v2 task listing: capabilities and operators list tasks; the SDK, the admin CLI and the approval UI follow

Status: built; the read-only Tasks tab is built and published in the approval UI repository. Paths are relative to the repository root unless a section says it is about the approval UI repository. It adds one capability gateway route (`GET /v1/tasks`), two filters on `GET /admin/tasks` (`capability`, `source`), a `Tasks` client in the capability SDK, a `task tree` command and a `--capability` flag on `kubeclaw-admin task list`, and a read-only Tasks tab in the approval UI. It touches `crates/coordinator/src/gateway/` (`task_state.rs`, `mod.rs`, `metrics.rs`, `forward_step.rs`), `crates/store/src/task.rs`, `crates/coordinator/src/admin/task_routes.rs` (with `codes.rs` and the OpenAPI declarations), `crates/capability-sdk/`, `crates/coordinator/src/bin/kubeclaw-admin.rs` and the docs. It adds no migration, no environment variable, no RBAC rule, no network rule, no chart value and no wire message. It builds on `docs/specs/2026-12-26-v2-task-state-and-visibility.md` (the read, the extend route, the admin task views and the tree), which left the list, the SDK methods, the tree command and the UI page out on purpose.

## 1. Context and request

A capability that restarts can read one task it knows the id of, but it cannot ask "which of my tasks are still running" without having stored every id itself. The SDK has no client for the read or the extend route, so every capability re-implements them, including the empty `404`. The admin CLI prints no tree. The approval UI has no view of tasks at all.

The work, in four parts, and nothing else:

- **Core (L):** `GET /v1/tasks`, a capability's own tasks, newest first, filterable by effective status; `capability` and `source` filters on `GET /admin/tasks` (the UI needs them).
- **SDK (K):** `Tasks::{get, extend, list}` with typed errors.
- **CLI (C):** `task tree`, and `--capability` on `task list`.
- **UI (U):** a Tasks tab with a list and a tree view for people who hold `admin:tasks`.

Not part of this change: section 9.

## 2. Facts the design rests on (verified in the tree)

- **The gateway task routes.** `crates/coordinator/src/gateway/mod.rs` registers `GET /v1/tasks/:external_id`, `POST /v1/tasks/:external_id/{extend,complete,delegation,progress}` and the Job routes under `/v1/tasks/self/`. Each handler runs `take_pre_auth`, `authenticate`, `take_route(Pool::Other, ..)`, `check_kind_and_via` (service mode, depth 1, `via` = `capability:<name>`) and `admit_caller` (`uses.tasks` declared, else `403 not_declared`). The read answers `{external_id, status, deadline_at, ended_at, end_reason, actor}` with `Cache-Control: no-store`; an unknown id, another capability's id, a Job's id and an erased row all answer one empty `404` (`task_state.rs`, `tasks.rs` `not_found`). There is no route at the bare path `/v1/tasks`; the `:external_id` segment cannot be empty, so the new route collides with nothing.
- **The read's state.** `store::task::own_view` selects the capability's own row (`source = 'capability' AND capability = $1`) and computes `overdue` as `status = 'running' AND deadline_at <= now()` on the database clock; `task_state::state_view` maps a row to `status`, `ended_at`, `end_reason` and `actor` in a closed vocabulary and answers `None` for an erased row (`cap_notice::erased_markers`: `cancelled_by` is `system:principal_erased` or starts with `self:`, or `conversation_ref` is `erased:principal`). A running row past its deadline reads `timed_out` with `ended_at: null`.
- **The one gateway list.** `GET /v1/agent-runs` (`agent_runs_bg.rs`) takes `status`, `limit` (`1..=500`, default 100) and `cursor` from the query string through `query_pairs` (an unknown or repeated key is the fixed text `invalid_request_error: the query string is not valid`), pages by the keyset `(created_at, id)` descending with `admin::pagination::{Page, ts_id_key, parse_ts_id, decode_cursor}` and answers `{"items": [...], "next_cursor": <string|null>}`. Its errors are the fixed texts `invalid_request_error: status must be a run status`, `... limit must be an integer from 1 to 500` and `... the cursor is not valid`.
- **The admin list.** `GET /admin/tasks[?user=&status=&parent_task=&limit=&cursor=]` (`admin/task_routes.rs`, grant `admin:tasks`, `Page` with `limit` `1..=500` default 100) returns every source's rows (`capability`, `job`, `agent`) newest first with the stored `status`; the `capability` column of an `agent` row holds the run's profile name. `GET /admin/tasks/:id/tree` needs `admin:tasks` and `admin:agent_runs` (read) and answers the task, up to 256 direct children and `truncated`. `list_tasks_admin` has no erasure predicate: a scrubbed row of an erased user is listed (its `conversation_ref` is `erased:principal`). The admin listener has no concurrency cap (`admin/mod.rs`: "no concurrency cap: admin requests are small, low-rate, and operator-only"); each request has a 30 s timeout. Existing codes: `invalid_status`, `invalid_id`, `invalid_capability`, `invalid_source`, `conflicting_parameters`. `/admin/*` is `may-change`, `/v1/*` is additive-only (`docs/API-COMPATIBILITY.md`); the capability gateway has its own contract in the capability author guide.
- **Rows and indexes.** A capability row is never deleted (the unique index `task_source_capability_external_id_idx` on `(source, capability, external_key)` keeps ids from being reused), so the table only grows. No index orders a capability's rows by creation time; a list by `capability` reads that capability's rows through that index (`source = 'capability' AND capability = $1` is a prefix of it) and keeps the newest `limit + 1` in a bounded top-N sort. The highest migration is `0129`.
- **Where text comes from.** `progress_note` is written by the owning capability (`POST /v1/tasks/:external_id/progress`, at most 200 characters, no control characters) or derived by core from a call's progress; `description` is written by the model or the user (a capability's tool arguments); `result_preview` is the capability's or tool's result; `cancel_reason` is a core-defined code, set by the user, an operator or core; no capability can cancel its own task today. External ids and capability names are chosen by the capability at registration or start. All of it is treated as untrusted.
- **The SDK.** `crates/capability-sdk/src/gateway.rs` (feature `gateway`) has `TaskDelegation` (mints a delegation with the capability's service token, sent in `x-kubeclaw-delegation`) and `AgentRuns`. `GatewayError` is `#[non_exhaustive]`: `TaskEnded` (`409 task_not_running` or `401 task_ended`), `Refused {status, code, message}`, `RateLimited {code, retry_after}`, `Transport`. An empty `404` reads as `Refused {404, "", ""}` today. Response views are plain structs of `String`, `Option<String>` and numbers.
- **The CLI.** `kubeclaw-admin task list|get|cancel` print the API's JSON through `render_manifest_json`; `list_all` follows `next_cursor`; `sanitize_terminal` strips control and bidirectional characters from a string for the terminal. No command prints a tree.
- **The UI.** The approval UI is an axum backend-for-frontend that holds each user's session token server-side and a vanilla-JS page that builds every node with `createElement` and `textContent`. The Tools tab is shown when the session object's `permissions` allow `read` on `admin:tools` (`can_read_tools` from `/api/me`); its BFF routes forward a whitelist of query keys and a `limit` of `1..=200`. The coordinator has no task event stream (the activity hub is in memory). `kca-fake` is the contract fake of the coordinator's admin API; it has a contract test file, Playwright specs and Node unit tests sit beside it.

## 3. Requirements

| # | Area | Requirement |
|---|---|---|
| TL1 | Defaults | No migration, environment variable, RBAC rule, network rule, chart value, wire message or new route outside section 4. Everything is additive; no existing answer changes (`GET /admin/tasks` keeps its stored status and its treatment of erased rows). |
| TL2 | Route | `GET /v1/tasks[?status=&limit=&cursor=]` on the capability gateway: the caller's own capability tasks, newest first. Authentication, the `uses.tasks` check and the route concurrency cap are those of `GET /v1/tasks/:external_id` (section 4.1). |
| TL3 | Item | An item is exactly the read's object, `{external_id, status, deadline_at, ended_at, end_reason, actor}`, built by the one function that builds the read (`state_view`), so an item and a read of the same row never differ. The read is unchanged. Neither carries `cancelled_by`, `cancel_reason`, the description, the result, the progress note or any internal id. |
| TL4 | Scope | The capability is the one `admit_caller` verified from the service token; `source = 'capability'` is fixed. No parameter names a capability, a user, a task id or an internal id; any key outside `status`, `limit`, `cursor` is the `400` query text. Another capability's task, a Job's task and an agent run's task are never listed, and a capability with no tasks gets `200 {"items": [], "next_cursor": null}`. |
| TL5 | Filter | `status` is one of `running`, `completed`, `failed`, `cancelled`, `timed_out`, matched on the EFFECTIVE status of the read (section 4.2). It may appear once. |
| TL6 | Paging | Order `created_at DESC, id DESC`; opaque keyset `cursor`; `limit` `1..=500`, default 100; the answer `{"items": [...], "next_cursor": <string|null>}` with `Cache-Control: no-store`. Paging is not a snapshot: a row can leave a `status` filter between two pages (it is never skipped or repeated because of that), a new row appears only on a fresh first page. There is no `total`. |
| TL7 | Errors | Exact texts of section 4.1. A malformed query is a `400` after authentication and the `uses.tasks` check, never before. There is no `404` on this route. |
| TL8 | Erasure | The gateway list never lists a row for which `erased_markers` is true: one SQL predicate (section 4.2), pinned equal to the Rust function by a test. The list cannot answer `404`, so the predicate is the only guard and must stay on this path. `GET /admin/tasks` is not changed: it has no such predicate and keeps listing a scrubbed row of an erased user, as today; by-id admin reads and the tree are unchanged. |
| TL9 | No migration | Paging uses the existing indexes, chiefly `task_source_capability_external_id_idx` on `(source, capability, external_key)`. A capability with very many task rows pays for reading its rows on every page; this is an accepted risk (section 6.3) to be revisited with measurements, and an index is the follow-up if they warrant it (section 9). |
| TL10 | Limits and audit | The gateway route takes the `Pool::Other` permit like the read (`429 concurrency_cap` with `Retry-After` when the pool is full). One statement, no lock, no transaction, at most 501 rows returned. No audit row for a list (a read of one's own task writes none either) and no probe limiter (a list has no `404`). The route is named `tasks` / `GET /v1/tasks` in the metrics route table and in `forward_step`'s route list. The admin routes (`GET /admin/tasks`, the tree) have no concurrency pool: the admin listener has none (section 2). Their bound is the operator-only grant, the 30 s request timeout, `limit` at most 500 (the UI asks for at most 200) and the UI's polling rules (section 5.2); no cap is added. |
| TL11 | HA | Active/active: a list is one read of Postgres through the primary pool; no cache, no per-replica state. A task created through any replica is listed at once. |
| TL12 | Admin list | `GET /admin/tasks` gains `capability=<name>` and `source=capability|job|agent` (section 4.3). Nothing else changes: the stored `status`, the order, paging, the object, the grant and the listing of erased rows stay. |
| TL13 | SDK | `kubeclaw_capability_sdk::gateway::Tasks` with `new`, `set_service_token`, `get`, `extend` and `list`; views `TaskState`, `TaskPage`, `ListTasks`; two new `GatewayError` variants, `NotFound` and `InvalidDeadline`, produced only by `Tasks` (section 4.5). Additive; feature `gateway`; no new dependency. |
| TL14 | CLI | `kubeclaw-admin task list` gains `--capability`; `kubeclaw-admin task tree <id>` prints the tree JSON (section 4.6). Both need the grants the routes need. No text outline. |
| TL15 | UI | A read-only Tasks tab in the approval UI, shown to a user whose grants allow `read` on `admin:tasks`, with a filterable list and a tree view, an overdue marker, bounded polling and text-only rendering of every server string (section 5). |
| TL16 | Docs and risks | Section 6: the author guide, ADMIN-API, INSTALL, CLI help, the regenerated OpenAPI document, CHANGELOG, PROJECT-STATE, DOC-TESTS and the gate files, and the UI's own documents. Requirement ids appear only in this spec and in the docs test, never in a test name. |
| TL17 | Tests | Section 8: each guard with a control; unit, Postgres integration and cluster e2e (the cluster runs the Envoy data plane), plus the UI's own suites. |
| TL18 | Out of scope | Section 9. |

Coverage of the design: the route and its scope (TL2 to TL7); erasure, paging cost, limits, HA (TL8 to TL11); the operator list (TL12); the clients (TL13 to TL15); docs and tests (TL16, TL17).

## 4. Design

### 4.1 `GET /v1/tasks`

Order of work, the order of the read: `take_pre_auth`; `authenticate` (a bad or missing token is the same `401`/`403` as on the read); `take_route(Pool::Other)`; `check_kind_and_via` (`403 wrong_kind` for a turn token or a task delegation); `admit_caller` (`403 not_declared` without `uses.tasks`, `principal_disabled`, `token_revoked`); then the query is parsed, then the store is read. A body is not read.

Answer, `200` with `Cache-Control: no-store`:

```
{"items": [
   {"external_id": "scan-0002", "status": "running", "deadline_at": "2026-12-27T10:00:00+00:00",
    "ended_at": null, "end_reason": null, "actor": null},
   {"external_id": "scan-0001", "status": "cancelled", "deadline_at": "2026-12-27T09:00:00+00:00",
    "ended_at": "2026-12-27T08:30:00+00:00", "end_reason": "cancelled", "actor": "user"}],
 "next_cursor": null}
```

Member rules are those of the read (the closed `end_reason` and `actor` vocabularies of the author guide, the unknown-value rule, `ended_at: null` for an overdue running row). `end_reason` and `actor` pass through the same closed-vocabulary guard the read uses, so a value outside the lists reads `other` / `system`.

Refusals, all `400` with the gateway's usual envelope (`<code>: <text>`), in this order, the first fault wins:

| Fault | Text |
|---|---|
| a key outside the three, a repeated key, or a malformed query string | `invalid_request_error: the query string is not valid` |
| `status` not one of the five | `invalid_request_error: status must be a task status` |
| `limit` not an integer `1..=500` | `invalid_request_error: limit must be an integer from 1 to 500` |
| `cursor` not a cursor this route issued | `invalid_request_error: the cursor is not valid` |

The cursor is the keyset position of the last item (`ts_id_key(created_at, id)`) and is not tied to the filter of the request that issued it; a cursor reused with another `status` is valid and pages that status from that position. Other answers are the read's: `401`, `403 wrong_kind | not_declared | principal_disabled | token_revoked`, `429 concurrency_cap`, `5xx`. A capability that does not exist in the registry gets the read's `via_unknown` refusal.

### 4.2 The store query

`kubeclaw_store::task::own_list(pool, capability, status, after, limit) -> Vec<OwnTaskView>` (the type of the read). One statement:

```sql
SELECT id, external_id, status, (status = 'running' AND deadline_at <= now()) AS overdue,
       created_at, deadline_at, ended_at, cancel_reason, cancelled_by, conversation_ref
FROM task
WHERE source = 'capability' AND capability = $1
  AND <not_erased>
  AND ($2::timestamptz IS NULL OR (created_at, id) < ($2, $3::uuid))
  AND <status clause>
ORDER BY created_at DESC, id DESC
LIMIT $4                      -- limit + 1
```

The status clause, by the filter's value (effective status, the rule of the read; `now()` is the database clock):

| `status=` | Clause |
|---|---|
| (absent) | none |
| `running` | `status = 'running' AND deadline_at > now()` |
| `timed_out` | `status = 'timed_out' OR (status = 'running' AND deadline_at <= now())` |
| `completed`, `failed`, `cancelled` | `status = '<value>'` |

`<not_erased>` is `NOT (coalesce(cancelled_by = 'system:principal_erased' OR left(cancelled_by, 5) = 'self:', false) OR conversation_ref = 'erased:principal')`, a constant of the store used by `own_list` only (the admin list does not use it). The handler still maps every row through `state_view` and drops an erased one it somehow received (defence in depth). `$1` is the verified capability name, bound, never built into the text; the status clause is chosen from a closed set of fixed strings.

The plan: with no new index the statement reaches the capability's rows through the unique `task_source_capability_external_id_idx` index on `(source, capability, external_key)` (the fixed `source` and the bound capability are its prefix) and keeps the newest `limit + 1` of those that pass the filters in a bounded top-N sort, so a page costs a read of the capability's rows (a `status=running` page may be served by the existing running-deadline index, whose rows are few). That is cheap for a capability with thousands of rows and grows linearly with a capability that has very many; see the accepted risk in 6.3 and the open item in section 9.

### 4.3 The admin list

`GET /admin/tasks` takes two more query parameters, parsed after the existing `limit`/`cursor` and `status`, before the user lookup:

| Parameter | Meaning | Refusal |
|---|---|---|
| `source` | `capability`, `job` or `agent`: only rows of that `task.source` | `400 invalid_source` (field `source`); the code's description now reads "an unknown usage, egress event or task source" |
| `capability` | only the tasks the named capability started; it implies `source = 'capability'` | `400 invalid_capability` for a value that is not a capability name; `400 conflicting_parameters` with `source=job` or `source=agent`. An unknown but well-formed name is an empty page, not a `404` |

`capability` implies the source because the `capability` column of an `agent` row holds the run's profile name, so the bare column would mix capabilities and profiles. The route keeps the stored status (an overdue running row the sweep has not yet written reads `running` with a `deadline_at` in the past, as today), the order, paging and the listing of scrubbed rows of erased users. The OpenAPI declaration lists the two parameters and `invalid_source`.

### 4.4 The read is unchanged

An item is the read's object (TL3). The read gains no member.

### 4.5 The SDK

In `crates/capability-sdk/src/gateway.rs`:

```rust
pub struct Tasks { /* http, gateway_url, service_token */ }
impl Tasks {
    pub fn new(http: reqwest::Client, gateway_url: impl Into<String>, service_token: impl Into<String>) -> Self;
    pub fn set_service_token(&self, service_token: impl Into<String>);
    pub async fn get(&self, external_id: &str) -> Result<TaskState, GatewayError>;
    pub async fn extend(&self, external_id: &str, deadline_seconds: u64) -> Result<String, GatewayError>; // the new deadline_at
    pub async fn list(&self, query: &ListTasks) -> Result<TaskPage, GatewayError>;
}
#[non_exhaustive] pub struct TaskState { pub external_id: String, pub status: String, pub deadline_at: String,
    pub ended_at: Option<String>, pub end_reason: Option<String>, pub actor: Option<String> }
impl TaskState { pub fn is_running(&self) -> bool; pub fn is_over(&self) -> bool }   // status string only
#[non_exhaustive] #[derive(Default)] pub struct ListTasks { pub status: Option<String>, pub limit: Option<u32>, pub cursor: Option<String> }
#[non_exhaustive] pub struct TaskPage { pub items: Vec<TaskState>, pub next_cursor: Option<String> }
```

- **Auth.** The service token goes in `x-kubeclaw-delegation` as `TaskDelegation::mint` sends it (marked sensitive); `external_id` is percent-encoded with the module's `segment`; the query is built with `reqwest`'s encoder.
- **Errors.** `Tasks` post-processes the shared `refusal_capped` result (cap 60 s on `Retry-After`): an empty-bodied `404` is `GatewayError::NotFound` ("the task is not yours, does not exist, or was erased: indistinguishable on purpose"); a `400` whose code is `invalid_deadline` is `GatewayError::InvalidDeadline(message)`, one variant that carries the server's message. The gateway has two such messages (`deadline_seconds must be an integer from 1 to 604800`, and `the new deadline cannot be earlier than the current one`); both map to the one variant, and a caller who must tell them apart reads the message (documented, with both texts, in the author guide; the author guide already says the response to either is to read the task and send a later value). `409 task_not_running` and `401 task_ended` stay `TaskEnded` (final: stop); `429` stays `RateLimited`; everything else stays `Refused` or `Transport`. `TaskDelegation` and `AgentRuns` are not changed; a test pins that a plain `404`, a `409 task_not_running` and a `429` still map as they did for both of them (section 8.1). A `match` on `GatewayError` already needs a wildcard arm (`#[non_exhaustive]`).
- **Not done by the client.** No retry, no pagination loop (the caller loops on `next_cursor`), no caching, no interpretation of `end_reason` beyond the two helpers.
- **Versioning.** Additive in the crate's next minor release; no feature flag; `#[non_exhaustive]` on the new structs and the enum lets later members and variants be added. The crate README and the feature table in `lib.rs` gain the `Tasks` row; the CHANGELOG has an "SDK" entry. Views keep `status`, `end_reason` and `actor` as strings so an unknown value of a later release is not a parse error.

### 4.6 The CLI

`kubeclaw-admin task list` gains `--capability <name>`, sent as `capability=<name>` (the same filter as the API; it composes with `--user` and `--status`). It still follows `next_cursor` and prints JSON.

`kubeclaw-admin task tree <id>` calls `GET /admin/tasks/<id>/tree` and prints the answer as JSON, like the other task commands (`render_manifest_json`). Both grants are needed (`admin:tasks` and `admin:agent_runs`, read): without the second the command prints core's `403` message. There is no text outline. About what the JSON carries: serde escapes control characters (a progress note cannot inject an escape sequence into a terminal), but it does not escape bidirectional-override characters, so a note containing them can reorder text in a terminal that renders them. The fields that can carry capability-written text are the progress note, `description` and `result_preview`; an operator who pipes the output to a file or a viewer sees them as data.

### 4.7 Checks made while writing this spec

- **No leak across capabilities.** The only value that selects rows is the capability name from the verified identity, bound as `$1`; the other inputs are a cursor position, a status chosen from a closed set and a limit. Two capabilities may hold the same external id (the unique index is per capability); a list of one never shows the other's. A task of an erased user is excluded by the predicate that makes the read answer `404`, so listing cannot reveal what the read hides; the predicate therefore stays on the gateway path whatever the admin list does.
- **List and read agree.** Both use `state_view` and the same `overdue` expression; a filter on `running` excludes exactly the rows the read would call `timed_out`.
- **The admin and gateway lists differ on purpose.** The gateway list reports the effective status; the admin list keeps the stored one because it is an existing view. The UI marks an overdue running row (section 5.2) instead of changing the API.
- **Cost.** `limit` is at most 500 and the statement returns at most 501 rows; the gateway route shares the `Pool::Other` permits with the task routes. The admin routes have no pool, as stated in TL10.
- **The cursor is not a secret.** It holds a creation time and a task id of the caller's own capability; a cursor replayed by another capability is only a position and lists that capability's own rows from there.

## 5. The approval UI (the kc-approval-ui repository)

A new tab, **Tasks**, in the approval UI. It is read-only, goes through the coordinator's admin API with the signed-in user's own session, and adds no authorization of its own: core's grants decide (`admin:tasks` read for the list and one task; `admin:agent_runs` read as well for the children).

### 5.1 Visibility and routes

- **Tab.** `/api/me` gains `can_read_tasks` and `can_read_agent_runs` (`Option<bool>`, computed from the session object's `permissions` by the existing `permissions::allows`, with the fallback probe the Tools tab uses when the list is absent: one `GET /admin/tasks?limit=1`, whose `403` means no). The tab is hidden unless `can_read_tasks` is true; a link to `#task=<id>` or `#tasks` without it lands on Pending with "You do not have access to tasks."
- **Browser routes.** `GET /api/tasks`, `GET /api/tasks/:id` and `GET /api/tasks/:id/tree`. The BFF validates and forwards a whitelist: `status` (the five), `source` (`capability|job|agent`), `capability` (a capability name), `user` (a username), `limit` (`1..=200`; default 50), `cursor` (`[A-Za-z0-9_-]{1,512}`, as the Tools list). A bad value is the BFF's own `400 invalid_<name>` with `field`, before any upstream call; every other key is dropped. `:id` must be a UUID, else the BFF's `404 not_found`. Core's answers pass through the same error whitelist as the other routes (`{code, message, field?}`); a `403` from the tree route passes through so the page can say which grant is missing. Bodies and queries are never logged.
- **Compatibility.** The tab needs a core that has the filters of section 4.3 (the README names the version). An older core answers `400 unknown_parameter` for a filter it does not know; the page shows core's message and the unfiltered list keeps working. There is no fallback mode.

### 5.2 The list

- **Default view.** `source=capability`, newest first, 50 per page, "Load more" follows `next_cursor` (at most 500 rows are kept; past that the page says so and offers a narrower filter). Filters: status (any, running, completed, failed, cancelled, timed out; this is core's stored status), capability (text), user (text), source (capability tasks, tool jobs, agent runs, all). Changing a filter reloads from the top; the filters are kept in the URL fragment (`#tasks?status=running&capability=scanner`).
- **Columns.** Status (a badge) and, for a row whose stored status is `running` and whose `deadline_at` is already past by the page's clock, an **overdue** marker beside it (it compares `deadline_at` with the browser's clock, so it is approximate near the deadline and wrong if the clock is) with the tooltip "Past its deadline. The task's own read reports it as timed out; the coordinator has not yet recorded the end." (core's admin list reports the stored status until its sweep writes the row, and the capability's own read and list report such a task as `timed_out`; the documentation says so). Then capability, external id (for a task with a parent, the parent's external id beneath it), user, created, deadline ("in 2 h 5 m" or "2 h ago", the full time in a tooltip), ended, and a one-line progress note (clamped, with its age). A direct tool call's task shows "withheld by core" where core omits the description and progress.
- **Erased rows.** The admin list still returns the scrubbed row of an erased user. The UI labels such a row **erased** (it keys only on `conversation_ref` being `erased:principal`; the admin view does not serve `cancelled_by` as a string, so there is no second key), shows no description or user for it, and does not offer "Load more" differently for it.
- **Refresh and bounds.** The list polls only while the tab is selected and the document is visible (Page Visibility API: polling stops on `hidden` and restarts with an immediate read on `visible`). Page 1 is re-read every 10 s and merged by `id` into the loaded rows (updated in place, new ones inserted at the top, nothing dropped). An open detail re-reads the task and its tree every 5 s while the task or a listed child is running, otherwise once when opened and on Refresh. After 3 consecutive failed polls (a `429`, a `5xx`, a network error) the interval backs off to 60 s and the page shows "live updates paused"; one success restores the normal interval. A `401` ends the session as everywhere else. Rows loaded by "Load more" are refreshed by the manual **Refresh** button, which reloads the loaded pages in order from the top (at most 5). There is no stream: core has none for tasks. The admin routes have no concurrency pool (TL10): a signed-in operator tab costs at most one list read per 10 s and one detail read pair per 5 s, only while visible.
- **Empty and error states.** "No tasks match." for an empty first page; core's message in an inline banner for a `4xx`; "Could not reach the coordinator." for a `502`.

### 5.3 The tree view

Selecting a row opens the detail at `#task=<id>` (back button and links work). It shows:

- **The task.** Capability, external id, status with the overdue marker, user, channel instance, created, deadline, ended, delivery state, `cancelled_by` and `cancel_reason` (when set), nested calls, budget and spent (when core sends them), and its parent as a link to the parent's detail when it has one. `description` and `result_preview` appear in collapsible blocks. `result_content` is not shown (it can be large; `kubeclaw-admin task get` prints it).
- **The progress note.** The note with "written <age> ago" beneath it.
- **Children.** One table from `GET /api/tasks/:id/tree`: kind (agent run or tool call), profile, status, run status, created, ended, `cancel_reason`, and, for an agent run, its progress note. A child's row opens that child's own task detail. A banner says "Showing the first 256 children." when `truncated` is true. Only direct children are shown, the one level the route returns. A user without `admin:agent_runs` read sees the task and "The children need the agent runs permission." instead of the table; a root that is not a capability task shows "No children."

### 5.4 Untrusted text

Every free-text field the page shows, with who writes it. The page treats all of them as untrusted.

| Field | Written by | Shown as |
|---|---|---|
| `progress` (task and child) | the owning capability (200 characters, no control characters), or core, derived from a call's progress | text, clamped at 200, labelled "written by the capability, not verified" |
| `description` | the model or the user (tool arguments), not shown for a direct tool call | text in a collapsible block, clamped at 500 |
| `result_preview` | the capability or tool | text in a collapsible block, clamped at 1,000 |
| `cancel_reason` | core (a core-defined code), set by the user, an operator or core; no capability cancels its own task today | text, clamped at 200 |
| `external_id`, `capability`, `profile` | the capability, an operator's registration, or the profile's author | text, clamped at 128 |
| `user`, `channel_instance`, `conversation_ref` | an operator or the channel | text |

Rendering rules: every node is built with `createElement` and `textContent`, never an HTML string, a link or a markup interpretation. Before display, every C0 and C1 control character (except the line feed, which a collapsible block keeps), and every bidirectional override or isolate character (U+202A to U+202E and U+2066 to U+2069) is replaced by U+FFFD, so a note cannot reorder the status text beside it. Clamping counts characters after that replacement; "Show more" reveals the rest as text under the same rules. A key core omits (the withheld fields of a direct tool call's task) is shown as "withheld by core", never as empty. The page makes no request because of a value it displays: no link or image is built from server text; the parent link is built from the validated UUID `id` core sent.

### 5.5 What it does not do

No cancel button, no extend, no result download, no filter on creation time, root or external id, no live stream, no view for a user's own tasks (section 9).

## 6. Docs to change

### 6.1 Where

- `docs/capability-author-guide.md`: a subsection `### List your tasks` after "Read your task" (route, query, answer, errors, the short reconciliation recipe: list `status=running`, compare with your own state, read or extend each); the SDK paragraph for `Tasks`, including the two `invalid_deadline` messages and that `InvalidDeadline` carries the message; the closing paragraph that says the empty `404` is the same on every task route says the list has none.
- `docs/ADMIN-API.md`: `GET /admin/tasks` (the `capability` and `source` parameters, their codes); the error-code row for `invalid_source`; a sentence that the stored status of an overdue running task reads `running` there while the capability's own read reports `timed_out`.
- `docs/INSTALL.md`: "Operating capability tasks": a bullet on the capability list and what it never shows, and on the overdue marker in the UI.
- `crates/coordinator/src/bin/kubeclaw-admin.rs` help texts; `docs/openapi.json` regenerated (`cargo test -p kubeclaw-coordinator --test docs_openapi regenerate -- --ignored`).
- `crates/capability-sdk/README.md` and `src/lib.rs` (the feature table row).
- `docs/PROJECT-STATE.md`: a status row, a "Current numbers" bullet (no migration, no variable, one gateway route, two admin parameters), the risks of 6.3. `CHANGELOG.md` `[Unreleased]` (6.2). `docs/DOC-TESTS.md`, `e2e/gate/no-cluster.txt` (`docs_task_listing`), `e2e/gate/affected.map` (the gateway, store task and admin rules select the cluster file of section 8.3), `e2e/gate/baseline-durations.txt`. `docs/scenario-gaps.md` if it lists the list as missing.
- The approval UI repository: `README.md` (the tab list, the required core), `docs/features.md` (a "Tasks tab" section), `docs/browser-api.md` (the three routes and their codes), `docs/security.md` (the text rules and the polling bounds), `docs/testing.md`, `CHANGELOG.md`, and a design note under `docs/specs/`.

### 6.2 Texts

Author guide, `### List your tasks` (the heart of it):

> After a restart you can ask which of your tasks are still running without having stored their ids. Authenticate as for the read (your own service token, depth 1, `uses.tasks` declared):
>
> ```
> GET <gateway route>/v1/tasks?status=running&limit=100
> ```
>
> The answer is `200` with `Cache-Control: no-store`: `{"items": [<task>, ...], "next_cursor": "<opaque>" | null}`, newest first, where each task is the object of the read. Follow `next_cursor` (pass it back as `cursor`) until it is `null`. Filters: `status` (`running`, `completed`, `failed`, `cancelled`, `timed_out`: the effective status of the read, so a running task past its deadline is `timed_out`, not `running`) and `limit` (1 to 500, default 100). You see only your own tasks; a task of an erased user is never listed (the read answers the empty `404` for it); the id of a tool Job or of an agent run is never listed. A list is not a snapshot: a task can change status between two pages. Errors are those of the read, except there is no `404`; a bad filter is `400 invalid_request_error`.

CHANGELOG, `### API`:

> - Capability gateway: `GET /v1/tasks` lists the calling capability's own tasks (filter `status`; keyset paging).
> - Admin: `GET /admin/tasks` takes `capability` and `source`.

`### SDK`:

> - `kubeclaw_capability_sdk::gateway::Tasks` (`get`, `extend`, `list`) with `GatewayError::NotFound` and `GatewayError::InvalidDeadline`.

`### Changed`:

> - `kubeclaw-admin task list` takes `--capability`, and `kubeclaw-admin task tree <id>` prints a task with its children as JSON.

### 6.3 Accepted risks

Two entries, numbered from the next free number at implementation (603 or later at the time of writing; read `docs/PROJECT-STATE.md` before editing, and renumber on a rebase):

| # | Change |
|---|---|
| new | **A capability list reads all of a capability's rows (task listing).** A capability's tasks are never deleted and no index orders them by creation time, so a page reads the capability's rows through the unique `task_source_capability_external_id_idx` index (its prefix is `source, capability`) and sorts the newest `limit + 1`. That is cheap for thousands of rows and grows linearly with a capability that has very many (hundreds of thousands); the cost is per request, bounded by the route concurrency cap, and there is no `total`, no offset and no per-capability list rate. The expected per-capability counts are not measured; revisit with measurements and add an index (a migration) if a deployment shows the cost. A deployment that lists often should keep its capability's task count in check through retention. |
| new | **Lists show moving state and unverified text (task listing).** A list is not a snapshot: a task can change status between pages, and an overdue running task reads `timed_out` on the capability's own read and list but `running` with a past deadline on the admin list (the UI marks it overdue). The admin routes have no concurrency pool, only the operator-only grant, a 30 s request timeout and the UI's polling bounds (a visible tab: 10 s list, 5 s detail, back off to 60 s after three failures). The admin list still shows the scrubbed row of an erased user (labelled in the UI). Progress notes, descriptions, previews and reason codes are text a capability, a tool, the model or a user wrote: the UI shows them as text with control and bidirectional characters replaced and clamps them; the CLI prints JSON, in which control characters are escaped but bidirectional characters are not. |

## 7. Compatibility

- **Gateway.** A new route; the read is unchanged. An older coordinator answers `404` to `GET /v1/tasks`.
- **Admin.** Two new optional parameters on a `may-change` surface; no existing answer changes.
- **SDK.** Additive; a `match` on `GatewayError` already needs a wildcard arm. `TaskDelegation` and `AgentRuns` behave as before.
- **CLI.** One new flag and one new subcommand; existing invocations and output are unchanged.
- **UI.** Needs the core of this change for the filters; the tab is absent for a user without `admin:tasks`, so nothing changes for anyone else.
- **Schema.** None.

## 8. Tests

### 8.1 Unit

- `crates/coordinator/src/gateway/task_state.rs`: `list_query_table` (every fault of 4.1 with its exact text and the first-fault order; a repeated key; unknown keys such as `capability=x`, `user=x`, `since=x`; defaults and bounds of `limit`; a cursor that is encoded and decoded again, and a forged one); `item_is_the_read_object` (the member set equals the read's; no `cancelled_by`, `cancel_reason`, id, description); `item_vocabulary_is_closed` (a value outside the lists reads `other` / `system`); `status_clause_table` (each filter value to its fixed clause; an overdue row's effective status in Rust equals the clause's meaning).
- `crates/store/src/task.rs`: `not_erased_predicate_is_one_constant`; a source scan that `own_list` uses it (with a positive control: a synthetic source that omits it) and that `list_tasks_admin` does not.
- `crates/coordinator/src/admin/task_routes.rs`: `list_filter_validation_table` (`capability` and `source`, their codes, `conflicting_parameters` for `capability` with `source=job`).
- `crates/capability-sdk/src/gateway.rs` (with a local test server): `get_maps_the_read_and_tolerates_unknown_members`; `get_maps_an_empty_404_to_not_found` (and a 404 with a body stays `Refused`); `extend_maps_both_invalid_deadline_messages_to_one_variant_carrying_the_message`; `extend_maps_409_task_not_running_to_task_ended`; `list_encodes_the_query_and_passes_the_cursor_back`; `the_token_is_sent_in_the_header_and_never_in_an_error`; `delegation_and_agent_runs_error_mapping_is_unchanged` (a plain empty `404`, a `409 task_not_running`, a `401 task_ended` and a `429` map for `TaskDelegation` and `AgentRuns` exactly as before this change, so the `NotFound` mapping is confined to `Tasks`).
- `crates/coordinator/src/bin/kubeclaw-admin.rs`: `task_list_sends_the_capability_key`; `tree_prints_the_route_answer_as_json`.
- The approval UI (Node unit tests): `tasks-format.js` (relative deadline text, the overdue rule, clamping with "Show more"), `sanitize.js` (every C0 and C1 control, each of U+202A to U+202E and U+2066 to U+2069 replaced by U+FFFD, the line feed kept in a block, ordinary and combining text untouched), `tasks-merge.js` (merge by id keeps order, never drops a row, new rows on top), `poll-policy.js` (10 s list, 5 s detail, hidden stops, three failures back off to 60 s, one success restores), the filter-to-query builder, the fragment parser.
- The approval UI (Rust): the BFF's query whitelist (each key, bad values, dropped keys, `limit` bounds), `:id` validation, `permissions` for `can_read_tasks` and `can_read_agent_runs` (`admin:*`, `admin:tasks` read, `admin:tasks` admin implies read, `admin:tools` only).

### 8.2 Integration (real Postgres)

- `crates/coordinator/tests/task_list_gateway.rs`: `a_capability_lists_only_its_own_tasks` (two capabilities with tasks, one external id in both, a Job and an agent row named like the first capability: the first lists only its own; the second lists its own; control: the second's list does not change when the first's rows change); `a_capability_with_no_tasks_gets_an_empty_page`; `paging_walks_every_task_once_newest_first` (more rows than a page, equal `created_at` ties broken by id, rows inserted between pages are not repeated, a changed status does not skip or repeat); `status_filters_use_the_effective_status` (a running row past its deadline is listed under `timed_out` and not under `running`; the sweep then writes it and the lists do not change; completed, failed and cancelled each; the read and the list agree for every row of a mixed fixture); `erased_rows_are_never_listed` (a principal erase, a self erase marker and the `erased:principal` conversation: gone from the list, the read still answers `404`; control: the same capability's tasks of a different user are still listed); `the_item_never_carries_internal_fields` (key set equality against a fixed list); `refusals_match_the_read` (no token, a turn token, a delegation, no `uses.tasks`, a disabled principal, a revoked token; the concurrency cap answers `429` with `Retry-After`); `query_errors_come_after_auth_and_use_the_fixed_texts`; `a_cursor_from_one_capability_lists_only_the_replayers_rows`; `no_audit_row_is_written_by_a_list`; `the_list_works_from_a_second_coordinator` (two gateway states on one database: a task created through one is listed by the other at once); `a_large_capability_pages_correctly` (a few thousand rows of one capability and a few of another: every page is complete and ordered; no timing assertion).
- `crates/store/tests/task_list_erased.rs`: the not-erased predicate agrees with `cap_notice::erased_markers` for every marker combination (table-driven over `cancelled_by` and `conversation_ref` values including `null`).
- `crates/coordinator/tests/admin_tasks.rs` (extended): `capability_filter_lists_only_capability_started_tasks_of_that_name` (a profile named like the capability is not listed); `source_filter`; `status_filter_is_still_the_stored_status`; `conflicting_parameters_and_invalid_codes`; `erased_tasks_are_still_listed_by_the_admin_list` (the behaviour is unchanged, pinned); the traffic of these tests is validated against the OpenAPI document.
- `crates/coordinator/tests/admin_task_tree.rs` (unchanged route): a case that the tree of a task listed by the new filters is the same object (guards the CLI and UI contract).
- `crates/capability-sdk/tests/gateway.rs` (extended): the SDK `Tasks` against the real gateway router on a test database (get, extend, list through two pages, `NotFound` for a foreign id, `InvalidDeadline`, `TaskEnded` after a cancel).
- `crates/coordinator/tests/docs_openapi.rs` and `docs_error_codes.rs` pick up the new parameters; the gateway route-table test lists `("tasks", "GET", "/v1/tasks")`.

### 8.3 Cluster e2e (the e2e profile, Envoy data plane; compile-checked where it is written, run on the cluster only)

- `e2e/tests/task_state.rs` (extended; the harness plays the engine worker of the echo capability with the CLI-minted service token and reaches the gateway through the broker's gateway route, so the list crosses the data plane): `a_capability_lists_its_running_tasks_after_a_restart` (two tasks are created through chat turns; the worker lists `status=running` and sees both; one is cancelled by the user and moves to `status=cancelled`; a page of `limit=1` returns a `next_cursor` that yields the other); `the_list_never_shows_another_capabilitys_task` (a task of a second capability in the same conversation is absent); `a_listed_task_can_be_read_and_extended` (the id from the list is read, extended, and the list shows the new `deadline_at`).
- `e2e/tests/task_state.rs`: `the_cli_prints_the_tree_and_the_capability_filtered_list` (`kubeclaw-admin task list --capability echo --status running`; `task tree <id>` shows the child run and its progress note; control: a user without `admin:agent_runs` read gets core's `403` message).
- `e2e/tests/docs_task_listing.rs` (no cluster, listed in `e2e/gate/no-cluster.txt`): see 8.4.
- The approval UI repository: `deploy/e2e-cluster/smoke.sh` gains one read-only step (`GET /api/tasks?limit=1` as an operator returns `200`, as a user without the grant `403`); it does not mutate the cluster.

### 8.4 Docs tests and the pins that move

New `e2e/tests/docs_task_listing.rs`: the author guide's `### List your tasks` (route, filters, the answer shape, the no-`404` sentence, the two `invalid_deadline` messages), ADMIN-API's parameters, INSTALL's bullet, the CHANGELOG entries, the two accepted risks (by structure, with the numbers read from the file), DOC-TESTS and the gate files; the bad-request texts of 4.1 compared with the source constants; the words and identifiers public docs avoid over the new text; no requirement id in a shipped document. Pins that move (find them with `grep -n 'highest_risk\|unexpected risk' e2e/tests/*.rs` before editing): the tests that name the highest accepted risk, and the OpenAPI document.

### 8.5 The approval UI's own suites

- `crates/kca-fake`: `GET /admin/tasks` (`capability` and `source`, stored status, keyset paging, scrubbed erased rows included), `GET /admin/tasks/:id`, `GET /admin/tasks/:id/tree`, the grant model (`admin:tasks` read; the tree also `admin:agent_runs` read; `403` bodies in core's shape), and hostile fixtures; `crates/kca-fake/tests/contract.rs` pins each route's shape against the core spec's examples.
- `crates/kc-approval-ui/tests`: the BFF routes against the fake (whitelist and validation, pass-through of core's errors, `can_read_tasks` in `/api/me`, the tab hidden path, no logging of queries).
- `e2e/tests/tasks.spec.js` (Playwright, fake backend): the tab appears only with the grant; the default list is capability tasks; each filter reloads; "Load more" and the 500-row stop; **overdue**: a running row past its deadline shows the marker and its tooltip, a running row inside its deadline does not; **erased**: a scrubbed row is labelled erased and shows no description; polling merges a changed status and a new row without losing loaded rows; a hidden tab makes no request (the test sets `visibilityState` and counts requests); three failures back off and show the notice, a success restores; the detail shows the tree, the truncated banner, the missing-grant text, the "withheld by core" fields and the parent link; **hostile text**: a progress note, an external id, a description and a reason containing `<img src=x onerror=...>`, `javascript:` text, control characters and a right-to-left override render as inert text (no element created, no handler run, U+FFFD in place of the control and override characters), and the clamp with "Show more" works.
- `e2e/unit/*.test.js`: the formatters, sanitiser, merge and poll policy (8.1). `cargo test --workspace` and the Playwright `fake` project are the gate; the real-cluster smoke is opt-in as before.

## 9. Out of scope and open items

- A list of a user's own tasks for the user (the model has `kubeclaw/list_tasks`; no user route lists tasks) and the matching UI view for people without `admin:tasks`.
- Cancel and extend from the UI or the CLI (`task cancel` exists; extend stays a capability's act).
- A task event stream, and activity that survives a restart.
- Filters on the capability list by creation time, external-id prefix or `end_reason`; `created_at` on the read and on items; a `total`; a `fields=` selector. Each is additive later. On the admin list: `since`, `until` and `root` filters.
- A text outline for `task tree`.
- An index `(capability, created_at DESC, id DESC) WHERE source = 'capability'` and a retention rule for old capability rows, once measurements show the cost of 6.3; both need a migration, and a plain `CREATE INDEX` blocks writes to `task` while it builds.
- A concurrency cap on the admin listener (it has none; this change does not add one): operator tabs are unbounded on the admin side beyond the polling rules.
- The cost of paging a capability's rows without a creation-time index is unmeasured.
- During a rolling upgrade an older replica answers `GET /v1/tasks` with `404`, which the SDK reports as `NotFound`.
- The tree of a tree: the route returns one level; the UI walks deeper by following a child.
- A `Tasks::list_all` helper in the SDK that follows cursors (a loop of five lines in the guide).

## 10. Rollout

- One release, no migration. A replica that predates the change serves no `GET /v1/tasks` (`404`), so a capability that calls the list during a rolling upgrade can see a `404` from some replicas, which the SDK reports as `NotFound`; finish the upgrade before relying on it.
- Merge order: this change touches `task_state.rs`, `task_routes.rs`, the gateway route tables and the shared documents (INSTALL, PROJECT-STATE, CHANGELOG, DOC-TESTS, the gate files, the accepted-risk numbers) that other changes also edit; whichever merges second rebases and takes the next free risk numbers. The approval UI change lands after the core change (it needs the filters) and states the core version it requires.
- Implementation order, each step compiling and gated on its own: (1) the store: the not-erased predicate, `own_list`, the admin filters, with their integration tests; (2) the gateway route, metrics and route tables; (3) the admin parameters, code description and OpenAPI; (4) the SDK `Tasks` client; (5) the CLI; (6) docs, risks, CHANGELOG, DOC-TESTS, gate files and the docs test with the pins that move; (7) the cluster cases; (8) in the approval UI repository: the fake, the BFF routes, the page, its tests and documents.
