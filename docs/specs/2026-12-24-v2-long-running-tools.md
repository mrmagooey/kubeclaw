# v2 long-running tools in background agent runs: per-tool call timeouts, progress, in-line background tools, an operator iteration ceiling

Status: built; cluster e2e not yet run.
Builds on `docs/specs/2026-11-12-v2-capability-call-timeout-120s.md` (the global 120 s request timeout, which this makes a default), `docs/specs/2026-11-09-v2-capability-tools.md`
(`tools.pins` and the manifest tool surface), `docs/specs/2026-11-21-v2-subagents.md` (a run's tool set), `docs/specs/2026-12-22-v2-capability-background-runs.md`
(capability-started background runs under a parent task) and `docs/specs/2026-12-11-v2-coordinator-ha.md` (rows are the truth; any replica may act). It amends the
first and the third (section 9).

## 1. Context and request

An agent engine is ported into kubeclaw as a capability. Its long jobs run as capability-started background agent runs, and those runs call tools that take minutes:
a repository scan, a build, a crawl. Four limits stop that today:

- A capability `tools/call` has a fixed 120 s timeout, for every tool, with no override. The timeout covers the whole response body.
- `notifications/progress` that a capability streams during a call is read and thrown away, and no `progressToken` is ever sent, so a capability cannot even tell the
  coordinator is listening.
- A registry tool that declares `background` is never offered to a run (a task would outlive the run), so a long registry tool is unreachable from a background run.
- A run stops after at most 25 model calls, whatever its profile says.

Constraints: existing behaviour is unchanged by default; the operator stays in control of every ceiling; follow the existing patterns (`tools.pins`,
`parse_bounded_seconds`, `stretch_deadline`, the task progress note); identity and authority are unchanged; fail closed; coordinator HA is active/active.

## 2. Facts the design rests on (verified in the tree)

Capability client
- `crates/coordinator/src/capability/mod.rs`: `CAPABILITY_CALL_TIMEOUT` (120 s) is the only call timeout; `delegation_ttl()` is it plus 5 s; `MAX_RESPONSE_BYTES` is 1 MiB;
  `CallContext` (turn id, tool use id, response budget, agent run id, user services) builds the request `_meta` through `meta()`; `within` turns a tokio timeout into a typed
  `Timeout`; `CapabilityClient::call_tool_with_timeout` has a default body that wraps `call_tool` in `within`, so it can only shorten the client's own timeout.
- `crates/coordinator/src/capability/mcp.rs`: `HttpMcpClient::with_extra_roots` builds ONE `reqwest::Client` with `.timeout(timeout)`, a client-wide TOTAL timeout that includes
  reading the body. `send_with_id` buffers the whole body up to `MAX_RESPONSE_BYTES` (checked per chunk), then `decode_sse_response` walks the buffered events and skips every
  message that carries a `method`, so progress notifications are dropped after buffering. The JSON-RPC id comes from `next_id` (an `AtomicU64`). `call_route` runs
  `initialize`, `notifications/initialized` and then `tools/call`; it arms `SessionGuard::arm_cancel(id)` while the request is out and disarms it when `send_with_id` returns,
  success or error, so a reqwest timeout is an error and sends only the session `DELETE`. `cancel_body` hard-codes the reason `turn cancelled`. For an upstream (broker)
  capability `strip_kubeclaw_meta` removes `kubeclaw/*` and `kubeclaw.*` keys from the request `_meta`. `authorize` mints the broker token of an upstream route with
  `delegation_ttl()`.
- Only `turn/mod.rs` (the capability arm of `dispatch_tool_call`, used by turns and by runs) and `gateway/mcp.rs` (`dial_call`) send a model- or caller-driven `tools/call`. Hooks
  (`turn/hooks.rs`), guards, `lifecycle.rs`, `task/events.rs` and `task/sweep.rs` call with `CallContext::default()` and `delegation_ttl()`.
- `LIFECYCLE_LEASE` (390 s) is `3 x CAPABILITY_CALL_TIMEOUT + 30 s`, pinned by a test; hook `budget_secs` is at most 120.
- `crates/store/src/registry.rs`: `put_capability_with_principal` upserts with an explicit column list (`INSERT ... ON CONFLICT (name) DO UPDATE SET <named columns>`), never a
  delete and reinsert; the `changed` comparison (which resets health) lists the columns it compares. `CapabilityManifest` (admin, gateway plan) and
  `crates/store/src/capability.rs` `CapabilityRow` (turn path, `load_all_capability_manifests`) read the table through separate column lists. `ToolPolicy` is
  `deny_unknown_fields`, so an old replica would read a `tool_timeouts` key inside `tools` as "allow nothing". The manifest JSON schema is
  `crates/proto/schemas/manifest-capability.schema.json` (`additionalProperties: false`); `tools.pins` keys are `^[A-Za-z0-9_-]{1,64}$`, at most 256, and with `tools.allow`
  present every key must be listed (`validation::tools_errors`).
- Satellites: `crates/capability-sdk` has no HTTP server (key client, verifier, gateway client), so it enforces no server-side total timeout. `reference/capability-auth-proxy` streams
  the upstream body (`Body::from_stream`) under an IDLE `read_timeout` (`PROXY_TIMEOUT_SECS`, default 120), not a total one. The conformance kit driver has its own
  `REQUEST_TIMEOUT` of 120 s for the requests it sends. The broker's dynamic upstream read has a 60 s gap limit (`DYNAMIC_READ_TIMEOUT`).

Gateway `/mcp`
- `gateway/mcp.rs` `run` takes its deadline from `GatewayState::mcp_deadline` (`MCP_REQUEST_DEADLINE` = 120 + 5 + 2 x `LIST_TOOLS_DEADLINE` = 133 s) BEFORE the request is parsed
  into a call, so the tool is not known yet. The deadline is `started + mcp_deadline + stretch`, and `stretch_deadline(by)` (used by the nested approval prompt) lengthens it for
  the life of a guard and refunds the unused part. `dial_timeout` is `min(CAPABILITY_CALL_TIMEOUT, remaining - 1 s)` after the guards, with a 2 s floor; `dial_call` then runs
  `call_tool_with_timeout` (Direct) or `within(.., call_tool_at)` (Broker). A child delegation (`mint_child`) lives exactly as long as its parent token.
- A `/mcp` request holds its in-flight permit (`take_route(Pool::Mcp, ..)`) for the whole request.

Turns and runs
- `turn/mod.rs` `CallEnv` is the read-only environment of one call: it carries `run_deadline: Option<Instant>` (runs only) and `parked: Option<..>`, which is Some only when the run may park on an approval (a sink exists, an approval is reachable, the principal is not anonymous, the count is under the cap), so it is NOT a marker of a background run. A run is background exactly when `bg.is_some()` in `turn/agent/run.rs` (the `mode` label there). A turn's own deadline (`deadline_at` in `run_turn`, `TurnControl::max_turn`, `KUBECLAW_TURN_MAX_SECONDS`) is raced against the body and is not in `CallEnv`.
  The approval gate runs before dispatch, so its wait (`KUBECLAW_APPROVAL_TIMEOUT_SECONDS`) is never part of a call.
- The capability arm mints the call's delegation with `delegation::turn_delegation(.., delegation_ttl())` and calls `call_tool_with_meta` (Direct) or `call_tool_at` (Broker).
  A transport error reaches the model as `capability tool <name> failed: <token>` (`failure::from_capability_error`); the token of a timeout is `timeout`.
- `turn/agent/mod.rs` `effective_tools(parent_visible, jobs, profile, EffectiveRules)` drops every registry tool whose `background_deadline_seconds` is set. `EffectiveRules` derives
  `Default`. It is called at admission (`admit_core`), at a background run's restart (`task/agent.rs`), for the direct tool-call listing (`tool_callable`,
  `callable_registry_names`) and for profile discovery. `run.rs` builds a run's `ToolDef`s from the visible tools; a background tool's description carries
  `BACKGROUND_TOOL_SUFFIX` (`turn/tools.rs`).
