# v2 nested-result guards

Status: built; the cluster e2e (`e2e/tests/mandatory_hook_scope.rs`, `e2e/tests/guard_hooks.rs`) passes. Date 2026-12-29. Base: `main`. Paths are relative to the repository root. It adds no migration, no environment variable, no manifest member, no `hook_config` key, no RBAC rule and no chart value. It adds one counter, three optional members of the `on_tool_result` guard input, one new accepted risk and one amended risk (586), one new source-scan test, one new docs test file and changes to the capability author guide, INSTALL, PROJECT-STATE and CHANGELOG. It supersedes two statements of earlier specs: decision C8-2 of `docs/specs/2026-12-07-v2-tool-execution-hardening.md` ("`on_tool_result` on nested results ... not built") and requirement GC26 of `docs/specs/2026-12-26-v2-guard-coverage.md` ("documented, not built").

Numbers that depend on what merges before this change are marked "verify next free number at rebase": the new risk (provisionally 613) and, if any other change lands first, the highest-risk pins. There is no migration in this change.

## 1. Context and request

A capability that keeps its own planner loop in its pod (an agent engine) calls other capabilities through the gateway's `/mcp`. The gateway shows each such call to the `on_tool_call` guards before it dials the callee. The callee's result then goes straight back to the caller. Only an output rule stored with `apply_to_nested: true` filters it. A native run (a model turn, a subagent run, a run a capability started) does not have this gap: its results pass the output rules and then every `on_tool_result` guard. The guard-coverage work documented the gap (GC26, risk 586) on the assumption that engines which loop in a pod were rare. They are not.

The request: every `on_tool_result` guard judges nested `/mcp` results, with the verdicts it has for native results. The user dropped the opt-in that an earlier draft had (`hook_config` `apply_to_nested` for guards): the guard kinds a deployment has registered start receiving nested results, and a guard must handle them (the input says so). There are no current deployments, so no rollout handling is designed. The output rules' own `apply_to_nested` (default false) is unchanged.

## 2. Facts the design rests on (verified in the tree)

- **The nested call path.** `crates/coordinator/src/gateway/mcp.rs`: `tools_call_steps` runs `plan_call`, then `checked_call` (check phase, breaker, listing, argument check, the charge), then `after_charge`, which runs `guard_phase` (`on_tool_call`), the approval step and `dial_call`. `dial_call` dials the callee, validates `structuredContent`, applies the nested output rules (`gateway/nested_rules.rs`, `filter_nested`), prepends the `arguments were modified by guard <cap>` note and returns the value. `tools_call` wraps it into the JSON-RPC answer. The answer is one JSON body; the gateway does not stream `/mcp` results.
- **The guard machinery is host-independent.** `turn/hooks.rs`: `run_phase_in(env, subject, kind, payload)` takes a `GuardEnv` and a `GuardSubject` and serves both the turn and the gateway. `run_gateway_tool_call_hooks` is its gateway entry for `on_tool_call`; `Payload::ToolResult` and `combine_tool_result` already exist for the turn. `GuardSubject.skip_capability` makes the caller's own guard skip its own call. Row selection (hook declared, scope `granted` or `all`, authorisation, size ceiling, identity and delegation mint, budget, `on_error`) is inside `run_phase_in`.
- **Verdicts.** `combine_tool_result`: deny wins (the first denying guard by name), then a closed failure, then one valid `replace`; two valid replaces withhold the result (`result_ambiguous`). The fixed texts are `tool result withheld by <cap>` and `tool result withheld: guard <cap> unavailable`. `apply_verdict` builds the replacement as `{content: [text], isError: <original>}` and the withhold as `{content: [text], isError: true}`.
- **The native order** (`turn/mod.rs`, `finish_call`): output rules on the raw result, the rewrite note prepended, the `on_tool_result` guards, then a second output-rule pass over a guard's replacement text, then the rewrite note again, then the result is used.
- **The deadline.** `run` in `mcp.rs` holds one request deadline; `stretch_deadline(by)` lengthens it and refunds what was not used when its guard value drops. The call phase takes `stretch_deadline(2 * longest guard budget)` (`run_mcp_guards`, C10 D5). `dial_timeout` bounds the dial by what is left minus one second. `deadline_remaining()` reads the rest.
- **Pinned dispatch sites.** `crates/coordinator/tests/dispatch_source_scan.rs` pins that `dial_call` has one caller (`after_charge`), that `guard_phase` comes before it, and that raw capability client calls in the gateway sit inside `dial_call`.
- **What the docs say today.** The guard section of the author guide has matrix rows "A nested `/mcp` call, user mode / task mode / service mode" with `on_tool_result` = `no`, a gap row and recipe 2 ("Only a rule reaches a nested result"); `docs/INSTALL.md` and 5n-1, 5n-4 say that `/mcp` is guarded only by `on_tool_call`; PROJECT-STATE risk 586; `e2e/tests/docs_guard_coverage.rs` pins all of it.
- **Notices.** A native guard's `_meta["kubeclaw/notice"]` goes to the turn's notice trail (`TurnTrail`), which belongs to the live turn. The gateway holds no handle on a turn's trail (`LiveTurns` exposes the end watch, the inner semaphore and call binding, not the trail).

