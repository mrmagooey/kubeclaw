# v2 task listing: capabilities and operators list tasks; the SDK, the admin CLI and the approval UI follow

Status: design. Paths are relative to the repository root unless a section says it is about the approval UI repository. It adds one capability gateway route (`GET /v1/tasks`), one member on the existing read (`created_at`), five filters and one behaviour change on `GET /admin/tasks`, one index (one migration), a `Tasks` client in the capability SDK, a `task tree` command and new filters on `kubeclaw-admin task list`, and a read-only Tasks tab in the approval UI. It touches `crates/coordinator/src/gateway/` (`task_state.rs`, `mod.rs`, `metrics.rs`, `forward_step.rs`), `crates/store/src/task.rs`, `crates/store/migrations/`, `crates/coordinator/src/admin/task_routes.rs` (with `codes.rs` and the OpenAPI declarations), `crates/capability-sdk/`, `crates/coordinator/src/bin/kubeclaw-admin.rs` and the docs. It adds no environment variable, no RBAC rule, no network rule, no chart value and no wire message. It builds on `docs/specs/2026-12-26-v2-task-state-and-visibility.md` (the read, the extend route, the admin task views and the tree), which left the list, the SDK methods, the tree command and the UI page out on purpose.

## 1. Context and request

A capability that restarts can read one task it knows the id of, but it cannot ask "which of my tasks are still running" without having stored every id itself. An operator can list tasks but cannot narrow to one capability, to capability-started tasks, to root tasks or to a time range, and cannot see a task tree without calling two routes by hand. The SDK has no client for the read or the extend route, so every capability re-implements them, including the empty `404`. The admin CLI prints no tree. The approval UI has no view of tasks at all.

The work, in four parts:

- **Core (L):** `GET /v1/tasks`, a capability's own tasks, newest first, filterable by effective status and creation time; filters on `GET /admin/tasks`; one index.
- **SDK (K):** `Tasks::{get, extend, list}` with typed errors.
- **CLI (C):** filters on `task list`, and `task tree`.
- **UI (U):** a Tasks tab with a list and a tree view for people who hold `admin:tasks`.

Not part of this change: section 9.

## 2. Facts the design rests on (verified in the tree)