- In the registry arm, a tool with `background_deadline_seconds` always goes to `task::background::start` (a detached Job, a task row, one follow-up). The foreground path
  uses `manifest.timeout_seconds` for the delegation and identity lifetimes, the volume lease, the Job's `activeDeadlineSeconds` (`jobs/k8s/spec.rs`) and the runner's outer
  `timeout(timeout_seconds + TIMEOUT_SLACK)` (`jobs/k8s/background.rs` `run_inner`). Nothing downstream of the admin route rejects a value above 3600. `JobCleanupGuard`
  (`jobs/k8s/foreground.rs`) deletes the Job from a detached task when the call future is dropped.
- A run's inner calls hold a permit of its live-turn semaphore (`inner_permit`, sized by `TurnControl::tool_concurrency`, default 4) while they execute. There is no other limit on
  foreground tool Jobs.
- `MAX_TURN_ITERATIONS` is 25 (`turn/mod.rs`, used by `turn/body.rs`). `turn/agent/run.rs` clamps the profile's `max_iterations` to it. At the cap a run makes one call with no
  tools (`end_with_report`, status `max_iterations`). `agent_profile.max_iterations` has the inline CHECK `BETWEEN 1 AND 25` from migration 0072, and
  `validation::agent_profile_errors` hard-codes `int_field("max_iterations", 1, 25)`. The profile PUT carries `warnings` for tools and thinking; the GET views carry none.
- A background run's own task is the run: `task.id` is the run id (`source = 'agent'` for a model-started run, a child of the engine's task for a capability-started one).
  `store::task::record_progress` writes a capability's note (`progress_note` and `progress_at`, `task::valid_description`, 1 to 200 characters, `PROGRESS_MIN_INTERVAL_SECS` 10).
  `store::agent_run::CHILD_RUN_SELECT` already joins the child task `c`.
- Metrics use the `CounterVec` pattern (`self_erase.rs`): a static family, `render(out)`, listed in `metrics::render_all` and its test.

## 3. Goals, non-goals, anti-goals

Goals
- A capability author can declare that a named tool takes longer than 120 s, an operator can allow it up to a ceiling, and the call then runs to that bound on every path
  (turn, run, gateway nested), with every value derived from the call following it.
- A call that is cut by its timeout tells the capability (`notifications/cancelled`).
- Progress the capability streams during a call reaches the background run's own task note, where the engine and the operator can read it.
- A background run can use a registry tool that declares `background` (without `background.reporting`), waiting for it in-line.
- An operator can raise the number of model calls a background run may make, per profile, up to an operator ceiling.
- With no manifest value and no new variable, behaviour is unchanged except two wire facts stated in LT28.

Non-goals
- No idle or progress-extended timeout: progress never extends a deadline.
- No change to `initialize`, `notifications/initialized`, `tools/list`, hooks, guards, lifecycle or task notifications (all keep 120 s); `LIFECYCLE_LEASE` and its test are unchanged.
- No change to the broker's 60 s gap, the auth proxy, the conformance kit or the SDK (documented limits, section 12).
- No progress for conversation turns or foreground runs; no model-visible progress.
- No new task rows inside runs, no new model argument on any tool, no new limiter for long calls.
- The iteration cap of a conversation turn (`MAX_TURN_ITERATIONS`) is unchanged.

Anti-goals (what must never become true)
- A manifest author cannot exceed the operator ceiling; a tool's timeout never comes from `tools/list`, annotations, `_meta` or arguments.
- A progress message never reaches the model, never changes a status, and never extends any timeout or lease.
- A long call never holds a database transaction or row lock; progress writes are single bounded statements.
- A background tool executed in-line never creates a task, and a foreground run never gets one.

## 4. Decision table (LT1 to LT28)