## 3. Requirements

| # | Area | Requirement |
|---|---|---|
| NR1 | When | After the callee answers a nested `/mcp` `tools/call`, in user, task and service mode, every `on_tool_result` guard in scope judges the result before the caller receives it. Order: structured-content validation (unchanged), nested output rules (`filter_nested`, unchanged, still only rules with `apply_to_nested`), the rewrite note, the result guards, the rewrite note again, the answer. The guards run once per call that reached the callee and got an answer, an `isError: true` answer included (the guard input carries `is_error`). A result the gateway itself produces (a refusal, `capability call failed`, a dial timeout, a cancel, the deadline, a structured-content mismatch) is fixed gateway text, not callee output, and is not shown to a guard. |
| NR2 | Selection | The guards are selected exactly as in the nested `on_tool_call` phase: a capability that declares `kubeclaw.on_tool_result` (either spelling), authorised for the principal (`granted`: `invoke capability:<guard>` under the channel ceiling or, in service mode, held by `svc:<caller>`; `all`: every principal), the caller's own guard never judges its own call (exact name), `KUBECLAW_GATEWAY_SERVICE_GUARDS=off` turns the result phase off in service mode together with the call phase, and the same hop rule applies, which includes the `guard_hops_required` gate (see section 8). The two phases share one construction of the guard environment and subject so they cannot drift. |
| NR3 | Guard input | The `on_tool_result` arguments gain three optional members, present only for a nested result, and the closed enum of `turn_kind` gains `gateway`: `turn_kind: "gateway"` (the marker that the call was nested, as for `on_tool_call`), `calling_capability` (the caller's capability name, absent when the caller is a tool Job), `capability` and `raw_tool` (the callee and the tool as it lists it, together, as for `on_tool_call`), and, under a task delegation that has a target scope, `task_id` and `target_scope` together, as the nested `on_tool_call` input has them. `tool` is the qualified `<callee>__<tool>`; `source` is `capability`; `is_error` is the callee's. Native results never carry the new members and the schema rejects them without `turn_kind: "gateway"`. Tool arguments are never sent. |
| NR4 | Content | As for a native result, `content` (the raw MCP content array after the output rules) reaches only a guard whose `hook_config` has `include_content: true`. A nested result may carry `structuredContent` that the caller receives, so for the same guards, and only with `include_content`, the input also carries `structured_content` (the value after the output rules). Without `include_content` a guard sees metadata only and can still deny or replace. The 8 MiB inline ceiling applies to the whole payload of the row: over it is that row's failure under its `on_error`, as native. |
| NR5 | Verdicts | The combination is `combine_tool_result`'s, unchanged. `pass`: the caller gets the result as it was (structured content and non-text blocks included). `replace`: the caller gets `{content: [<replacement text>], isError: <original isError>}`; `structuredContent` and every non-text block are dropped. `deny`: the caller gets an `isError: true` result with the fixed text `tool result withheld by <guard>`, tagged `guard_refused` for the metric and the activity event, and the callee's result is never returned. A closed failure (the guard errored, timed out, was unreachable, answered an `isError`, or could not be minted a token) is `tool result withheld: guard <guard> unavailable`; an open failure passes and is logged. Two valid replaces withhold (`result_ambiguous`). The texts are the native ones; they name the guard. |
| NR6 | Rules and replacement | A guard's replacement text goes through the nested-scope output rules once more, like the native second pass: a withhold outcome becomes the fixed withheld result, a redaction replaces the text. A result that the first rule pass withheld stays the fixed withheld result whatever a guard answers (a `replace` over it does not bring text back). With no `apply_to_nested` rule for the tool both passes are no-ops. |
| NR7 | Failure closed | The original result reaches the caller on no path other than `pass` (or an open failure): a deny, a closed failure, an ambiguous replace, a guard timeout, a payload over the ceiling, a manifest read error (`Internal`, 500), a dropped future (a cancel of the call) and a result over the replacement ceiling each end without the original. A guard phase infrastructure error answers `Reason::Internal`, as the call phase does. |
| NR8 | Deadline | The result phase stretches the request deadline the way the call phase does: `stretch_deadline(2 * L)` where `L` is the longest `budget_secs` among the `on_tool_result` rows a result may be shown to (every manifest declaring the hook, less the caller's own; an upper bound, as for the call phase). The stretch is taken before the first await after the dial returns, held until the verdict is applied, and refunded for what was not used, also on drop. A slow callee that answered inside its own timeout therefore still leaves the guards their budgets and is not refused for lateness under `on_error: closed`. Each guard runs under its own budget, concurrently, so the phase lasts at most `L`; the factor 2 is the call phase's, kept so both phases follow one rule. The result phase is not under the task or turn end watch (the dial is); it is bounded by `L`. |
| NR9 | Budget and charge | The call is charged once, before the guards, as today: one nested-call unit (per turn or per task, `KUBECLAW_GATEWAY_MAX_NESTED_CALLS_PER_TURN` and `_PER_TASK`) and one `tool_invocation` quota unit. The result phase charges nothing, per call or per guard. Guard hook calls draw on neither. The hop rule is the call phase's: the delegation handed to a result guard carries `guard_hops` of the judged call plus one, and a guard that calls `/mcp` through it is guarded in turn up to `MAX_GUARD_HOPS` (`guard_chain_too_deep` above it). |
| NR10 | Notices | A nested result has no user turn to carry a notice (the trail is the live turn's). In every mode a result guard's `_meta["kubeclaw/notice"]` is dropped and counted in `kubeclaw_gateway_nested_result_notices_dropped_total` (one per dropped notice, no labels); it never reaches the user, the caller or a log line with text. Native notice rules are unchanged. |
| NR11 | Audit, metrics, activity | Deny, replace, closed failure and ambiguous replace write the native guard audit rows (`result_denied`, `result_replaced`, `result_guard_failed`, `result_ambiguous`) through `write_guard_audits_in_run`, with the call's audit id (the turn id, `task:<id>` or `service:<capability>`) and `via` `gateway:<via>`, which is what marks them nested; no new column or reason. A deny is counted in `kubeclaw_gateway_tool_calls_total{outcome="guard_refused"}`; a replace by the result's `isError` as today. The nested activity event (turn mode) carries the result after the verdict, `refused_by: guard` for a deny, and `filtered` as the larger of the first and second rule pass. |
| NR12 | Own guard and switch | A capability's own `on_tool_result` guard never sees the result of its own call (a separate guard capability is the lever, risk 499). `KUBECLAW_GATEWAY_SERVICE_GUARDS=off` leaves service-mode results unguarded as it leaves service-mode calls. Both are in the guide's gap table. |
| NR13 | Size and streaming | `/mcp` results are not streamed, so a guard sees the whole result or a size failure; there is no partial view. A result over the inline ceiling for an opted-in guard follows that guard's `on_error`. A replacement over `MAX_RESPONSE_BYTES` is a failure of that guard (the judge's rule). |
| NR14 | Native paths | A native run's result path, the follow-up delivery of a task result and the hook input of a native result are unchanged byte for byte (no new member appears in them). The existing pins on them stay green. |
| NR15 | Dispatch pin | `dispatch_source_scan.rs` gains a scan: in `after_charge` the result phase function has exactly one call, after the one `dial_call(` and before the function returns the value, and no other function in `gateway/` calls it or calls `run_gateway_tool_result_hooks`. |
| NR16 | Schema | `crates/proto/schemas/hook-on-tool-result-args.schema.json` gains the optional members of NR3 and NR4 and the `gateway` value, keeps `additionalProperties: false`, requires `capability` with `raw_tool`, `task_id` with `target_scope`, and allows `calling_capability`, `capability`, `raw_tool`, `task_id`, `target_scope` and `structured_content` only with `turn_kind: "gateway"`. The conformance suite's C17 sample payload for the hook still validates. |
| NR17 | Docs | The author guide: the matrix rows for nested user, task and service mode show `on_tool_result` = `yes`; the gap row for nested results becomes the residual (the caller's own guard, the service switch, dropped notices, a down closed guard withholds nested results); recipe 2 and recipe 1's input list; 5n-1 ("What you receive", "What is guarded"), 5n-4 ("What mandatory does not cover", items 1 and 2), the "Guarding an agent engine" opening paragraphs and a new recipe (an engine guard for results) are rewritten with identical statements; INSTALL's guard bullets and its metric table; PROJECT-STATE status row, "Current numbers" bullet, risk 586 amended and one new risk; CHANGELOG. |
| NR18 | Tests | Section 7: unit, integration against Postgres with the real gateway router, the source scan, the docs test file and the two cluster cases (compile-checked only by the builder). |
| NR19 | Hygiene | Requirement ids `NR1` to `NR19` appear only in this spec and in `e2e/tests/docs_nested_result_guards.rs`. No local path, branch name, commit id, review id or banned word appears in committed text. |

## 4. Behaviour by mode

| | User mode (turn delegation) | Task mode (task delegation, incl. job-derived) | Service mode (the capability's own token) |
|---|---|---|---|
| Principal | the user | the task's user | `svc:<capability>`, no channel |
| Guards that judge | `all`, and `granted` for a user who holds the grant under the channel ceiling | same, for the task's user | `all`, and `granted` when `svc:<caller>` holds `invoke capability:<guard>`; none with the switch `off` |
| Guard input | NR3, `calling_capability` the caller, no `task_id` | NR3 plus `task_id` and `target_scope` when the task has a scope | NR3, no scope members |
| Notice | dropped and counted (NR10) | same | same |
| Audit id | the turn id | `task:<id>` | `service:<capability>` |
| Ask | none: a result guard has no `ask` verdict (an `ask` answer is a failure of that guard, as native) | same | same |

The caller's own guard is skipped in every mode. A callee that is itself a guard is judged by its own hook like any other capability (the call phase already does this).

## 5. Data and flow

### 5.1 The result phase

`dial_call` stops returning a bare `Value`. It returns `Dialled { value, callee_answered }`: `callee_answered` is true only for the `Ok(r)` branch of the dial (after structured validation, `filter_nested` and the first note). `after_charge` then runs:

1. `dial_call(...)` (unchanged contract otherwise; the cancel watch, the health record and the timeout exits are untouched).
2. If `callee_answered`: `result_guard_phase(state, headers, claims, principal, plan, guard_note, value)`.
   - Takes the stretch of NR8 first (no await between the dial's return and this line other than the health record, which dial_call already did).
   - Builds the guard environment and subject through the helper that `run_mcp_guards` now also uses.
   - Calls `hooks::run_gateway_tool_result_hooks`, which runs `run_phase_in` with `Payload::ToolResult`, combines with `combine_tool_result(records, MAX_RESPONSE_BYTES)`, writes the audit rows and returns the verdict and the notices.
   - Counts the notices dropped (NR10).
   - Runs the replacement through `nested_rules::filter_nested_replacement` (NR6).
   - Applies the verdict (`apply_verdict`), restores the fixed withheld form if the first rule pass withheld, prepends the rewrite note again (idempotent), updates `plan.filtered`, and returns `Ok(value)` or `Early::Tagged { code: "guard_refused", by: Guard }` for a withhold.
3. The activity and metric code that follows is unchanged.

### 5.2 The hook layer

`turn/hooks.rs` gains `run_gateway_tool_result_hooks(env, subject, call: &GatewayResult<'_>, scope) -> anyhow::Result<ToolResultHooks>` beside `run_gateway_tool_call_hooks`, `tool_result_args_for(call, turn_kind, scope)` (the gateway spelling of `tool_result_args`, as `tool_call_args_for` is for calls) and a generalised `max_gateway_guard_budget(env, subject, kind)`. `Payload::ToolResult` gains `structured: Option<&Value>` and its `tool_use_id` becomes optional (the gateway has none). The payload size accounting adds `structured_content` beside `content`. The native constructor passes `None` and `Some(id)`: its payloads are unchanged.

### 5.3 What the caller sees

| Guard outcome | The caller's `tools/call` answer |
|---|---|
| none in scope, or all pass | the result as before (rules applied, note first) |
| one replace | `{content: [replacement], isError: <original>}` (the note leads the text block list when the call was rewritten) |
| deny | `isError: true`, `tool result withheld by <guard>`; metric `guard_refused` |
| closed failure | `isError: true`, `tool result withheld: guard <guard> unavailable` |
| open failure | the result as before; failure logged and audited |
| two replaces | `isError: true`, withheld by the first by name; `result_ambiguous` |
| first rule pass withheld | `tool output withheld` whatever the guards answered |
| infrastructure error | `500 internal_error` (a typed gateway refusal, no result) |

## 6. Docs to change

- `docs/capability-author-guide.md`: the matrix cells (three rows), the nested bullets under the matrix, the gap row, recipe 2, a new recipe "A guard for nested results" (the input members, `include_content`, what to return, the dropped notice, the own-guard rule, budget and the deadline stretch), 5n-1 "What you receive" (the new members and `gateway`) and "What is guarded", 5n-4 items 1 and 2, the first two paragraphs of "Guarding an agent engine", the orchestration table cell for an orchestrator capability, and the on_tool_result args table of 5n-3's neighbour if it lists `turn_kind` values for results.
- `docs/INSTALL.md`: the guard bullets (the "What mandatory does not cover" bullet and the guard coverage bullet), the metric table row for `kubeclaw_gateway_nested_result_notices_dropped_total`, and one sentence in "Guard hooks" that nested results are guarded.
- `docs/PROJECT-STATE.md`: a status row, a "Current numbers" bullet (no migration; one counter; one risk amended and one added; highest accepted risk marked verify at rebase), risk 586 amended in place (keeps its number and the `(guard coverage)` tag, and now reads as a residual), one new risk (provisionally 613, verify next free number at rebase): a result guard adds a hop, a failure mode and a copy of the result to every nested call, and a closed guard that is down withholds nested results; with `KUBECLAW_GATEWAY_SERVICE_GUARDS=off` own-task delegations are not gated by `guard_hops` (pre-existing), so only the per-task budget bounds a guard chain.
- `CHANGELOG.md` `[Unreleased]`: Added (the guard input members, the counter), Changed (every `on_tool_result` guard now judges nested `/mcp` results; a guard registered before this change must handle `turn_kind: "gateway"`). No operator rollout section: there are no deployments.
- `docs/DOC-TESTS.md`: a line for `docs_nested_result_guards.rs`. `e2e/gate/no-cluster.txt` and `e2e/gate/baseline-durations.txt`: the new stem.

Pins that move with the text (each is edited in the docs task, not before): `e2e/tests/docs_guard_coverage.rs` (the matrix cells, the gap row, the "nested result is not shown" sentence, the source test that asserts the gateway never runs result guards, risk 586's needles and the highest-risk pins), `e2e/tests/docs_mandatory_hook_scope.rs` and `e2e/tests/docs_guard_hooks.rs` (the quoted "What mandatory does not cover" item 1 and the INSTALL copy), and any other docs test that quotes a sentence the rewrite touches (found by grep, listed in the plan).

## 7. Tests

### 7.1 Unit (no database)

- `crates/coordinator/src/turn/hooks.rs`: the gateway argument builder (members, order, `turn_kind`, scope members only for `Scoped`, `calling_capability` omitted for a tool caller), schema validation of every shape and of the rejected shapes, the row payload with and without `include_content` and with `structured_content`, the size accounting, and that the native builder's output is byte-identical to before (golden).
- `crates/coordinator/src/gateway/mcp.rs`: the stretch arithmetic helper, the withheld-stays-withheld rule, `Dialled` flags.
- `crates/coordinator/src/gateway/nested_rules.rs`: `filter_nested_replacement` (redact, withhold, no rule, leaf scope).
- `crates/coordinator/src/gateway/metrics.rs`: the new counter renders at zero.

### 7.2 Integration (real Postgres, real gateway router, `FakeCapability`)

A new `crates/coordinator/tests/mcp_tool_result_guard.rs` on the harness of `mcp_tool_call_guard.rs`: every verdict in every mode; selection parity with the call phase; the input as recorded by the fake guard; rules before guards; the replacement second pass; structured content and non-text blocks; the deadline; the budget; hops; notices; audit rows; activity; the failure paths of NR7.

### 7.3 Source scan

`dispatch_source_scan.rs`: NR15 with positive controls (a swapped order and a stray call are reported).

### 7.4 Cluster e2e (compile-checked by the builder, run by the controller)

In `e2e/tests/mandatory_hook_scope.rs`, beside the nested `on_tool_call` case, which already has the summarise-to-echo path and the `guard:echo` audit rows: one case where an `all` `kubeclaw.on_tool_result` guard with `include_content` replaces a nested result (the caller's tool result in history shows the replacement, never the original), and one where it denies (the caller sees `tool result withheld by echo`), with the `result_replaced` and `result_denied` rows under `via` `gateway:capability:summarise`, plus a control with no guard declared.

### 7.5 Docs tests

`e2e/tests/docs_nested_result_guards.rs`: the matrix cells, the gap row, the recipe, the 5n-1 member table compared with the schema file, the INSTALL and PROJECT-STATE texts, the risk 586 amendment and the new risk heading, the changelog lines, the DOC-TESTS and gate lines, the banned words over the new text, and that the NR ids appear nowhere else.

## 8. Rulings where the design did not fit the code

- **Guard `deny` text.** The design names `tool result withheld by guard <cap>`. The existing fixed text is `tool result withheld by <cap>`, which already names the guard and is what native guards give; the same text is kept so one string means one thing (NR5).
- **Notices in user mode.** The design says a user-mode notice follows the native rules. The native rule needs the live turn's notice trail, which the gateway cannot reach. All modes drop and count (NR10). Reaching the trail is possible later (a sink in `LiveTurns`) and is out of scope.
- **The marker.** `turn_kind: "gateway"` is the nested marker (as for `on_tool_call`); no separate boolean is added (NR3). The calling capability is a new member; `on_tool_call` does not carry it, and adding it there is left alone.
- **Structured content.** With the design's "replace drops structured content" a `pass` would forward `structuredContent` that no guard saw. A guard with `include_content` therefore also receives `structured_content` (NR4); a guard without it judges metadata only, as for native results.
- **A second rule pass over a replacement** is added for parity with the native path (NR6); the design did not mention it.
- **`isError` results** are guarded like any callee answer; gateway-made errors are not (NR1).
- **The `guard_hops_required` gate covers result guards (NR2, NR9).** The gate of the call phase (a service-mode call, or a call on a task delegation fetched with the capability's own service token, from a capability that declares a guard hook, made with a token that carries no `guard_hops` claim) was `on_tool_call` only. A capability that declared only `on_tool_result` could then call `/mcp` with its own token, with no hop count, and restart the chain. The gate now covers a capability that declares either hook (`on_tool_call` or `on_tool_result`, either spelling, any scope): its own-token service-mode call and its own-task `/mcp` call are refused `403 guard_hops_required`, and `KUBECLAW_GATEWAY_SERVICE_GUARDS=off` lifts the gate with the rest of service-mode guarding. This is a behaviour change for an existing capability that declares `on_tool_result` and calls `/mcp` with its own token: it must use the delegation it was handed. The CHANGELOG carries an upgrade note, and the docs that described the gate as `on_tool_call` only (author guide 5n-4, INSTALL, ADMIN-API) say both hooks.

## 9. Out of scope and residuals

- Guards on `/v1/messages`, on a capability pod's own egress and on tool results returned to a caller outside `/mcp`; approvals for nested calls in task and service mode (risk 498).
- Delivering a guard's notice from a nested result (NR10), adding `calling_capability` to the `on_tool_call` input, any per-guard switch, a deployment-wide switch.
- A guard that must see the result of its own call (the own-guard rule, risk 499).
- The residual costs are accepted risks: every nested call with a guard in scope waits for the guards (up to `L`), a closed guard that is down withholds every nested result it would judge, and the guard receives a copy of the result when it opted in.

## 10. Rollout

One release, no migration, replicas upgraded in any order. A replica without the change simply does not run the result phase. There are no deployments, so no notice to operators beyond the CHANGELOG line.