- **The gateway task routes.** `crates/coordinator/src/gateway/mod.rs` registers `GET /v1/tasks/:external_id`, `POST /v1/tasks/:external_id/{extend,complete,delegation,progress}` and the Job routes under `/v1/tasks/self/`. Each handler runs `take_pre_auth`, `authenticate`, `take_route(Pool::Other, ..)`, `check_kind_and_via` (service mode, depth 1, `via` = `capability:<name>`) and `admit_caller` (`uses.tasks` declared, else `403 not_declared`). The read answers `{external_id, status, deadline_at, ended_at, end_reason, actor}` with `Cache-Control: no-store`; an unknown id, another capability's id, a Job's id and an erased row all answer one empty `404` (`task_state.rs`, `tasks.rs` `not_found`). There is no route at the bare path `/v1/tasks`; the `:external_id` segment cannot be empty, so the new route collides with nothing.
- **The read's state.** `store::task::own_view` selects the capability's own row (`source = 'capability' AND capability = $1`) and computes `overdue` as `status = 'running' AND deadline_at <= now()` on the database clock; `task_state::state_view` maps a row to `status`, `ended_at`, `end_reason` and `actor` in a closed vocabulary and answers `None` for an erased row (`cap_notice::erased_markers`: `cancelled_by` is `system:principal_erased` or starts with `self:`, or `conversation_ref` is `erased:principal`). A running row past its deadline reads `timed_out` with `ended_at: null`.
- **The one gateway list.** `GET /v1/agent-runs` (`agent_runs_bg.rs`) takes `status`, `limit` (`1..=500`, default 100) and `cursor` from the query string through `query_pairs` (an unknown or repeated key is the fixed text `invalid_request_error: the query string is not valid`), pages by the keyset `(created_at, id)` descending with `admin::pagination::{Page, ts_id_key, parse_ts_id, decode_cursor}` and answers `{"items": [...], "next_cursor": <string|null>}`. Its errors are the fixed texts `invalid_request_error: status must be a run status`, `... limit must be an integer from 1 to 500` and `... the cursor is not valid`.
- **The admin list.** `GET /admin/tasks[?user=&status=&parent_task=&limit=&cursor=]` (`admin/task_routes.rs`, grant `admin:tasks`, `Page` with `limit` `1..=500` default 100) returns every source's rows (`capability`, `job`, `agent`) newest first with the stored `status`; the `capability` column of an `agent` row holds the run's profile name. `GET /admin/tasks/:id/tree` needs `admin:tasks` and `admin:agent_runs` (read) and answers the task, up to 256 direct children and `truncated`. Existing codes: `invalid_status`, `invalid_id`, `invalid_capability`, `invalid_since`, `invalid_until`, `invalid_source`, `conflicting_parameters`. `/admin/*` is `may-change`, `/v1/*` is additive-only (`docs/API-COMPATIBILITY.md`); the capability gateway has its own contract in the capability author guide.
- **Rows and indexes.** A capability row is never deleted (the unique index `task_capability_external_id_idx` on `(capability, external_key)` keeps ids from being reused), so the table only grows. The indexes that exist on `task` are that one, `task_conversation_idx`, `task_running_deadline_idx` (`deadline_at` where `status = 'running'`), `task_principal_running_idx`, `task_parent_idx` and a few partial ones for sweeps; none orders a capability's rows by creation time. The highest migration is `0129`.
- **The SDK.** `crates/capability-sdk/src/gateway.rs` (feature `gateway`) has `TaskDelegation` (mints a delegation with the capability's service token, sent in `x-kubeclaw-delegation`) and `AgentRuns`. `GatewayError` is `#[non_exhaustive]`: `TaskEnded` (`409 task_not_running` or `401 task_ended`), `Refused {status, code, message}`, `RateLimited {code, retry_after}`, `Transport`. An empty `404` reads as `Refused {404, "", ""}` today. Response views are plain structs of `String`, `Option<String>` and numbers.
- **The CLI.** `kubeclaw-admin task list|get|cancel` print the API's JSON through `render_manifest_json`; `list_all` follows `next_cursor`; `sanitize_terminal` strips control and bidirectional characters from a string for the terminal. No command prints a tree.
- **The UI.** The approval UI is an axum backend-for-frontend that holds each user's session token server-side and a vanilla-JS page that builds every node with `createElement` and `textContent`. The Tools tab is shown when the session object's `permissions` allow `read` on `admin:tools` (`can_read_tools` from `/api/me`); its BFF routes forward a whitelist of query keys and a `limit` of `1..=200`. The coordinator has no task event stream (the activity hub is in memory). `kca-fake` is the contract fake of the coordinator's admin API; it has a contract test file, Playwright specs and Node unit tests sit beside it.

## 3. Requirements

| # | Area | Requirement |
|---|---|---|
| TL1 | Defaults | No environment variable, RBAC rule, network rule, chart value, wire message or new route outside section 4. One migration, the index of TL9 (the highest migration is `0129`; use the next free number at implementation). Behaviour that changes for an existing install: `GET /admin/tasks` no longer lists a task whose user was erased (TL8); the read gains a `created_at` member (TL3). Everything else is additive. |
| TL2 | Route | `GET /v1/tasks[?status=&since=&until=&limit=&cursor=]` on the capability gateway: the caller's own capability tasks, newest first. Authentication, the `uses.tasks` check and the route concurrency cap are those of `GET /v1/tasks/:external_id` (section 4.1). |
| TL3 | Item | An item is exactly the read's object plus `created_at` (RFC 3339, the form of `deadline_at`): `{external_id, status, created_at, deadline_at, ended_at, end_reason, actor}`. It is built by the one function that builds the read (`state_view`), so an item and a read of the same row never differ. The read gains `created_at` (additive). Neither carries `cancelled_by`, `cancel_reason`, the description, the result, the progress note or any internal id. |
| TL4 | Scope | The capability is the one `admit_caller` verified from the service token; `source = 'capability'` is fixed. No parameter names a capability, a user, a task id or an internal id; any key outside `status`, `since`, `until`, `limit`, `cursor` is the `400` query text. Another capability's task, a Job's task and an agent run's task are never listed, and a capability with no tasks gets `200 {"items": [], "next_cursor": null}`. |
| TL5 | Filters | `status` is one of `running`, `completed`, `failed`, `cancelled`, `timed_out`, matched on the EFFECTIVE status of the read (section 4.2). `since` and `until` are RFC 3339 instants bounding `created_at` (`>= since`, `< until`); `since` later than `until` is a valid empty range. Each parameter may appear once. |
| TL6 | Paging | Order `created_at DESC, id DESC`; opaque keyset `cursor`; `limit` `1..=500`, default 100; the answer `{"items": [...], "next_cursor": <string|null>}` with `Cache-Control: no-store`. Paging is not a snapshot: a row can leave a `status` filter between two pages (it is never skipped or repeated because of that), a new row appears only on a fresh first page. There is no `total`. |
| TL7 | Errors | Exact texts of section 4.1. A malformed query is a `400` after authentication and the `uses.tasks` check, never before. There is no `404` on this route. |
| TL8 | Erasure | A row for which `erased_markers` is true is never listed, by the gateway list and by `GET /admin/tasks`: one SQL predicate (section 4.2) serves both, a test pins it equal to the Rust function. By-id admin reads and the tree are unchanged. |
| TL9 | Index | Migration: `CREATE INDEX task_capability_created_idx ON task (capability, created_at DESC, id DESC) WHERE source = 'capability'`. It makes a capability's page an index range scan in the sort order instead of a sort of all its rows. No other schema change. |
| TL10 | Limits and audit | The route takes the `Pool::Other` permit like the read (`429 concurrency_cap` with `Retry-After` when the pool is full). One statement, at most 501 rows read, no lock, no transaction. No audit row for a list (a read of one's own task writes none either) and no probe limiter (a list has no `404`). The route is named `tasks` / `GET /v1/tasks` in the metrics route table and in `forward_step`'s route list. |
| TL11 | HA | Active/active: a list is one read of Postgres through the primary pool; no cache, no per-replica state. A task created through any replica is listed at once. |
| TL12 | Admin list | `GET /admin/tasks` gains `capability=<name>`, `source=capability|job|agent`, `since=`, `until=` and `root=true|false` (section 4.3). The `status` filter keeps the stored status. Order, paging, the object and the grant (`admin:tasks`, read) are unchanged. |
| TL13 | SDK | `kubeclaw_capability_sdk::gateway::Tasks` with `new`, `set_service_token`, `get`, `extend` and `list`; views `TaskState`, `TaskPage`, `ListTasks`; two new `GatewayError` variants, `NotFound` and `InvalidDeadline`, produced only by `Tasks` (section 4.5). Additive; feature `gateway`; no new dependency. |
| TL14 | CLI | `kubeclaw-admin task list` gains `--capability`, `--source`, `--parent-task`, `--root`, `--since`, `--until`; `kubeclaw-admin task tree <id> [--text]` (section 4.6). Both need the grants the routes need. |
| TL15 | UI | A read-only Tasks tab in the approval UI, shown to a user whose grants allow `read` on `admin:tasks`, with a filterable list and a tree view, polling refresh and text-only rendering of every server string (section 5). |
| TL16 | Docs and risks | Section 6: the author guide, ADMIN-API, INSTALL, CLI help, the regenerated OpenAPI document, CHANGELOG, PROJECT-STATE, DOC-TESTS and the gate files, and the UI's own documents. Requirement ids appear only in this spec and in the docs test. |
| TL17 | Tests | Section 8: each guard with a control; unit, Postgres integration and cluster e2e (the cluster runs the Envoy data plane), plus the UI's own suites. |
| TL18 | Out of scope | Section 9. |

Coverage of the design: the route and its scope (TL2 to TL7); erasure, index, limits, HA (TL8 to TL11); the operator list (TL12); the clients (TL13 to TL15); docs and tests (TL16, TL17).

## 4. Design

### 4.1 `GET /v1/tasks`

Order of work, the order of the read: `take_pre_auth`; `authenticate` (a bad or missing token is the same `401`/`403` as on the read); `take_route(Pool::Other)`; `check_kind_and_via` (`403 wrong_kind` for a turn token or a task delegation); `admit_caller` (`403 not_declared` without `uses.tasks`, `principal_disabled`, `token_revoked`); then the query is parsed, then the store is read. A body is not read.

Answer, `200` with `Cache-Control: no-store`:

```
{"items": [
   {"external_id": "scan-0002", "status": "running", "created_at": "2026-12-27T09:00:00+00:00",
    "deadline_at": "2026-12-27T10:00:00+00:00", "ended_at": null, "end_reason": null, "actor": null},
   {"external_id": "scan-0001", "status": "cancelled", "created_at": "2026-12-27T08:00:00+00:00",
    "deadline_at": "2026-12-27T09:00:00+00:00", "ended_at": "2026-12-27T08:30:00+00:00",
    "end_reason": "cancelled", "actor": "user"}],
 "next_cursor": null}
```

Member rules are those of the read (the closed `end_reason` and `actor` vocabularies of the author guide, the unknown-value rule, `ended_at: null` for an overdue running row). `end_reason` and `actor` are passed through the same closed-vocabulary guard the read uses, so a value outside the lists reads `other` / `system`.

Refusals, all `400` with the gateway's usual envelope (`<code>: <text>`), in this order, the first fault wins:

| Fault | Text |
|---|---|
| a key outside the five, a repeated key, or a malformed query string | `invalid_request_error: the query string is not valid` |
| `status` not one of the five | `invalid_request_error: status must be a task status` |
| `since` not an RFC 3339 instant | `invalid_request_error: since must be an RFC 3339 time` |
| `until` not an RFC 3339 instant | `invalid_request_error: until must be an RFC 3339 time` |
| `limit` not an integer `1..=500` | `invalid_request_error: limit must be an integer from 1 to 500` |
| `cursor` not a cursor this route issued | `invalid_request_error: the cursor is not valid` |

The cursor is the keyset position of the last item (`ts_id_key(created_at, id)`) and is not tied to the filters of the request that issued it; a cursor reused with other filters is valid and pages those filters from that position. Offsets in `since` and `until` must be URL-encoded by the client (`+` as `%2B`); `Z` needs none.

Other answers are the read's: `401`, `403 wrong_kind | not_declared | principal_disabled | token_revoked`, `429 concurrency_cap`, `5xx`. A capability that does not exist in the registry gets the read's `via_unknown` refusal.

### 4.2 The store query

`kubeclaw_store::task::own_list(pool, capability, filter, after, limit) -> Vec<OwnTaskView>` (the type of the read, now carrying `created_at`, which it already holds). One statement:

```sql
SELECT id, external_id, status, (status = 'running' AND deadline_at <= now()) AS overdue,
       created_at, deadline_at, ended_at, cancel_reason, cancelled_by, conversation_ref
FROM task
WHERE source = 'capability' AND capability = $1
  AND <not_erased>
  AND ($2::timestamptz IS NULL OR created_at >= $2)
  AND ($3::timestamptz IS NULL OR created_at <  $3)
  AND ($4::timestamptz IS NULL OR (created_at, id) < ($4, $5::uuid))
  AND <status clause>
ORDER BY created_at DESC, id DESC
LIMIT $6                      -- limit + 1
```

The status clause, by the filter's value (effective status, the rule of the read; `now()` is the database clock):

| `status=` | Clause |
|---|---|
| (absent) | none |
| `running` | `status = 'running' AND deadline_at > now()` |
| `timed_out` | `status = 'timed_out' OR (status = 'running' AND deadline_at <= now())` |
| `completed`, `failed`, `cancelled` | `status = '<value>'` |

`<not_erased>` is `NOT (coalesce(cancelled_by = 'system:principal_erased' OR left(cancelled_by, 5) = 'self:', false) OR conversation_ref = 'erased:principal')`, defined once as a constant in the store and used by `own_list` and `list_tasks_admin`. The handler still maps every row through `state_view` and would drop an erased one it somehow received (defence in depth; the page is then short, which a test shows cannot happen for rows the predicate admits). `$1` is the verified capability name, bound, never built into the text. `$2` to `$5` are bound; the status clause is chosen from a closed set of fixed strings.

The plan: the partial index of TL9 serves `source = 'capability' AND capability = $1` in the order of the `ORDER BY`; a `status=running` page is served by the existing running-deadline index (the running set is small) and the planner may prefer it; a status other than running filters inside the index scan, so a page of a rare status in a capability with very many rows can read many index entries before it fills (section 9). A `since`/`until` range is a range on the same index.

### 4.3 The admin list

`GET /admin/tasks` takes five more query parameters, parsed in this order after the existing `limit`/`cursor` and `status`, before the user lookup:

| Parameter | Meaning | Refusal |
|---|---|---|
| `source` | `capability`, `job` or `agent`: only rows of that `task.source` | `400 invalid_source` (field `source`); the code's description now reads "an unknown usage, egress event or task source" |
| `capability` | only the tasks the named capability started; it implies `source = 'capability'` | `400 invalid_capability` for a value that is not a capability name; `400 conflicting_parameters` with `source=job` or `source=agent`. An unknown but well-formed name is an empty page, not a `404` |
| `since`, `until` | `created_at >= since`, `created_at < until` | `400 invalid_since`, `400 invalid_until` (the codes the audit routes use) |
| `root` | `true`: only rows with no parent task; `false`: only children | `400 invalid_root` (new, `` `root` is not true or false ``); `400 conflicting_parameters` together with `parent_task` |

A request with `capability` therefore reads `source = 'capability' AND capability = $n` and uses the new index. `GET /admin/tasks` keeps listing the stored status: an overdue running row the sweep has not yet written reads `running`, with a `deadline_at` in the past, as today. Rows for which `<not_erased>` is false are not listed (TL8). The OpenAPI declaration of the route lists the new parameters and codes; the new code `invalid_root` is registered in `admin/codes.rs`.

### 4.4 The read's `created_at`

`state_view`'s caller adds `"created_at": view.created_at.to_rfc3339()` to the read's object, so the read and an item are one function's output (TL3). It is an additive member of a documented object; a client that ignores unknown members is unaffected (the author guide already tells capabilities to).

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
#[non_exhaustive] pub struct TaskState { pub external_id: String, pub status: String, pub created_at: String,
    pub deadline_at: String, pub ended_at: Option<String>, pub end_reason: Option<String>, pub actor: Option<String> }
impl TaskState { pub fn is_running(&self) -> bool; pub fn is_over(&self) -> bool }   // status string only
#[non_exhaustive] #[derive(Default)] pub struct ListTasks { pub status: Option<String>, pub since: Option<String>,
    pub until: Option<String>, pub limit: Option<u32>, pub cursor: Option<String> }