| # | Question | Chosen | Conf. |
|---|---|---|---|
| LT1 | Where a tool's timeout is declared | A top-level manifest member `tool_timeouts: {<raw tool name>: <seconds>}`, NOT inside `tools`. Keys follow the `tools.pins` rule exactly: `^[A-Za-z0-9_-]{1,64}$`, at most 256 entries, and when `tools.allow` is present every key must be listed. Values are integers `1..=3600`. A value below 120 shortens that tool's calls (allowed). | high |
| LT2 | Where it is stored | New column `capability_manifest.tool_timeouts JSONB NOT NULL DEFAULT '{}'` (migration 0124, section 5), read by `registry::tool_timeouts_from_db`, leniently: a non-object is empty, an entry with a bad key or a value outside `1..=3600` is skipped, each with a WARN naming the capability. A damaged value falls back to the 120 s default (it can only extend, so lenient is safe). Admin GET and PUT round-trip it (`CapabilityManifest.tool_timeouts`, omitted from GET when empty); `CapabilityRow.tool_timeouts` carries it to the turn path. | high |
| LT3 | Trust | The value comes only from the stored manifest, authored by an admin PUT. The ceiling is operator-owned. A call longer than 120 s needs both. A stored value above a lowered ceiling clamps silently at call time. | high |
| LT4 | The ceiling | `KUBECLAW_CAPABILITY_TOOL_TIMEOUT_MAX_SECONDS`, default 120, range `120..=3600`, `parse_bounded_seconds`. Default 120 means no call is longer than today until an operator opts in. | high |
| LT5 | Effective timeout of one call | `effective_call_timeout(declared, ceiling, default, left)`: `base = declared.map_or(default, |d| min(d, ceiling))`; if `base <= default` it is `base`; else `min(base, max(left, default))` where `left` is the caller's remaining time (below). `default` is `CAPABILITY_CALL_TIMEOUT`. Computed ONCE per call, after the approval wait, and carried in `CallContext.call_timeout`. A call is `extended` when the result exceeds `default`. | high |
| LT6 | Which requests it applies to | Every `tools/call` of a tool that has a value, on every path: a turn, a foreground or background run, the gateway's nested `/mcp` call. Not `initialize`, `notifications/initialized`, `tools/list`, hooks, guards, lifecycle or task notifications, which keep the client default. | high |
| LT7 | Client mechanics | `HttpMcpClient` no longer has a client-wide timeout. `new(timeout)` and `with_extra_roots(timeout, roots)` keep their signatures and store `timeout` as the default request timeout. Every request sets `RequestBuilder::timeout` (default, or `call.call_timeout` for `tools/call`). Cancel and `DELETE` keep their 2 s. | high |
| LT8 | Derived lifetimes | New `delegation_ttl_for(call_timeout)` (= timeout + 5 s); `delegation_ttl()` stays and equals `delegation_ttl_for(CAPABILITY_CALL_TIMEOUT)`. Used by the turn arm's `turn_delegation` and by `authorize` for a broker route's tools/call token. Every other minter keeps `delegation_ttl()`. | high |
| LT9 | Gateway nested call | The tool's effective timeout is computed in `dial_call` from `plan.cap.tool_timeouts` and `GatewayState.capability_tool_timeout_max`. An extended call first takes `stretch_deadline(effective - default)` (held to the end of the dial), which lengthens the request deadline (the base cannot be per request: it is set before the tool is known). `dial_timeout` stays `min(effective, remaining - 1 s)` with the 2 s floor. Both branches set `call.call_timeout`. | high |
| LT10 | Caller's remaining time | A turn: the turn deadline; a run: the run deadline; both through new `CallEnv.call_deadline: Option<Instant>` (`run_deadline` for runs; `deadline_at` threaded into the turn body's `CallEnv`). The gateway passes `left = None` (an extended call first stretches the request deadline, LT9) and relies on that stretched deadline plus the `dial_timeout` bound. A call that is not extended is never clamped (unchanged). | high |
| LT11 | Approvals | Unchanged: the approval wait precedes the call and is not part of its timeout. A parked call that resumes is dispatched again and recomputes `left`. | high |
| LT12 | Cancel on timeout | A `tools/call` cut by its per-request timeout sends `notifications/cancelled` with reason `tool call timed out`, then the session `DELETE`. `call_route` keeps the guard armed when `send_with_id` fails with the `Timeout` class (reason `tool call timed out`) or with the `InvalidResponse` class, which is a failure on this side after the request was sent: an oversize body, invalid UTF-8, malformed data or a broken stream (reason `tool call failed`); it disarms the guard on a response or any other error (an HTTP status or a JSON-RPC error means the capability is done with the call). `cancel_body` takes the reason; the drop path keeps `turn cancelled`. Only a `Timeout` of the `tools/call` request itself (not of `initialize` or `notifications/initialized`) gets the extended text and `extended="true"`: `call_route` marks the error as of the call phase, and an earlier timeout keeps the default text and `extended="false"`. Applies to every `tools/call` (default and extended). | high |
| LT13 | Other cuts | A drain, failover or lease self-stop drops the call future: the existing drop path cancels and ends the session. A resumed turn or run sees the existing "may or may not have completed" text. Engines key side effects on `kubeclaw/tool_use_id` (already sent) or use a start-and-poll handle for work longer than the drain window. No new mechanism. | high |
| LT14 | Progress token | Every `tools/call` carries `params._meta.progressToken` equal to the JSON-RPC request id (a JSON number), inserted in `call_route` right after the id is allocated, creating `_meta` when absent. It is not a `kubeclaw/*` key, so an upstream capability keeps it after `strip_kubeclaw_meta` (unchanged). | high |
| LT15 | Streaming decode | The body is decoded as it arrives, by an incremental `SseDecoder` fed from the existing chunk loop. `MAX_RESPONSE_BYTES` counts every byte except those of `notifications/progress` events, whether usable or not; those have a budget of their own (4 MiB in all), past which further progress is ignored (counted `dropped`) and never fails the call. Progress bytes are not retained (the decoder holds the one event it is reading). The mode (SSE or plain JSON) is decided as today (`looks_like_sse`) on the first non-blank bytes. An SSE body keeps only the answer; a plain body is buffered as today. The decoder ignores messages for other ids and, for a `notifications/progress` that is malformed (no numeric `progress`, a different token, a `message` that is neither a string nor null), ignores it without failing the call and counts it `dropped`. A `data:` payload that is not JSON stays an error, as `decode_sse_response` makes it today (that function stays as a one-shot wrapper). UTF-8 is validated incrementally with the same failure as the buffered path. A `message` of `null` is an absent one. The answer ends the read: the stream is dropped and the bytes after the answer are not read (so they are neither counted nor UTF-8 checked), and the call returns at once even when the capability keeps the stream open. | medium |
| LT16 | Where progress goes | A progress notification whose token matches the call's id is offered to a `ProgressRelay` when the call has `CallContext.progress_task: Option<Uuid>`; that is set only for a BACKGROUND run's call (the run id, which is the id of the run's own task row), from the new `CallEnv.background_task: Option<Uuid>` (the run's own task id, set in `turn/agent/run.rs` for every execution where `bg.is_some()`, whatever the approval state; `None` for turns and foreground runs). Foreground runs and turns have `None`: the notification is counted `dropped` and discarded. The note is written to the run's own task by the new `store::task::set_run_progress_note(pool, task_id, note) -> RunProgress`. | high |
| LT17 | Note text and debounce | `<tool>: <message>`, where `<tool>` is the raw tool name; without a `message`, `<tool>: <progress> of <total>` when `total` is a number, else `<tool>: progress <progress>`. Control characters become spaces, the text is trimmed and cut to 200 characters (the last is `…` when cut), and must pass `task::valid_description`. The relay keeps the latest message in memory and writes at most once per 10 s per call (the first immediately; a held message is flushed when its window ends; one held at the end of the call is dropped, counted `debounced`; a message replaced by a newer one while held is counted `debounced` too, so each message is counted once). The write is awaited inline under a 2 s bound. | medium |
| LT18 | The store function | One guarded `UPDATE task SET progress_note = $2, progress_at = now() WHERE id = $1 AND status = 'running' AND deadline_at > now() AND (progress_at IS NULL OR progress_at <= now() - 10 s)`. Zero rows: one read tells `NotRunning` (not running, past its deadline, or no row) from `RateLimited`. No row lock, no transaction. It never writes `status`, never extends `deadline_at`. | high |
| LT19 | Who can read the note | The engine: the gateway run view gains `progress`: `{"note": string, "at": rfc3339}` or `null` (`ChildRun` gains `progress_note` and `progress_at` from `CHILD_RUN_SELECT`; `view_json` adds the member; list items carry it too). The operator and the model-started run's owner: the existing task views (`progress_note` in task events, `kubeclaw/list_tasks`). Never the model of the run itself, but the note is text the capability authored (cleaned, at most 200 characters) and a task view that a model can read, such as `kubeclaw/list_tasks` in the parent turn of a model-started run, shows it. | high |
| LT20 | Background registry tools in runs | In a BACKGROUND run, a registry tool with `background_deadline_seconds` set and `background_reporting` false is offered and executed in-line as a foreground Job. A reporting tool, a tool that declares `volumes`, and every background tool in a foreground run, a direct tool call or discovery, keeps the exclusion (it is not offered). In-line background tools never run in parallel with other calls of a model reply (a background tool is never `parallel_safe`). `EffectiveRules` gains `inline_background: bool` (default false), set true only where a background run is admitted or restarted. | medium |
| LT21 | In-line execution | `dispatch_tool_call` gains `bounds: CallBounds { call_deadline, background }` built from `CallEnv`: `background = env.background_task.is_some()`. In the registry arm, when `bounds.background` and the tool qualifies, the branch that sends it to `task::background::start` is skipped and the foreground path runs with a `ToolDef` clone whose `timeout_seconds` is `inline_timeout = min(deps.background.config.effective_deadline(deadline_seconds), run time left)` clamped to `i32::MAX`. The clone is used from the start of the foreground path, so the delegation lifetime, identity lifetime, volume lease, `activeDeadlineSeconds` and the runner's outer timeout all move together. The exec template (if any) is rendered with the same `inline_timeout` as its deadline. Output rules, the 8 MiB foreground log cap and redaction are the foreground ones. No task row, no `background::start`, no new model argument; the "(runs in the background...)" description suffix is omitted for the run's `ToolDef`. | medium |
| LT22 | In-line limits | Fewer than 10 s of run time left: the call is refused `This tool needs more run time than is left; it was not started.` (`ToolUnavailable`, nothing created). A background tool that declares `volumes` is not offered in-line (`effective_tools` leaves it out; a registration refuses the pair, so only a hand-edited row has it), and a call of it that reaches the dispatch stays refused (the existing fail-closed check, kept as a backstop). The call is not counted against `KUBECLAW_BACKGROUND_JOBS_MAX`; its only limit is the run's inner-call permit (`KUBECLAW_TURN_TOOL_CONCURRENCY`, default 4) held for the whole Job. | medium |
| LT23 | In-line cleanup | A cancel, deadline or graceful drain drops the call future and `JobCleanupGuard` deletes the Job (best effort, detached). A hard process kill leaves the Job to its own `activeDeadlineSeconds`; a resumed run sees the "may or may not have completed" text and may start the tool again, so two Jobs can briefly overlap. No sweep is added. Engines make such tools idempotent on `kubeclaw/tool_use_id` or the tool's own arguments. | medium |
| LT24 | Iteration ceiling | `KUBECLAW_AGENT_MAX_ITERATIONS`, default 25, range `1..=100`, `parse_bounded_seconds`; carried as `AgentRunLimits.max_iterations` and `AgentLimits.max_iterations`. A run's iteration limit is `profile.max_iterations` clamped to `1..=max_iterations`. At the cap nothing changes (one no-tools report call, `max_iterations`). Context exhaustion and token budgets still end a run as today. | high |
| LT25 | Profile validation | The profile PUT refuses `max_iterations` above the operator value (`max_iterations must be an integer from 1 to <max>`); the stored column allows up to 100 (migration 0124); the profile views gain a read-only `effective_max_iterations` (`min(stored, ceiling)`). A profile stored above a later lowered ceiling is clamped at run time with one WARN per run. | high |
| LT26 | Conversation turns | `MAX_TURN_ITERATIONS` (25) and its error text stay; only profile-driven runs use the operator ceiling. | high |
| LT27 | Admin checks of `tool_timeouts` | Schema (key rule, `1..=3600`); then `validation::tool_timeouts_errors` (the `tools.allow` rule, field `tool_timeouts`); then PUT warnings (section 7). A manifest on an upstream capability is accepted (no refusal), with a warning. | high |
| LT28 | Defaults | With no `tool_timeouts` and the ceiling at 120, every call has exactly today's timeout, derivations and lease. Two wire facts change for every `tools/call`: the request carries `_meta.progressToken`, and a request cut by its timeout now sends `notifications/cancelled` before the `DELETE`. The `_meta.progressToken` is the only request `_meta` member of a call that had none (a hook or lifecycle call carries no `kubeclaw/*` member, as before). The streaming decoder accepts and rejects the same bodies as the buffered one, except that the bytes after the answer are no longer read. | high |

## 5. Schema: migration `0124_capability_tool_timeouts.sql`

```sql
-- docs/specs/2026-12-24-v2-long-running-tools.md LT2, LT25: per-tool capability call timeouts, and a wider profile iteration bound.
-- tool_timeouts: {"<raw tool name>": <seconds 1..=3600>}; the admin route validates keys and values, readers are lenient. Empty = every tool keeps the default 120 s.
ALTER TABLE capability_manifest
    ADD COLUMN tool_timeouts JSONB NOT NULL DEFAULT '{}' CHECK (jsonb_typeof(tool_timeouts) = 'object');
COMMENT ON COLUMN capability_manifest.tool_timeouts IS '{tool: seconds 1..3600}: per-tool tools/call timeout, capped by KUBECLAW_CAPABILITY_TOOL_TIMEOUT_MAX_SECONDS; {} = default 120 s';

-- The inline CHECK of migration 0072 (generated name). The operator ceiling KUBECLAW_AGENT_MAX_ITERATIONS (1..=100) is what the admin route and the run enforce.
ALTER TABLE agent_profile DROP CONSTRAINT agent_profile_max_iterations_check;
ALTER TABLE agent_profile ADD CONSTRAINT agent_profile_max_iterations_check CHECK (max_iterations BETWEEN 1 AND 100);
```