#[non_exhaustive] pub struct TaskPage { pub items: Vec<TaskState>, pub next_cursor: Option<String> }
```

- **Auth.** The service token goes in `x-kubeclaw-delegation` as `TaskDelegation::mint` sends it (marked sensitive); `external_id` is percent-encoded with the module's `segment`; the query is built with `reqwest`'s encoder, so `+` and `:` in a time are safe. `created_at` is optional in `TaskState`'s parse (`#[serde(default)]` equivalent: an older gateway that sends none yields an empty string), so a new SDK works against an older coordinator for `get` and `extend`; `list` against a coordinator that lacks the route gets that coordinator's own `404`, which reads as `NotFound` too (the caller cannot tell a missing route from a missing task, so upgrade the coordinator first).
- **Errors.** `Tasks` post-processes the shared `refusal`: an empty-bodied `404` is `GatewayError::NotFound` ("the task is not yours, does not exist, or was erased: indistinguishable on purpose"); `400 invalid_deadline` is `GatewayError::InvalidDeadline(message)`; `409 task_not_running` and `401 task_ended` stay `TaskEnded` (final: stop); `429` stays `RateLimited` (`concurrency_cap` clears quickly: retry after `retry_after`); everything else stays `Refused` or `Transport`. `TaskDelegation` and `AgentRuns` are not changed, so an existing `match` on `Refused {status: 404, ..}` for them keeps working; a `match` on `GatewayError` already needs a wildcard arm (`#[non_exhaustive]`).
- **Not done by the client.** No retry, no pagination loop (the caller loops on `next_cursor`; the example shows it), no caching, no interpretation of `end_reason` beyond the two helpers.
- **Versioning.** The new items are additive in the crate's next minor release (the workspace version); no feature flag; `#[non_exhaustive]` on the new structs and the existing enum lets later members and variants be added. The crate README and the table in `lib.rs` gain the `Tasks` row; the CHANGELOG has an "SDK" entry. The crate's compatibility statement in the README is unchanged: a client tolerates unknown members and unknown vocabulary values, which is why the views keep `status`, `end_reason` and `actor` as strings.