- `ADD COLUMN ... DEFAULT '{}'` with a constant default is a catalog change; the CHECK scans the few manifest rows once. The profile table is tiny.
- Old replicas select explicit column lists and ignore the new column; their upsert's `DO UPDATE SET` list does not name it, so an old replica's PUT of an existing manifest leaves `tool_timeouts` as it was (and a fresh insert gets `{}`). An old replica refuses a manifest that carries `tool_timeouts` (the schema has `additionalProperties: false`). An old replica reading a profile with `max_iterations` above 25 clamps it to 25 at run time.
- The `changed` comparison of `put_capability_with_principal` does NOT include `tool_timeouts` (a timeout change must not reset the capability's health).
- E2E gate map: `crates/store/migrations/0124* @full`.

## 6. Flows

### 6.1 The effective timeout and every site it reaches

`crates/coordinator/src/capability/mod.rs` gains `effective_call_timeout` (LT5, pure, scaled by its `default` argument so tests need no real minutes), `delegation_ttl_for`, the
ceiling type and `CallContext.call_timeout: Option<Duration>` and `CallContext.progress_task: Option<Uuid>` (neither is sent: `meta()` is unchanged; `PartialEq`,
`Eq` and `Default` still derive).

| Site | Change |
|---|---|
| `capability/mcp.rs` `HttpMcpClient` | Field `default_timeout`; the builder loses `.timeout(..)`. `send_with_id` and `send_notification` take the request timeout (`RequestOptions { timeout, progress }`); `initialize`, `initialized`, `tools/list` pass the default; `call_route` passes `call.call_timeout.unwrap_or(default)` for the `tools/call` only. The stale comment on `new` ("no legitimate reason to run for minutes") is rewritten. |
| `capability/mcp.rs` `authorize` | Takes the lifetime of the broker token it mints: `delegation_ttl_for(request timeout)`. The cancel and `DELETE` requests keep `delegation_ttl()`. |
| `capability/mod.rs` `call_tool_with_timeout` default body | Unchanged (`within`). The gateway also sets `call.call_timeout`, otherwise the 120 s request timeout would cut the call first. |
| `turn/control.rs` `TurnControl` | New field `capability_tool_timeout_max` (default 120 s), `with_capability_tool_timeout_max`, getter; wired from config in `TurnControl::from_config`. |
| `turn/mod.rs` capability arm | After the approval wait: `declared = capability.tool_timeouts.get(raw_tool_name)`; `left = bounds.call_deadline.map(|d| d.saturating_duration_since(now))`; `call_ctx.call_timeout = Some(effective)` (also for a Broker target); `turn_delegation(.., delegation_ttl_for(effective))`; `call_ctx.progress_task` (LT16). A `Timeout`-class error increments the timeout counter (section 8) and builds the model text of section 8. |
| `turn/mod.rs` `CallEnv` and `turn/body.rs` | `CallEnv.call_deadline: Option<Instant>` and `CallEnv.background_task: Option<Uuid>` (set for every background execution, `bg.is_some()`); `body.rs` builds it from the turn's `deadline_at` (threaded from `run_turn_body`), `turn/agent/run.rs` from the run deadline. `dispatch_tool_call` receives `CallBounds`. |
| `gateway/mod.rs` `GatewayState` | Field `capability_tool_timeout_max` (default 120 s) with a `with_` setter; set from config in `server/wiring.rs`. `MCP_REQUEST_DEADLINE` and its test are unchanged. |
| `gateway/mcp.rs` `dial_call` and `dial_timeout` | LT9. The `stretch_deadline` guard lives to the end of the dial; `timeout` is `min(effective, remaining - 1 s)`; a Timeout still ends as `CODE_CALL_TIMED_OUT` and the same text. The caller's own HTTP client must wait at least `effective + 13 s` (documented). |
| `server/wiring.rs` | `HttpMcpClient::with_extra_roots(CAPABILITY_CALL_TIMEOUT, ..)` and `with_progress_sink(Arc<DbProgressSink>)`; the gateway's `HttpMcpClient::new(CAPABILITY_CALL_TIMEOUT)` has no sink. |
| Unchanged | `turn/hooks.rs`, `turn/delegation.rs` `service_delegation`, `lifecycle.rs`, `task/sweep.rs`, `task/events.rs`, `gateway/mcp.rs` `identity_for`, `callee_identity` (identity token, verified when the request starts, 60 s on the turn path) and `mint_child` (a nested call's own delegation never outlives the outer call's delegation; a callee that outlives it loses its gateway access, documented). |

The turn path is also bounded by `KUBECLAW_TURN_MAX_SECONDS` through `left`; the run path by the run deadline; neither bound is applied to a call that is not extended.

### 6.2 Cancel on timeout (LT12)

In `call_route` the guard is armed before the request; after `send_with_id` returns, `disarm_cancel()` runs unless the error classifies as `ErrorClass::Timeout` or `ErrorClass::InvalidResponse`. The guard then drops at the
end of `call_route` with the cancel armed and its spawned task sends `notifications/cancelled` (reason `tool call timed out`, or `tool call failed` for an `InvalidResponse`) and then the `DELETE`. `SessionGuard.cancel_request_id`
becomes `Option<(u64, &'static str)>`; `cancel_body(request_id, reason)`; the doc comment on `SessionGuard` ("disarmed the moment `send` returns, success or error") is rewritten.
A gateway call cut by the `/mcp` deadline or by `within` is a dropped future and keeps the reason `turn cancelled` (stated in the docs).

### 6.3 Progress (LT14 to LT19)

1. `call_route` allocates `id`, then sets `params._meta.progressToken = id`.
2. `send_with_id` reads chunks, counts bytes against `MAX_RESPONSE_BYTES` (progress events excepted, LT15), and feeds an SSE body to `SseDecoder` (`capability/sse.rs`: CR, LF and CRLF may split across chunks; events end at a blank line; `data` lines join with `\n`; the same field rules as `decode_sse_response`). Each decoded message is one of `Answer`, `Progress { progress, total, message }` (token equals `id`), or ignored. The answer ends the read: the stream is dropped and later bytes are not read.
3. With a relay (`ProgressRelay { sink, task, tool, debounce }`, built only when `call.progress_task` is Some and the client has a sink), a `Progress` is turned into a note and offered to `Debounce` (pure, time injected). The read loop uses `select!` over the next chunk and the held message's flush time, so the trailing message is written when its window ends.
4. `trait ProgressSink { async fn record(&self, task: Uuid, note: &str) -> ProgressWrite }` (`Recorded`, `RateLimited`, `NotRunning`, `Failed`) is implemented by `DbProgressSink { pool }`, which calls `set_run_progress_note`. Outcomes count as `recorded`, `debounced` (merged in memory, or `RateLimited`), `dropped` (no task, `NotRunning`, `Failed`, a notification that is ignored: malformed, another token or past the progress budget).
5. Two parallel long calls of one run share the one note; the `<tool>:` prefix says whose it is, and the last write wins.

Progress that arrives on a response that is not a stream cannot exist; a capability that never streams still works (the token is ignored). Streaming data also resets the idle-timeout hops (auth proxy, broker) between the coordinator and the tool.

### 6.4 In-line background tools in background runs (LT20 to LT23)

- Admission: `admit_core` (mode background) and the restart in `task/agent.rs` pass `EffectiveRules { inline_background: true, .. }`; `effective_tools` keeps a registry tool with `background_deadline_seconds.is_some() && !background_reporting` only then. A restarted run still keeps only the names stored at admission, so an upgrade never widens a run in flight.
- Listing: `run.rs` strips `BACKGROUND_TOOL_SUFFIX` from the description of such a tool.
- Dispatch: section 4 LT21. The refusal of LT22 and the volumes check come before any Job is created. The result, redaction and the output cap are the foreground path's; the failure codes are the foreground ones (`tool_timeout` on `JobResult::Timeout`).
- Concurrency and capacity: the run's inner permit, held for the whole Job, is the only limit. A run that starts two in-line tools in one reply runs them serially unless the tool is `parallel_safe` (unchanged rule).

### 6.5 The iteration ceiling (LT24 to LT26)

`config.rs` parses the variable (`parse_agent_max_iterations`) and the ceiling reaches `AgentRunLimits` (run clamp in `turn/agent/run.rs`) and `AgentLimits` (profile PUT in `admin/validation.rs`, view in `admin/agent_routes.rs`).
`turn/body.rs` is untouched. The OpenAPI `max_iterations` property has no bounds today (`integer()`); the new `effective_max_iterations` property is an integer in the profile component.

## 7. Config table, validation and admin surface

| Variable | Default | Range | Parser | Config field | Read by |
|---|---|---|---|---|---|
| `KUBECLAW_CAPABILITY_TOOL_TIMEOUT_MAX_SECONDS` | `120` | `120..=3600` | `parse_bounded_seconds` via `parse_capability_tool_timeout_max` | `capability_tool_timeout_max_seconds: u64` | `TurnControl`, `GatewayState`, `AdminState` (`with_capability_tool_timeout_max_seconds`) |
| `KUBECLAW_AGENT_MAX_ITERATIONS` | `25` | `1..=100` | `parse_bounded_seconds` via `parse_agent_max_iterations` | `agent_max_iterations: u32` | `AgentRunLimits.max_iterations`, `AgentLimits.max_iterations` |

Both are digits-only, startup errors name the variable, both appear in the env-name list of `config.rs` (`docs_env_reference`) and in the debug output of `Config` only if the neighbouring fields do.

Manifest and schema: `manifest-capability.schema.json` gains

```json
"tool_timeouts": {
  "type": "object", "maxProperties": 256,
  "propertyNames": { "pattern": "^[A-Za-z0-9_-]{1,64}$" },
  "additionalProperties": { "type": "integer", "minimum": 1, "maximum": 3600 }
}
```

`docs/openapi.json` is regenerated from it (the three manifest components). Rust: `CapabilityManifest.tool_timeouts: BTreeMap<String, u32>` with `#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]`; `put_capability_with_principal` and `CAPABILITY_COLUMNS` carry it; `CapabilityRow` and its two SELECTs carry it. Every struct literal of both types in tests gains `tool_timeouts: Default::default()`.

PUT checks (`admin/registry_routes.rs`): after `tools_errors`, `validation::tool_timeouts_errors` returns `tool_timeouts names {name}, which tools.allow does not list` (400 `invalid_manifest`, field `tool_timeouts`) for the first key (in name order) that `tools.allow` omits. Warnings, appended with the existing ones:

- `tool_timeouts.{name} is {value} s, above the operator ceiling {ceiling} s; calls are limited to {ceiling} s`
- `tool_timeouts.{name} names a tool the last listing does not contain` (against the stored surface, none when the surface is absent or partial, as `tools_surface_warnings`)
- upstream capability only: `tool_timeouts on an upstream capability: the broker cuts a call that sends no data for 60 s; send progress notifications at least that often`

`log_capability_put` gains `tool_timeouts = <count>` and an INFO line (`admin registry tool timeouts changed`) when the stored set differs from `stored_before`.

Profile PUT: `agent_profile_errors` takes the ceiling from `AgentLimits.max_iterations` (`int_field("max_iterations", 1, max)`); the view adds `effective_max_iterations`.

## 8. Metrics and exact texts

Metrics (`CounterVec`, rendered by `metrics::render_all`, listed in its test):
- `kubeclaw_capability_call_timeouts_total{capability,extended}`: a `tools/call` that ended in the `Timeout` class on the turn or gateway path; `extended` is `true` when the `tools/call` request itself (not an earlier request of the call) ran under an effective timeout above 120 s.
- `kubeclaw_capability_progress_total{outcome}`: `recorded`, `debounced`, `dropped` (LT17).

Model-visible
- A timed-out call, default timeout: unchanged, `capability tool <name> failed: timeout`.
- A timed-out extended call (only a timeout of the `tools/call` request itself; an earlier phase keeps the default text): `capability tool <name> failed: timeout after <T> s; the call may or may not have completed. Check before repeating it.` (`T` is the effective timeout in whole seconds.)
- An in-line background tool with too little run time: `This tool needs more run time than is left; it was not started.`
- The in-line tool's description loses ` (runs in the background: returns a task id now; the result arrives later as a follow-up)`; nothing is added.
- Progress is never shown to the model. A resumed call: the existing `The coordinator restarted while this tool call was in progress; it may or may not have completed. Check before repeating it.`

Admin- and engine-visible
- The three PUT warnings and the one refusal of section 7; the profile refusal `max_iterations must be an integer from 1 to <max>`.
- The cancel reason on the wire: `tool call timed out`.
- Gateway nested timeout: unchanged, `the capability did not answer in time` (`timed_out`).
- Run view (gateway and list items): `"progress": {"note": "<tool>: <message>", "at": "<rfc3339>"}` or `null`.
- Profile views: `"effective_max_iterations": <int>`.

## 9. Amendments to the earlier specs (one cross-reference line each)

- `docs/specs/2026-11-12-v2-capability-call-timeout-120s.md`: 120 s remains the default and the timeout of every request except a declared tool's `tools/call`; see this spec.
- `docs/specs/2026-11-21-v2-subagents.md` (the run tool set rule): a background registry tool without `background.reporting` is offered to a BACKGROUND run and runs in-line; every other exclusion stands.

## 10. Docs to change

- `docs/capability-author-guide.md`:
  - section 5i, "120 seconds per request, body included": the 120 s is the default; add the manifest field, the ceiling and the 60 s upstream gap; delete "There is no per-capability setting".
  - the "Cancellation is separate from the timeout" bullet: a timed-out call now sends `notifications/cancelled`; the last sentence ("Work that can take longer than 120 s belongs in a background task") becomes a choice: a declared long tool, or a task.
  - section 5f (long work): progress notifications (`progressToken`, `notifications/progress`, 10 s, 200 characters, background runs only, never extends a timeout) and the idempotency advice on `kubeclaw/tool_use_id`.
  - the manifest field table (near `parallel_tools`): a `tool_timeouts` row; the gateway text that says a nested dial gets `min(120 s, time left - 1 s)` (section 4 of the guide): `min(the tool's timeout, time left - 1 s)`.
  - 5p: "minus every background registry tool" and the `max_iterations` (1 to 25) sentences; "Porting an agent framework", "Limits that matter to an engine": the iteration ceiling, the tool timeout, in-line background tools and progress.
  - the gateway run view in 5q: the `progress` member.
- `docs/tool-author-guide.md`, "Calls from a subagent run": the `declares background` bullet becomes "a foreground run is offered no background tools; a background run runs one in-line (no `background.reporting`), waiting up to the effective deadline".
- `docs/INSTALL.md`: both variables in both variable tables (the one that lists `KUBECLAW_BACKGROUND_JOB_MAX_SECONDS` twice); the subagent section's "up to 25 iterations each" cost sentence; a "Long-running tools" paragraph (capacity: a long call holds a gateway or turn slot for its duration, in-line tools hold the run's inner permit; the drain and failover limits; old replicas cut at 120 s); "Upgrading to per-tool call timeouts (migration 0124)"; the metrics.
- `docs/ADMIN-API.md`: the capability manifest field table (`tool_timeouts`) and the agent profile section (`max_iterations`, `effective_max_iterations`).
- `docs/PROJECT-STATE.md`: the risks of section 12, numbered from the next free number (find it with `grep -n '^5[0-9][0-9]\. ' docs/PROJECT-STATE.md`; another change takes numbers first, so re-check before writing), the status row and "Current numbers" (migration 0124, two variables). Move the highest-risk pins together: `e2e/tests/docs_governance.rs`, `e2e/tests/docs_runtime_safety.rs` and the "unexpected risk" pin in `e2e/tests/install_render.rs`.
- `CHANGELOG.md` `[Unreleased]`: Added (`tool_timeouts`, progress, in-line background tools, the two variables, the metrics); Changed (a timed-out call now cancels the call; `_meta.progressToken` on every `tools/call`); Operator change (migration 0124, full stop in active mode).
- Stale text: the comment on `HttpMcpClient::new`; the `SessionGuard` doc comment; `delegation_ttl` doc ("the call timeout + 5 s").
- Doc pins: `e2e/tests/docs_issues_91_117.rs` pins "no per-capability setting" and must change with the guide; a new `e2e/tests/docs_long_running_tools.rs` pins the new statements and is added to `docs/DOC-TESTS.md`; `docs_env_reference`, `docs_derived`, `docs_admin_api` and `docs_openapi` are run, and `docs/openapi.json` regenerated.

## 11. Test plan

### 11.1 Unit (no database)

- `capability/mod.rs`: `effective_call_timeout_table` (no declared value = default; declared below, equal to and above the default; ceiling below the declared value; ceiling equal to the default; `left` below the default for an extended call keeps the default; a non-extended call is never clamped; zero left); `delegation_ttl_for_is_the_timeout_plus_five` and the unchanged `delegation_ttl_is_the_call_timeout_plus_five_seconds`; `call_context_meta_excludes_timeout_and_progress_task`.
- `capability/mcp.rs`: `request_timeout_is_per_request` (a default of 300 ms cuts `initialize`; a `call_timeout` of 3 s lets a 1 s `tools/call` through); `progress_token_is_sent_and_equals_the_request_id` (also for an upstream route after `strip_kubeclaw_meta`; `strip_kubeclaw_meta_removes_only_reserved_keys` unchanged); `timeout_arms_the_cancel_with_its_own_reason`; `a_failure_while_the_body_streams_arms_the_cancel_with_the_failed_reason`; `the_answer_ends_the_read_even_when_the_stream_stays_open`; `response_and_other_errors_disarm_the_cancel`; the existing SSE decoder tests pass through the one-shot wrapper.
- `capability/sse.rs`: `decoder_matches_the_buffered_decoder_on_every_existing_case`; `decoder_handles_crlf_split_across_chunks`; `decoder_counts_other_notification_bytes_against_the_cap`; `progress_notifications_do_not_count_against_the_response_cap`; `progress_beyond_its_own_budget_is_ignored_and_never_fails_the_call`; `a_null_progress_message_is_an_absent_one`; `decoder_ignores_other_tokens_and_malformed_progress`; `decoder_fails_on_a_non_json_data_line_as_before`; `decoder_rejects_invalid_utf8_split_across_chunks`; `answer_ends_the_parse_but_later_bytes_still_count` (the body type; the read loop stops at the answer).
- `capability/progress.rs`: `debounce_writes_first_then_once_per_window_last_wins`; `debounce_flushes_a_held_message_at_window_end`; `debounce_drops_a_held_message_at_call_end`; `a_final_refusal_resets_the_retry_so_the_next_held_note_gets_its_own`; `note_text_table` (message, total, none; control characters; clipping at 200 with `…`; empty after trim yields no note).
- `config.rs`: both parsers (default, bounds, non-digits, empty, signs), the two names in the env list.
- `admin/validation.rs`: `tool_timeouts_errors_name_the_first_key_allow_omits`; `tool_timeouts_warning_texts`; `profile_max_iterations_bound_follows_the_ceiling`.
- `turn/agent/mod.rs`: `effective_tools_keeps_inline_background_only_when_asked` (reporting tool excluded; foreground and direct-call rules unchanged); `effective_tools_never_offers_a_background_tool_that_mounts_volumes_in_line`; `inline_timeout_table` (manifest below and above the operator maximum, run time left below, the `i32` clamp, the 10 s floor).
- `registry.rs`: `tool_timeouts_from_db_is_lenient` (non-object, bad key, 0, 3601, a string value).
- `gateway/mcp.rs`: `dial_timeout_uses_the_tool_timeout_and_the_stretched_deadline`; `MCP_REQUEST_DEADLINE` test unchanged.