### 4.6 The CLI

`kubeclaw-admin task list [--user <name>] [--status <s>] [--capability <name>] [--source capability|job|agent] [--parent-task <uuid>] [--root[=true|false]] [--since <RFC 3339>] [--until <RFC 3339>]` sends the matching query keys (a bare `--root` is `root=true`; `--root=false` sends `false`), follows `next_cursor` as `list_all` does (honouring the global `--limit`), and prints the items as JSON, as today. A refusal prints core's `message` and `code` as for every admin command.

`kubeclaw-admin task tree <id> [--text]` calls `GET /admin/tasks/<id>/tree`. Without `--text` it prints the answer as JSON. With `--text` it prints an indented outline, one line per node, the root first and its children oldest first, then a last line when `truncated` is true:

```
task 6f1d...  scan-0002 [capability scanner]  running  deadline 2026-12-27T10:00:00Z  progress "indexing 3 of 12" (2026-12-27T09:14:02Z)
  agent_run worker  running  created 2026-12-27T09:02:11Z  progress "reading a.txt"
  tool_call fetch   completed  created 2026-12-27T09:03:00Z  ended 2026-12-27T09:03:04Z
  agent_run worker  cancelled (cancel_reason: parent_ended)  created ...  ended ...
(more children exist; the tree shows the first 256)
```

Every string that came from the server (a capability name, an external id, a profile, a progress note, a `cancel_reason`, a username) goes through `sanitize_terminal` and is cut at 200 characters with an ellipsis; times are printed as the server sent them; a direct tool call's node has no progress (the server omits it) and prints none. Both grants are needed (`admin:tasks` and `admin:agent_runs`, read): without the second the command prints core's `403` message. The text form is for people; its layout is not part of any compatibility promise, the JSON is as stable as the route.

### 4.7 Checks made while writing this spec

- **No leak across capabilities.** The only value that selects rows is the capability name from the verified identity, bound as `$1`; the query's other inputs are timestamps, a cursor position, a status chosen from a closed set and a limit. Two capabilities may hold the same external id (the unique index is per capability); a list of one never shows the other's. A task of an erased user is excluded by the same predicate that makes the read answer `404`, so listing cannot reveal what the read hides.
- **List and read agree.** Both use `state_view` and the same `overdue` expression; a filter on `running` excludes exactly the rows the read would call `timed_out`.
- **Why `source = 'capability'` is in the index.** A Job's or an agent run's row carries its tool or profile name in `capability`; the partial index excludes them, so the index stays small and a capability named like a profile cannot be confused with it. The admin `capability=` filter pins the source for the same reason.
- **Cost.** `limit` is capped at 500 and the statement reads at most 501 index entries plus the rows it filters out; the route shares the `Pool::Other` permits with the task routes, so it cannot starve the others beyond the pool's own size.
- **The cursor is not a secret.** It holds a creation time and a task id of the caller's own capability; a cursor from another capability's list, replayed, is only a position and lists the replayer's own rows from there.

## 5. The approval UI (the kc-approval-ui repository)

A new tab, **Tasks**, in the approval UI. It is read-only, goes through the coordinator's admin API with the signed-in user's own session, and adds no authorization of its own: core's grants decide (`admin:tasks` read for the list and one task; `admin:agent_runs` read as well for the children).

### 5.1 Visibility and routes

- **Tab.** `/api/me` gains `can_read_tasks` and `can_read_agent_runs` (`Option<bool>`, computed from the session object's `permissions` by the existing `permissions::allows`, with the fallback probe the Tools tab uses when the list is absent: one `GET /admin/tasks?limit=1`, whose `403` means no). The tab is hidden unless `can_read_tasks` is true; a link to `#task=<id>` or `#tasks` without it lands on Pending with "You do not have access to tasks." Nothing else on the page changes.
- **Browser routes.** `GET /api/tasks` (list), `GET /api/tasks/:id` (one task) and `GET /api/tasks/:id/tree`. The BFF validates and forwards a whitelist: `status` (the five), `source` (`capability|job|agent`), `capability` (a capability name), `user` (a username), `parent_task` (UUID), `root` (`true|false`), `since`, `until` (RFC 3339, at most 40 characters), `limit` (`1..=200`; default 50), `cursor` (`[A-Za-z0-9_-]{1,512}`, as the Tools list). A bad value is the BFF's own `400 invalid_<name>` with `field`, before any upstream call; every other key is dropped. `:id` must be a UUID, else the BFF's `404 not_found`. Core's answers pass through the same error whitelist as the other routes (`{code, message, field?}`); a `403` from the tree route is passed through so the page can say which grant is missing. Bodies and queries are never logged.
- **Compatibility.** The tab needs a core that has the filters of section 4.3 (the README names the version). An older core answers `400 unknown_parameter` for a filter it does not know; the page shows core's message and the unfiltered list keeps working. There is no fallback mode.

### 5.2 The list

- **Default view.** `source=capability`, newest first, 50 per page, "Load more" follows `next_cursor` (at most 500 rows are kept; past that the page says so and offers a narrower filter). Filters: status (any, running, completed, failed, cancelled, timed out), capability (text), user (text), source (capability tasks, tool jobs, agent runs, all), "root tasks only" (a checkbox), created (any, last hour, last 24 hours, last 7 days; the page computes `since` from its clock). Changing a filter reloads from the top; the filters are kept in the URL fragment (`#tasks?status=running&capability=scanner`).
- **Columns.** Status (a badge; a running row whose `deadline_at` is already past shows "past deadline", because core's list reports the stored status until its sweep writes the row), capability, external id (for a task with a parent, the parent's external id beneath it), user, created, deadline ("in 2 h 5 m" or "2 h ago", the full time in a tooltip), ended, and a one-line progress note (clamped, with its age). A direct tool call's task shows "withheld by core" where core omits the description and progress.
- **Refresh.** While the tab is open and the document is visible, page 1 is re-read every 10 s and merged by `id` into the loaded rows (updated in place, new ones inserted at the top, nothing is dropped); rows from "Load more" are refreshed by the manual **Refresh** button, which reloads the loaded pages in order from the top (at most 5 pages). Polling stops when the tab is hidden or another tab is selected and resumes with an immediate read. A `429` or a `5xx` doubles the interval up to 60 s and shows "live updates paused"; a `401` ends the session as everywhere else. There is no stream: core has none for tasks.
- **Empty and error states.** "No tasks match." for an empty first page; core's message in an inline banner for a `4xx`; "Could not reach the coordinator." for a `502`.

### 5.3 The tree view

Selecting a row opens the detail at `#task=<id>` (back button and links work). It shows:

- **The task.** Capability, external id, status (with the same "past deadline" note), user, channel instance, created, deadline, ended, delivery state, `cancelled_by` and `cancel_reason` (when set), nested calls, budget and spent (when core sends them), and its parent as a link to the parent's detail when it has one. `description` and `result_preview` appear in collapsible blocks. `result_content` is not shown (it can be large; `kubeclaw-admin task get` prints it).
- **The progress note.** The note with "written <age> ago" beneath it.
- **Children.** One table from `GET /api/tasks/:id/tree`: kind (agent run or tool call), profile, status, run status, created, ended, `cancel_reason`, and, for an agent run, its progress note. A child's row opens that child's own task detail (a child task is a task). A banner says "Showing the first 256 children." when `truncated` is true. Only direct children are shown (a child of a child is one click further), the same one level the route returns. A user without `admin:agent_runs` read sees the task and "The children need the agent runs permission." instead of the table; a root that is not a capability task shows "No children."
- **Refresh.** The detail re-reads the task and its tree every 5 s while the task or any listed child is running (otherwise once when opened, and on Refresh); the polling rules of the list apply.

### 5.4 Untrusted text

Everything in the detail and the list that a capability, a tool or the model wrote is shown as text only: `createElement` and `textContent`, never an HTML string, a link or markup interpretation. That covers the capability name, the external id, the progress note, `description`, `result_preview`, `cancel_reason`, a profile name and a username. Long values are clamped for display (progress and `cancel_reason` at 200 characters, `description` at 500, `result_preview` at 1,000) with a "Show more" control that reveals the rest as text, and the progress note is labelled "written by the capability, not verified". Control and bidirectional characters are replaced by a visible placeholder before display. A key core omits (the withheld fields of a direct tool call's task) is shown as "withheld by core", never as empty. The page makes no request because of a value it displays: no link or image is built from server text; the parent link is built from the validated UUID `id` core sent.

### 5.5 What it does not do

No cancel button, no extend, no result download, no filter on external id, no live stream, no view for a user's own tasks (the user-facing routes of core do not list tasks; section 9). The page is a read of the operator's list.

## 6. Docs to change

### 6.1 Where

- `docs/capability-author-guide.md`: a subsection `### List your tasks` after "Read your task" (route, query, answer, errors, the one-paragraph reconciliation recipe: list `status=running`, compare with your own state, read or extend each); "Read your task" shows `created_at`; the SDK paragraph for `Tasks`; the closing paragraph that says the empty `404` is the same on every task route stays and says the list has none.
- `docs/ADMIN-API.md`: `GET /admin/tasks` (the five parameters, the codes, erased rows are not listed, by-id reads are unchanged); the error-code table rows (`invalid_root`, `invalid_source`'s wording); the compatibility sentence for the gateway list is not needed there (the gateway has its own contract).
- `docs/INSTALL.md`: "Operating capability tasks": a bullet on the list and what it never shows; the upgrade notes (one index is created at start, a plain `CREATE INDEX` that blocks writes to `task` while it builds, short on a table of ordinary size; the admin list stops showing erased rows).
- `crates/coordinator/src/bin/kubeclaw-admin.rs` help texts; `docs/openapi.json` regenerated (`cargo test -p kubeclaw-coordinator --test docs_openapi regenerate -- --ignored`).
- `crates/capability-sdk/README.md` and `src/lib.rs` (the feature table row).
- `docs/PROJECT-STATE.md`: a status row, a "Current numbers" bullet (one migration, one index, no variable, one gateway route, one new admin code, five admin parameters), the risks of 6.3. `CHANGELOG.md` `[Unreleased]` (6.2). `docs/DOC-TESTS.md`, `e2e/gate/no-cluster.txt` (`docs_task_listing`), `e2e/gate/affected.map` (the gateway, store task and admin rules select the cluster file of section 8.3), `e2e/gate/baseline-durations.txt`. `docs/scenario-gaps.md` if it lists the list as missing.
- The approval UI repository: `README.md` (the tab list, the required core), `docs/features.md` (a "Tasks tab" section), `docs/browser-api.md` (the three routes and their codes), `docs/security.md` (the limits and the text rule), `docs/testing.md`, `CHANGELOG.md`, and a design note under `docs/specs/`.

### 6.2 Texts

Author guide, `### List your tasks` (the heart of it):

> After a restart you can ask which of your tasks are still running without having stored their ids. Authenticate as for the read (your own service token, depth 1, `uses.tasks` declared):
>
> ```
> GET <gateway route>/v1/tasks?status=running&limit=100
> ```
>
> The answer is `200` with `Cache-Control: no-store`: `{"items": [<task>, ...], "next_cursor": "<opaque>" | null}`, newest first, where each task is the object of the read plus `created_at`. Follow `next_cursor` (pass it back as `cursor`) until it is `null`. Filters: `status` (`running`, `completed`, `failed`, `cancelled`, `timed_out`: the effective status of the read, so a running task past its deadline is `timed_out`, not `running`), `since` and `until` (RFC 3339; they bound `created_at`, `since` inclusive and `until` exclusive; encode a `+` offset as `%2B`), `limit` (1 to 500, default 100). You see only your own tasks; a task of an erased user is never listed (the read answers the empty `404` for it); the id of a tool Job or of an agent run is never listed. A list is not a snapshot: a task can change status between two pages. Errors are those of the read, except there is no `404`; a bad filter is `400 invalid_request_error`.

CHANGELOG, `### API`:

> - Capability gateway: `GET /v1/tasks` lists the calling capability's own tasks (filters `status`, `since`, `until`; keyset paging); the read `GET /v1/tasks/<external_id>` gains `created_at`.
> - Admin: `GET /admin/tasks` takes `capability`, `source`, `since`, `until` and `root`, and no longer lists the task of an erased user (`GET /admin/tasks/:id` and the tree still answer it). New code `invalid_root`.

`### SDK`:

> - `kubeclaw_capability_sdk::gateway::Tasks` (`get`, `extend`, `list`) with `GatewayError::NotFound` and `GatewayError::InvalidDeadline`.

`### Changed`:

> - Operator change (tasks): migration `task_capability_created_idx` is created at start; `kubeclaw-admin task list` takes `--capability`, `--source`, `--parent-task`, `--root`, `--since`, `--until`, and `kubeclaw-admin task tree <id> [--text]` prints a task with its children.

### 6.3 Accepted risks

Two entries, numbered from the next free number at implementation (603 at the time of writing; check `docs/PROJECT-STATE.md` before editing):

| # | Change |
|---|---|
| new | **A list reads a table that only grows (task listing).** A capability's tasks are never deleted, so its list grows without bound. A page is an index range scan; an unfiltered, `running` or time-ranged page is cheap. A page filtered to a rare terminal status (`failed`, `cancelled`) in a capability with a very large number of tasks reads index entries until it fills, and can take as long as it takes to pass the rows of other statuses. There is no `total`, no offset and no per-capability list rate beyond the route concurrency cap; `limit` is at most 500. A deployment that lists often should keep its capability's task count in check through retention. An operator list over every source is ordered by creation time without an index of its own beyond the `capability=` case; it is as it was. |
| new | **A list shows moving state (task listing).** The list is not a snapshot: a task can change status between pages, and an overdue running task reads `timed_out` before the sweep writes it (on the capability list) or `running` with a past deadline (on the operator list and in the UI, which marks it "past deadline"). The UI's list is at most 10 s stale while open and the detail 5 s; rows loaded by "Load more" are refreshed only by the manual button. The progress note, `description`, `result_preview` and `cancel_reason` the UI and CLI show are text a capability, a tool or the model wrote: shown as text, clamped, control characters replaced, never trusted. |

## 7. Compatibility

- **Gateway.** A new route and one new member on an existing object. A capability that parses the read strictly (rejecting unknown members) breaks; the author guide has always said to ignore unknown members. An older coordinator answers `404` to `GET /v1/tasks`; an older SDK does not know the route.
- **Admin.** New optional parameters and a new code on a `may-change` surface. The erased-row exclusion changes what `GET /admin/tasks` returns for a principal that was erased: those rows are gone from the list, present by id.
- **SDK.** Additive; a `match` on `GatewayError` already needs a wildcard arm. `TaskDelegation` and `AgentRuns` behave as before.
- **CLI.** New flags and a new subcommand; existing invocations and their output are unchanged.
- **UI.** Needs the core of this change for the filters; the tab is absent for a user without `admin:tasks`, so nothing changes for anyone else. The BFF's other routes are untouched.
- **Schema.** One index, additive, no data change; a replica that predates it simply ignores it.

## 8. Tests

### 8.1 Unit

- `crates/coordinator/src/gateway/task_state.rs`: `list_query_table` (every fault of 4.1 with its exact text and the first-fault order; a repeated key; an unknown key such as `capability=x` or `user=x`; defaults and bounds of `limit`; `since` with `Z`, with `+00:00` decoded, with garbage; a cursor that is encoded and decoded again, and a forged one); `item_is_the_read_object_plus_created_at` (the member set and order; no `cancelled_by`, `cancel_reason`, id, description); `item_vocabulary_is_closed` (a value outside the lists reads `other` / `system`); `status_clause_table` (each filter value to its fixed clause, an overdue row's effective status in Rust equals the clause's meaning).
- `crates/store/src/task.rs`: `not_erased_predicate_text_is_the_one_constant`; a source scan that both `own_list` and `list_tasks_admin` use it (with a positive control: a synthetic source that omits it).
- `crates/coordinator/src/admin/task_routes.rs`: `list_filter_validation_table` (each new parameter, its code, `conflicting_parameters` for `root` with `parent_task` and for `capability` with `source=job`).
- `crates/capability-sdk/src/gateway.rs` (with a local test server): `get_maps_the_read_and_tolerates_unknown_members`; `get_maps_an_empty_404_to_not_found` (and a 404 with a body stays `Refused`); `extend_maps_400_invalid_deadline_and_409_task_not_running`; `list_encodes_the_query_and_passes_the_cursor_back` (a `+` offset is sent as `%2B`); `the_token_is_sent_in_the_header_and_never_in_an_error`; `an_older_gateway_without_created_at_still_parses`; `delegation_and_agent_runs_still_report_a_plain_404_as_refused`.
- `crates/coordinator/src/bin/kubeclaw-admin.rs`: `task_list_sends_the_new_keys` (and `--root` forms); `tree_text_outline_snapshot` (root, children, a truncated tree, a tool call without progress); `tree_text_strips_terminal_escapes_and_truncates_at_200`; `tree_json_is_the_route_answer`.
- The approval UI (Node unit tests): `tasks-format.js` (relative deadline text, "past deadline", clamping with "Show more", control and bidirectional characters replaced), `tasks-merge.js` (merge by id keeps order, never drops a row, new rows on top), the filter-to-query builder, the fragment parser.
- The approval UI (Rust): the BFF's query whitelist (`list_query`-style table: each key, bad values, dropped keys, `limit` bounds), `:id` validation, `permissions` for `can_read_tasks` and `can_read_agent_runs` (`admin:*`, `admin:tasks` read, `admin:tasks` admin implies read, `admin:tools` only).

### 8.2 Integration (real Postgres)

- `crates/coordinator/tests/task_list_gateway.rs`: `a_capability_lists_only_its_own_tasks` (two capabilities with tasks, one with the same external id in both, a Job and an agent row named like the first capability: the first lists only its own; the second lists its own; the control: the second's list does not change when the first's rows change); `a_capability_with_no_tasks_gets_an_empty_page`; `paging_walks_every_task_once_newest_first` (more rows than a page, equal `created_at` ties broken by id, rows inserted between pages are not repeated, a changed status does not skip or repeat); `status_filters_use_the_effective_status` (a running row past its deadline is listed under `timed_out` and not under `running`, the sweep then writes it and the lists do not change; completed, failed, cancelled each; the read and the list agree for every row of a mixed fixture); `since_and_until_bound_created_at` (inclusive/exclusive edges, an inverted range is empty); `erased_rows_are_never_listed` (a principal erase, a self erase marker and the `erased:principal` conversation: gone from the list, the read still answers `404`; the control: the same capability's tasks of a different, non-erased user are still listed); `the_item_never_carries_internal_fields` (key set equality against a fixed list); `refusals_match_the_read` (no token, a turn token, a delegation, no `uses.tasks`, a disabled principal, a revoked token; the concurrency cap answers `429` with `Retry-After`); `query_errors_come_after_auth_and_use_the_fixed_texts` (a bad query with a bad token is the auth refusal); `a_cursor_from_one_capability_lists_only_the_replayers_rows`; `no_audit_row_is_written_by_a_list`; `the_list_works_from_a_second_coordinator` (two gateway states on one database: a task created through one is listed by the other at once).
- `crates/store/tests/task_list_index.rs`: the migration creates `task_capability_created_idx` (partial, the three columns in order, `source = 'capability'`); an `EXPLAIN` of the unfiltered, `since`-ranged and `status=running` queries over a few thousand rows shows an index scan with no `Sort` node for the first two (the plan test sets `enable_seqscan` off to be independent of table size, and asserts the plan's index name); the not-erased predicate agrees with `cap_notice::erased_markers` for every marker combination (a table-driven test over `cancelled_by` and `conversation_ref` values including `null`).
- `crates/coordinator/tests/admin_tasks.rs` (extended): `capability_filter_lists_only_capability_started_tasks_of_that_name` (a profile named like the capability is not listed); `source_root_since_until_filters`; `status_filter_is_still_the_stored_status`; `conflicting_parameters_and_invalid_codes`; `erased_tasks_are_not_listed_but_are_readable_by_id_and_in_the_tree`; the traffic of these tests is validated against the OpenAPI document.
- `crates/coordinator/tests/admin_task_tree.rs` (unchanged route): a case that the tree of a task listed by the new filters is the same object (guards the CLI and UI contract).
- `crates/capability-sdk/tests/gateway.rs` (extended): the SDK `Tasks` against the real gateway router on a test database (get, extend, list through two pages, `NotFound` for a foreign id, `InvalidDeadline`, `TaskEnded` after a cancel).
- `crates/coordinator/tests/docs_openapi.rs` and `docs_error_codes.rs` pick up the new parameters and code; `crates/coordinator/src/gateway/mod.rs`'s route-table test lists `("tasks", "GET", "/v1/tasks")`.

### 8.3 Cluster e2e (the e2e profile, Envoy data plane; compile-checked where it is written, run on the cluster only)

- `e2e/tests/task_state.rs` (extended; the harness plays the engine worker of the echo capability with the CLI-minted service token and reaches the gateway through the broker's gateway route, so the list crosses the data plane): `a_capability_lists_its_running_tasks_after_a_restart` (two tasks are created through chat turns; the worker lists `status=running` and sees both with `created_at`; one is cancelled by the user and moves to `status=cancelled`; a page of `limit=1` returns a `next_cursor` that yields the other); `the_list_never_shows_another_capabilitys_task` (a task of a second capability created in the same conversation is absent); `a_listed_task_can_be_read_and_extended` (the id from the list is read, extended, and the list shows the new `deadline_at`).
- `e2e/tests/task_state.rs`: `the_cli_prints_the_tree_and_the_filtered_list` (`kubeclaw-admin task list --capability echo --status running`, `task tree <id> --text` shows the child run and its progress note, and a control that a user without `admin:agent_runs` read gets core's `403` message).
- `e2e/tests/docs_task_listing.rs` (no cluster, listed in `e2e/gate/no-cluster.txt`): see 8.4.
- The approval UI repository: `deploy/e2e-cluster/smoke.sh` gains one read-only step (`GET /api/tasks?limit=1` as an operator returns `200`, as a user without the grant `403`); it does not mutate the cluster.

### 8.4 Docs tests and the pins that move

New `e2e/tests/docs_task_listing.rs`: the author guide's `### List your tasks` (route, filters, the answer shape, the no-`404` sentence), the read's `created_at`, ADMIN-API's parameters and codes, INSTALL's bullet and upgrade note, the CHANGELOG entries, the two accepted risks (by structure, with the numbers read from the file), DOC-TESTS and the gate files; the bad-request texts of 4.1 compared with the source constants; the words and identifiers public docs avoid over the new text; no requirement id in a shipped document. Pins that move (find them with `grep -n 'highest_risk\|unexpected risk' e2e/tests/*.rs` and `grep -n '0129' e2e/tests/*.rs crates/*/tests/*.rs` before editing): the tests that name the highest accepted risk and the highest migration, `docs_task_state_visibility.rs` (the read's example object gains `created_at`), and the OpenAPI document.

### 8.5 The approval UI's own suites

- `crates/kca-fake`: `GET /admin/tasks` (all filters of 4.3, stored status, keyset paging, erased rows excluded), `GET /admin/tasks/:id`, `GET /admin/tasks/:id/tree`, the grant model (`admin:tasks` read; the tree also `admin:agent_runs` read; `403` bodies in core's shape), and hostile fixtures; `crates/kca-fake/tests/contract.rs` pins each route's shape against the core spec's examples.
- `crates/kc-approval-ui/tests`: the BFF routes against the fake (whitelist and validation, pass-through of core's errors, `can_read_tasks` in `/api/me`, the tab hidden path, no logging of queries).
- `e2e/tests/tasks.spec.js` (Playwright, fake backend): the tab appears only with the grant; the default list is capability tasks; each filter reloads; "Load more" and the 500-row stop; polling merges a changed status and a new row without losing loaded rows (the test controls the fake's clock and uses the page's refresh hook); hidden tab stops polling; a `429` pauses with the notice; the detail shows the tree, the truncated banner, the missing-grant text, the "withheld by core" fields and the parent link; **hostile text**: a progress note, an external id, a description and a cancel reason containing `<img src=x onerror=...>`, `javascript:` text, control and bidirectional characters render as inert text (no element created, no handler run, placeholders for the control characters), and the clamp with "Show more" works.
- `e2e/unit/*.test.js`: the formatters and the merge (8.1). `cargo test --workspace` and the Playwright `fake` project are the gate; the real-cluster smoke is opt-in as before.

## 9. Out of scope and open items

- A list of a user's own tasks for the user (the model has `kubeclaw/list_tasks`; no user route lists tasks) and the matching UI view for people without `admin:tasks`.
- Cancel and extend from the UI or the CLI (`task cancel` exists; extend stays a capability's act).
- A task event stream, and activity that survives a restart.
- Filters on the capability list by external-id prefix or by `end_reason`; a `total`; a `fields=` selector. Each is additive later.
- A partial index for terminal statuses, or a retention rule that deletes old capability rows (the table only grows; accepted risk 6.3). A global `(created_at DESC, id DESC)` index for the unfiltered operator list.
- The tree of a tree: the route returns one level; the UI and CLI walk deeper by following a child.
- A conditional `Refresh` that uses `ETag` or `If-None-Match` on the gateway list.
- A `Tasks::list_all` helper in the SDK that follows cursors (a loop of five lines in the guide).

## 10. Rollout

- One release, one migration (the index). Migrations run at coordinator start; the build of the index blocks writes to `task` for its duration. A replica that predates the change ignores the index and serves no `GET /v1/tasks` (`404`), so a capability that calls the list during a rolling upgrade can see a `404` from some replicas; finish the upgrade before relying on it.
- Merge order: this change touches `task_state.rs`, `task_routes.rs`, the gateway route tables and the shared documents (INSTALL, PROJECT-STATE, CHANGELOG, DOC-TESTS, the gate files, the accepted-risk numbers) that other changes also edit; whichever merges second rebases and takes the next free migration and risk numbers. The approval UI change lands after the core change (it needs the filters) and states the core version it requires.
- Implementation order, each step compiling and gated on its own: (1) the store: the not-erased predicate, `own_list`, the index migration, the admin filters in `list_tasks_admin`, with their integration tests; (2) the gateway route, the read's `created_at`, metrics and route tables; (3) the admin parameters, codes and OpenAPI; (4) the SDK `Tasks` client; (5) the CLI; (6) docs, risks, CHANGELOG, DOC-TESTS, gate files and the docs test with the pins that move; (7) the cluster cases; (8) in the approval UI repository: the fake, the BFF routes, the page, its tests and documents.