### 11.2 Integration (real Postgres, wiremock capability, fake job runner)

Store (`crates/store/tests/long_running_tools.rs`): migration 0124 (column default `{}`, CHECK refuses an array, profile CHECK accepts 100 and refuses 101, old rows unchanged); `put_capability` round-trips `tool_timeouts` and a re-put with an identical set is `manifest_changed: false`; a statement shaped like the old upsert leaves the column untouched; `set_run_progress_note` (recorded; second write within 10 s `RateLimited`; ended task, past-deadline task and missing row `NotRunning`; the note never changes `status` or `deadline_at`; a note failing `valid_description` is refused by the caller's check).

Coordinator (`crates/coordinator/tests/long_running_tools.rs`):
- `slow_tool_with_manifest_value_succeeds_past_the_default` (client default 300 ms, declared 3 s, ceiling 3 s, capability answers at 1 s); `without_a_manifest_value_the_same_tool_times_out`; `ceiling_below_the_declared_value_clamps`; `timeout_sends_cancel_then_delete_with_the_timeout_reason` (the wiremock records the order); `extended_timeout_text_and_counter`; `default_timeout_text_is_unchanged`.
- `turn_clamps_an_extended_call_to_the_turn_deadline`; `background_run_clamps_to_the_run_deadline`; `delegation_outlives_the_extended_call` (the minted token's `exp`).
- `gateway_nested_extended_call_stretches_the_deadline` (the `/mcp` request outlives 133 s scaled by `with_mcp_deadline`); `gateway_nested_call_without_value_keeps_the_client_default`.
- `progress_reaches_the_run_task_note` (a background run, SSE with three notifications, the note and `progress_at` set, the run view `progress` equals it); `progress_is_debounced_to_one_write_per_window`; `foreground_run_and_turn_drop_progress_and_count_it`; `progress_for_another_token_is_ignored`; `background_run_without_approvals_still_records_progress_and_runs_inline_tools` (a capability-started run without `approvals: true`, so `parked` is None: the note is written and the in-line background tool runs); `progress_does_not_extend_the_timeout`; `progress_note_is_cleared_of_control_characters`.
- `background_tool_runs_in_line_in_a_background_run` (fake runner records `timeout_seconds` = effective value and `activeDeadlineSeconds`; no task row, no `background::start`); `reporting_background_tool_stays_excluded`; `foreground_run_never_gets_a_background_tool`; `direct_tool_call_never_gets_a_background_tool`; `inline_tool_with_little_run_time_is_refused_fixed_text`; `run_cancelled_mid_job_deletes_the_job` (fake runner records the delete); `inline_tool_output_and_failures_are_handled_like_a_foreground_tool` (the output rules redact and withhold the in-line output as a foreground tool's); `a_background_tool_that_mounts_volumes_is_not_offered_and_creates_nothing`; `an_inline_tool_is_not_counted_against_the_background_job_cap`; `parallel_capability_calls_each_get_the_timeout_and_the_progress_task`; and in `agent_resume.rs` `a_resumed_background_run_is_still_offered_and_runs_a_background_tool_in_line`. `turn::tests::only_a_timeout_in_the_call_phase_gets_the_extended_text_and_label` covers the call-phase rule.
- `iteration_ceiling_raises_a_runs_limit` (profile 40, ceiling 50: 40 iterations then `max_iterations`); `profile_above_a_lowered_ceiling_is_clamped_with_one_warn`; `profile_put_refuses_above_the_ceiling_and_the_view_shows_effective_max_iterations`; `conversation_turn_cap_stays_25`.
- Existing binaries that encode old behaviour and are run too: `capability_mcp`, `capability_health`, `capability_background_runs`, `rich_results`, `subagents`-style run tests that assert a background tool is not offered, the gateway pipeline tests and `docs_openapi`.

### 11.3 Cluster e2e (`e2e/tests/long_running_tools.rs`, one file)

- `slow_capability_tool_in_a_capability_started_run`: the echo reference capability gains `slow_progress` (`seconds` up to 300, one `notifications/progress` per second as SSE, then the result). The coordinator manifest of the e2e overlay sets `KUBECLAW_CAPABILITY_TOOL_TIMEOUT_MAX_SECONDS=300`; the test registers `echo` with `tool_timeouts: {slow_progress: 200}`, starts a capability-started run whose script calls `CALL_TOOL:echo__slow_progress:{"seconds":130}`, and asserts the run completes (a call above the 120 s default), the gateway run view shows a `progress` note while it runs, and the cancel path: a second run cancelled mid-call leaves the capability a `notifications/cancelled`. It takes about two and a half minutes, so it is its own file and its own shard.
- Gate map: `crates/store/migrations/0124* @full`; the token `long_running_tools` appended to the lines of `crates/coordinator/src/capability/*`, `crates/coordinator/src/turn/mod.rs`, `crates/coordinator/src/turn/agent/*`, `crates/coordinator/src/gateway/mcp.rs`, `crates/store/src/registry.rs`, `crates/store/src/task.rs`, `reference/capability-echo/*` and `e2e/manifests/capability-echo.yaml` (an existing `capability*` entry stays).
- The cluster run has not been done at the time of writing; the integration level is the evidence until it is. The iteration ceiling and in-line background tools have no cluster case (integration with the fake runner is the evidence).

## 12. Rollout, residual risks and implementation order

Rollout
- Migration 0124 is additive (a defaulted column, a widened CHECK), but a release that carries a migration is a full stop in active (HA) mode (`release_gate.rs`: a new replica waits while a live peer runs another schema): scale to 0, apply, scale up. A coordinator older than this release that is still running (a stalled roll, or a rollback) cuts every call at 120 s and ignores `tool_timeouts`; do not register a manifest with `tool_timeouts` (an old replica refuses it) or raise the variables until the roll is done. Do not PUT capability manifests through an old replica after the new one wrote `tool_timeouts`: its PUT keeps the column but its GET does not show it.
- Defaults change nothing but LT28's two wire facts.

Residual risks (numbered after the highest existing risk, see section 10)
- A drain, a failover or a lease self-stop cuts a minutes-long call; the capability may have finished the work. The resumed run or turn is told it may or may not have completed. Engines key side effects on `kubeclaw/tool_use_id`, or use a start-and-poll handle for work longer than the drain window (the drain is 120 s by default).
- A long call holds its permits for its whole life: a gateway `/mcp` in-flight slot (up to the ceiling plus 13 s) and the turn or run slot. A deployment that raises the ceiling and runs many long nested calls can exhaust the gateway pool; no new limiter was added.
- Progress is best effort: 10 s granularity, one note per run (parallel calls overwrite one another), 200 characters, background runs only, lost when a message is still held at the end of a call; it is not a status.
- An in-line background tool is not counted against `KUBECLAW_BACKGROUND_JOBS_MAX` and is limited only by the run's inner permit. A graceful drain deletes the Job and loses its work; a hard kill leaves the Job to its deadline while a resumed run may start another (two Jobs for a while). No sweep exists for that case.
- Satellites keep their own limits: the broker cuts an upstream that sends no data for 60 s (progress notifications count as data); the auth proxy's `PROXY_TIMEOUT_SECS` (default 120) is an idle limit; the conformance kit's own client waits 120 s for a request, so it cannot exercise a declared long tool; a capability that calls the gateway must wait at least the tool's timeout plus 13 s itself.
- A nested gateway call's delegation never outlives the outer call's: a nested callee's child delegation lives only as long as its caller's token (`mint_child`), so an extended nested call can outlive it, and the callee's own gateway calls then fail mid-call.
- Raising `KUBECLAW_AGENT_MAX_ITERATIONS` raises the most model calls one run can make (cost stays bounded by the token budgets, usage budgets and the run deadline). A stored profile above a lowered ceiling is clamped silently at run time (one WARN) and shows `effective_max_iterations`.
