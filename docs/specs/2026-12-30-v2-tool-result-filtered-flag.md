# v2 tool result filtered flag

Status: approved design, not built. Date 2026-12-30. Base: `main`. Paths are relative to the repository root. One small change: a capability can tell that the operator's tool output rules changed a result it is given, without learning which rule did. (a) The `kubeclaw.on_tool_result` arguments gain a required boolean `filtered`; (b) the result of a nested `/mcp tools/call` whose text the nested rules changed carries `_meta["kubeclaw/filtered"]: true`; (c) so that (a) is exact for a task a capability cancelled itself, the cancel write records what the rules did to the reason in the task's existing `result_filtered` column. Rule names stay hidden from capabilities, as today. It adds no migration, no environment variable, no metric, no RBAC rule, no network rule, no chart value, no route and no error code; it adds one required hook argument member, one result `_meta` key, one SDK field and one accepted risk (verify the next free number at rebase: provisionally 617). There are no current deployments, so no stop release and no rollout handling are designed.

## 1. Context and request

An integrator asked for a boolean `filtered` in the `on_tool_result` payload and in the `_meta` of a capability tool result, true when an output rule redacted or withheld any of that result, optionally with the rule names in a debug field the model never sees. A withhold is recognisable by its fixed text; a redaction is not (a tool may itself print `[redacted]`), so redaction is the case that needs a flag. The maintainer accepted the boolean only. Rule names are declined: least disclosure keeps them in the operator's audit rows, as today. Nothing else is accepted.

Acceptance: (1) every `on_tool_result` request carries `filtered`, true exactly when the rules redacted or withheld any part of the result that request shows; (2) a capability calling another through `/mcp` can tell from the result alone that the rules changed the text it received; (3) no rule name, count or matched text reaches a capability, and no flag reaches the model.

## 2. Facts the design rests on (verified in the tree)

- **One rule pass.** `crates/coordinator/src/output_rules/mod.rs` `OutputRules::apply` returns `Applied { value, filtered: Filtered, hits, dropped_rich, overrun }`. `Filtered` is `None`, `Redacted` or `Withheld` (ordered, `max` combines passes). `apply.rs`: any hit of a `withhold` rule is `Withheld` (the value becomes `tool output withheld`); otherwise any hit is `Redacted` (each match replaced in place), and `dropped_rich` can be true only in that case (a `rich: drop` rule that hit). An overrun, a panic, a slot timeout, the growth bound or an unwired handle is `Withheld` with `overrun`. So "a rule redacted or withheld any part" is exactly `filtered != Filtered::None`.
- **Native path.** `turn/mod.rs` `finish_call` (every dispatched call of a turn, an agent run, a scheduled turn, a task follow-up turn's own calls and `POST /v1/tool-calls`): the first pass runs on the raw result (`let mut filtered = applied.filtered;`), the rewrite note is prepended (core text, never scanned), then `hooks::ToolResultCall` is built and `run_tool_result_hooks` sends `tool_result_args(call, kind, started_via)`. After the guards, `filter_replacement` runs a second pass over a guard's `Replaced` text and `filtered = filtered.max(second)` feeds `Executed.filtered` (the activity `filtered` flag). The model and the stored row get content only.
- **Task path.** `turn/body.rs` `inject_task_followups`: the guard is shown `inj.raw`, the stored `result_content` (filtered once by its writer, `task::store_result`, which writes `task.result_filtered` in the same statement). The delivery's own pass over the spill preview (`inj.output.text`) is NOT part of what the guard is shown (`content: call.result.get("content")`). A `core_text` result is not guarded. `TaskInjection` is built only by `task/delivery.rs` `build_injection` and `build_group_injection`; the group metadata read (`COLS` with `result_content` as NULL) still selects `result_filtered`.
- **Self-cancel.** `gateway/task_state.rs` `cancel_run` filters the reason with `filter_reason` (`Shape::Plain`; a withhold, a non-string value or a redaction that leaves an unfit description stores `tool output withheld`) and stores it as `task.cancel_note` through `kubeclaw_store::task::cancel_by_capability(pool, capability, external_id, note)`, which does NOT write `result_filtered`. At delivery the self-cancel raw is the `reason: <note>` block (`delivery.rs` `self_cancel_parts`), guarded with `source: "task"`. Today the pass's outcome is lost.
- **Nested path.** `gateway/mcp.rs`: `dial_call` step 13 runs `nested_rules::filter_nested` (rules flagged `apply_to_nested` only) and sets `plan.filtered`; `after_charge` returns a gateway-made value at once when `!dialled.callee_answered`, else `result_guard_phase`, which builds `hooks::GatewayResult` (`tool_result_args_for`), runs the guards, runs `filter_nested_replacement` over a `Replaced` verdict (`second_pass`), sets `plan.filtered = first_pass.max(second_pass)` (the activity flag) and returns `guarded_value(...)`: the verdict applied, then the fixed withheld form whenever the first pass withheld. A guard withhold returns `Early::Tagged { code: CODE_GUARD_REFUSED }`. `tools_call` renders `Ok(v)`, `Early::Result(v)` and `Early::Tagged { value }` as the JSON-RPC `result`. `dial_answer` rebuilds the result as `{content, isError[, structuredContent]}`: the callee's own `_meta` is never relayed. `plan.filtered` is `None` until step 13, so every exit before the callee answered (refusals, approval, cancel, timeout, `capability call failed`) has `None`.
- **What a capability returns.** `capability::CallOutcome.meta` is read only by `task::meta` (`kubeclaw/task`); other `_meta` keys of a capability's own tool result are ignored, and the model, the tool row and the channel get content only. So a `kubeclaw/filtered` key a capability echoes back reaches nothing.
- **Existing `_meta` keys.** Request keys `kubeclaw/turn_id`, `kubeclaw/tool_use_id`, `kubeclaw/agent_run_id`, `kubeclaw/max_response_bytes`, `kubeclaw/tasks_allowed`; result keys a capability sets: `kubeclaw/task`, `kubeclaw/verdict`, `kubeclaw/notice`, `kubeclaw/user_message`, `kubeclaw/consumed`, `kubeclaw/retain`, `kubeclaw/drop_rich`, `kubeclaw/arguments`. All `kubeclaw/<snake_case>`. No coordinator-set key exists on a nested result yet.
- **Schema and SDK.** `crates/proto/schemas/hook-on-tool-result-args.schema.json`: `required ["tool","source","is_error","turn_kind"]`, `additionalProperties: false`, two `allOf` rules (gateway-only members; the `capability`/`raw_tool` rules by source). `crates/capability-sdk/src/hooks.rs` `OnToolResultArgs` is `#[non_exhaustive]` with serde defaults; unknown fields are tolerated. `serde_json` here sorts object keys (no `preserve_order`), so the goldens in `hooks.rs` are alphabetical.
- **Run views.** `GET /v1/agent-runs[/:id]` and the foreground `POST /v1/agent-runs` answer JSON run views (the run's report, a model-written text), not MCP tool results; a capability's task read never includes the result.

## 3. Requirements

| # | Requirement |
|---|---|
| FF1 | Every `on_tool_result` request carries `filtered`, a JSON boolean, always present, for every `source` and every `turn_kind`. |
| FF2 | Native path (`tool_result_args`): `filtered` is `true` exactly when the first rule pass over this call's raw result is not `None` (redacted, withheld, overrun, or a `rich: drop` removal, which only comes with a redaction). It describes the text the guard is shown; the rewrite note is core text and never counts. |
| FF3 | Task path: `filtered` is `true` exactly when the delivered row's `result_filtered` is not `none` (the writer's pass over the stored result the guard is shown). For a task its capability cancelled, that column holds the pass over the reason (FF8). The delivery's pass over the spill preview does not count (the guard is not shown the preview). A `core_text` result is still not guarded. |
| FF4 | Nested path (`tool_result_args_for`): `filtered` is `true` exactly when the first nested pass (`plan.filtered` when the guards run) is not `None`. |
| FF5 | A guard's own answer never sets the hook flag: the second pass over a guard's replacement happens after the guards answered and does not change any request already sent. Peer guards of one phase all receive the same value. |
| FF6 | Schema: `"filtered": { "type": "boolean" }` in `properties` and `"filtered"` appended to `required` (`["tool", "source", "is_error", "turn_kind", "filtered"]`); no `allOf` change; `additionalProperties` stays false. The description gains, after the `capability`/`raw_tool` sentence, exactly: `` `filtered` is always present: true when the tool output rules redacted or withheld any part of the result this request shows (a scan that failed or ran out of budget counts as a withhold; for turn_kind "gateway" only rules flagged apply_to_nested apply; for source `task`, what the rules did when the result, or a capability's cancel reason, was stored), false otherwise; it never names a rule. ``|
| FF7 | Nested result `_meta`: the JSON-RPC `result` of a `/mcp tools/call` carries `"_meta": {"kubeclaw/filtered": true}` exactly when the nested rules changed the text the caller receives: (a) the first pass withheld: always, whatever the guards answered (the caller gets the rules' fixed withheld form); otherwise (b) no result guard ran, or the guards passed: the first pass is not `None`; (c) the guards replaced: the second pass over the replacement is not `None` (a replacement the second pass withholds becomes the fixed withheld form: `true`); (d) the guards withheld (deny, closed failure, ambiguous replace) over a first pass that did not withhold: never (the caller gets the guard's fixed text). This applies to the plain result and to the `guard_refused` tagged result. A result the gateway made before the callee answered (any refusal, approval outcome, cancel, timeout, `capability call failed`) never carries it; the fixed text of a `structuredContent` mismatch follows (b). Absent otherwise: never `false`, and no other `_meta` member is ever added (the callee's own `_meta` is still never relayed). The key is the constant `FILTERED_META_KEY = "kubeclaw/filtered"` in `crates/coordinator/src/gateway/nested_rules.rs`. The activity `filtered` (`first.max(second)`) is unchanged. |
| FF8 | Self-cancel: `cancel_by_capability` gains a `filtered: ResultFiltered` parameter and writes `result_filtered` in the same `UPDATE`. `cancel_run` passes the reason pass's outcome: `None` when no reason was sent; `Withheld` when the pass withheld, overran, returned a non-string or left an unfit description (whenever the stored note is `tool output withheld`); otherwise the pass's own outcome (`Redacted` or `None`). The admin task views then show it in `result_filtered` (no shape change). Every other caller of the function passes `ResultFiltered::None`. |
| FF9 | Not model-visible: no flag is added to model-visible content, history, the tool row, the channel or the activity stream. The coordinator keeps ignoring `_meta` members of a capability's own tool result other than `kubeclaw/task`, so a `kubeclaw/filtered` it echoes back has no effect. No new log line, metric label or audit row; no rule name, count or matched text reaches any capability. |
| FF10 | SDK: `OnToolResultArgs` gains `pub filtered: bool` (after `is_error`), `#[serde(default)]`, doc comment: "Whether the tool output rules redacted or withheld any part of the result you are shown (never which rule). Always sent by a coordinator of this release; reads `false` when absent." No other public item; no version bump beyond the workspace's. |
| FF11 | Conformance: the C17 `on_tool_result` sample (`conformance/capability/src/hook_sample.rs` `sample_tool_result_arguments`) carries `"filtered": false` after `raw_tool`; the guide's C17 row quotes it. |
| FF12 | Docs per section 5; CHANGELOG; PROJECT-STATE status row, "Current numbers" bullet and risk 617; a docs test. |
| FF13 | Hygiene: requirement ids appear only in this spec, never in code, tests or other docs. No local path, personal name, branch or worktree name, commit id, the words the public docs avoid, or outside product name in committed text. The integrator and their product are not named anywhere. |

## 4. Design

### 4.1 Hook arguments

- `turn/hooks.rs`: `ToolResultCall` gains `pub filtered: bool` (doc: "whether the output rules redacted or withheld any part of `result`; never a guard's answer"). `tool_result_args` adds `"filtered": call.filtered` to the base object. `GatewayResult` gains `pub filtered: bool` (doc: "the first nested pass changed `result`"), and `tool_result_args_for` adds it likewise.
- `turn/mod.rs` `finish_call`: `filtered: applied.filtered != crate::output_rules::Filtered::None` in the `ToolResultCall` literal (read before the guards; the existing `filtered` variable is the same value at that point).
- `TaskInjection` gains `pub result_filtered: bool` (doc: "the row's `result_filtered` is not `none`: the writer's pass over `raw`"), set by both `delivery.rs` constructors to `row.result_filtered != ResultFiltered::None`. `body.rs` passes `filtered: inj.result_filtered`.
- `gateway/mcp.rs` `result_guard_phase`: `filtered: plan.filtered != Filtered::None` in the `GatewayResult` literal.
- Every other `ToolResultCall { .. }` / `GatewayResult { .. }` literal (unit tests in `hooks.rs`, `crates/coordinator/tests/hook_notice_turn.rs`) gains `filtered: false` unless the test is about the flag.
- Schema per FF6.

### 4.2 Nested result `_meta`

- `gateway/nested_rules.rs`: `pub(crate) const FILTERED_META_KEY: &str = "kubeclaw/filtered";` and `pub(crate) fn mark_filtered(value: &mut Value)`: sets `value["_meta"][FILTERED_META_KEY] = true` on an object value (creating `_meta`); a non-object value is left alone.
- `gateway/mcp.rs`: `fn delivered_filtered(first: Filtered, guard: GuardKind, second: Filtered) -> bool` with a private `enum GuardKind { None, Passed, Replaced, Withheld }` (no guard phase, `Pass`, `Replaced` as the guards answered before the second pass, `Withheld`): `first == Withheld || match guard { None | Passed => first != Filtered::None, Replaced => second != Filtered::None, Withheld => false }`.
- `result_guard_phase`: the `Ok(false) => return Ok(value)` arm marks when `delivered_filtered(plan.filtered, GuardKind::None, Filtered::None)`; after the guards, the guard kind is read from `guarded.verdict` BEFORE `filter_nested_replacement` consumes it; the value from `guarded_value` is marked when `delivered_filtered(first_pass, kind, second_pass)`, both for the `Ok` return and inside the `Early::Tagged` return.
- `after_charge`: the `!dialled.callee_answered` return marks when `plan.filtered != Filtered::None` (FF7's mismatch case).
- No change to `guarded_value`, `filter_nested`, the activity event or `CallMetric` (which reads `isError` only).

### 4.3 Self-cancel

- `crates/store/src/task.rs` `cancel_by_capability(pool, capability, external_id, note: Option<&str>, filtered: ResultFiltered)`: `UPDATE ... cancel_note = $3, result_filtered = $4, ...` binding `filtered.as_str()`.
- `gateway/task_state.rs`: `CancelNote` gains `filtered: ResultFiltered` computed in `filter_reason` per FF8 (`Filtered::stored()` maps the pass; `unfit` or a non-string value is `Withheld`); `cancel_run` passes `note.filtered`.

## 5. Docs

### 5.1 Where

| Text | File and place |
|---|---|
| D1 | `docs/capability-author-guide.md` 5n-1 "What you receive": in the opening payload literal, `"is_error": <bool>,` becomes `"is_error": <bool>, "filtered": <bool>,`; a new sentence appended to the paragraph that ends "...(a task's result has its own id)." |
| D2 | guide 5a, a new paragraph after the one that begins "`tools/list` items also carry `title`" |
| D3 | guide 5e "Structured results", the "Forwarding on `/mcp`" bullet: its last sentence is replaced |
| D4 | guide 5e-1, a new last paragraph (after the "A redaction is in place" paragraph, which is unchanged) |
| D5 | guide 5l, the C17 row's `on_tool_result` sample |
| D6 | `docs/capability-server-guide.md` hooks table, the `kubeclaw.on_tool_result` row |
| D7 | `docs/INSTALL.md` "Tool output defences", the end of the "What you can see." paragraph |
| D8 | `docs/ADMIN-API.md` "What a rule does", the end of the "Where it shows" paragraph |

### 5.2 Exact texts

D1 (sentence):

> `filtered` is always present: `true` when the operator's output rules ([5e-1](#5e-1-output-rules-your-result-may-be-filtered)) redacted or withheld any part of the result you are shown, a scan that failed or ran out of budget included, and `false` otherwise; it never says which rule. On a nested result it reflects only the rules flagged `apply_to_nested`; on a background task's result it is what the rules did when the result (or, for a task its capability cancelled, the reason) was stored. Your own replacement never sets it.

D2 (paragraph):

> **Filtered results.** When the operator's output rules ([5e-1](#5e-1-output-rules-your-result-may-be-filtered), only rules flagged `apply_to_nested`) redacted or withheld any part of the result you receive, the result carries `"_meta": {"kubeclaw/filtered": true}`; otherwise it has no `_meta` (the callee's own `_meta` is never relayed). The flag describes the text you get: over a guard's replacement it reflects the rules' pass over that replacement, a result the rules withheld keeps it whatever the guards answered, and a guard's own withheld text (`tool result withheld by <guard>`) does not carry it. It never names a rule, and the model never sees it. The coordinator ignores the key in a result you return yourself.

D3 (replaces "A caller must therefore expect redacted or withheld text from a callee; it cannot tell which rule fired."):

> A caller must therefore expect redacted or withheld text from a callee; `_meta["kubeclaw/filtered"]` tells it that a rule changed the result (section 5a, "Filtered results"), never which rule.

D4 (paragraph):

> You are told whether a rule acted, never which one: an `on_tool_result` guard receives `filtered` ([5n-1](#5n-1-guard-hooks-vetoing-a-message-and-filtering-tool-results)), and a capability calling another through `/mcp` gets `_meta["kubeclaw/filtered"]` on a result the rules changed ([5a](#5a-calling-other-capabilities-through-mcp)). No flag reaches the model.

D5: the sample becomes `` `{"tool":...,"source":"capability","is_error":false,"turn_kind":"inbound","capability":...,"raw_tool":...,"filtered":false,"content":[...]}` ``.

D6: `` `{"tool","source","is_error","turn_kind"}` `` becomes `` `{"tool","source","is_error","turn_kind","filtered"}` ``.

D7 (appended):

> Capabilities see one bit and no more: the `kubeclaw.on_tool_result` arguments carry `filtered` (whether a rule redacted or withheld any part of the result the guard is shown), and a nested `/mcp` result the rules changed carries `_meta["kubeclaw/filtered"]: true`; neither names a rule, and no flag reaches the model.

D8 (appended):

> Capabilities see a boolean only: `filtered` in the `kubeclaw.on_tool_result` arguments and `_meta["kubeclaw/filtered"]` on a nested `/mcp` result the rules changed (capability author guide 5n-1 and 5a). For a task its capability cancelled, `result_filtered` is what the rules did to the cancel reason.

### 5.3 CHANGELOG `[Unreleased]`

Changed:
- `Capability hooks: \`kubeclaw.on_tool_result\` arguments carry a required boolean \`filtered\`: \`true\` when the tool output rules redacted or withheld any part of the result the guard is shown, \`false\` otherwise; it never names a rule. A guard whose parser refuses unknown members must take the new schema.`
- `Conformance (capability): the C17 \`on_tool_result\` sample carries \`"filtered": false\`.`
- `Admin API: \`result_filtered\` of a task its capability cancelled is what the output rules did to the cancel reason (it read \`none\` before).`

Added:
- `Gateway: a nested \`/mcp tools/call\` result whose text the output rules redacted or withheld carries \`_meta["kubeclaw/filtered"]: true\` (absent otherwise); it never names a rule.`
- `SDK (\`kubeclaw-capability-sdk\`): \`OnToolResultArgs::filtered\`.`

### 5.4 PROJECT-STATE

- Status row after "Tool result ids and the round-trip limit End": `| **Tool result filtered flag** | \`kubeclaw.on_tool_result\` arguments carry a required boolean \`filtered\` (whether the output rules redacted or withheld any part of the result the guard is shown), and a nested \`/mcp\` result the rules changed carries \`_meta["kubeclaw/filtered"]: true\`; rule names stay hidden from capabilities (\`docs/specs/2026-12-30-v2-tool-result-filtered-flag.md\`; \`crates/coordinator/src/turn/hooks.rs\`, \`crates/coordinator/src/turn/mod.rs\`, \`crates/coordinator/src/task/delivery.rs\`, \`crates/coordinator/src/gateway/mcp.rs\`, \`crates/coordinator/src/gateway/nested_rules.rs\`, \`crates/coordinator/src/gateway/task_state.rs\`, \`crates/store/src/task.rs\`, \`crates/proto/schemas/hook-on-tool-result-args.schema.json\`, \`e2e/tests/docs_tool_result_filtered_flag.rs\`). Unit and integration binaries pass; the cluster case is compile-checked. |`
- "Current numbers" bullet: `- **Tool result filtered flag (\`docs/specs/2026-12-30-v2-tool-result-filtered-flag.md\`):** no migration; no new environment variable, metric, RBAC rule, network rule, chart value, route or error code; one required hook argument member (\`filtered\`) and one result \`_meta\` key (\`kubeclaw/filtered\`); one accepted risk (617); highest accepted risk 617 (next is 618).`
- Risk 617 after 616 (section 6).

### 5.5 Docs test

`e2e/tests/docs_tool_result_filtered_flag.rs` (no cluster), listed in `docs/DOC-TESTS.md` (`docs_tool_result_filtered_flag.rs` pins the tool result filtered flag docs (the author guide's `What you receive` sentence and payload literal, the nested `Filtered results` paragraph with the `_meta` key compared with the gateway source, the forwarding sentence, the 5e-1 paragraph, the C17 sample, the `filtered` member of the `hook-on-tool-result-args` schema read from the JSON, the server guide row, the INSTALL and ADMIN-API sentences, PROJECT-STATE's status row, "Current numbers" bullet and risk 617 by its exact heading, the changelog lines, the doc test list and gate lists, and the words the public docs avoid)), `e2e/gate/no-cluster.txt` and `e2e/gate/baseline-durations.txt` (`0.00 docs_tool_result_filtered_flag <tests>`). It names no requirement id. Existing pins it must not break: `docs_tool_result_ids_round_trip.rs` (the 5n-1 sentence, the C17 sample containing `capability`/`raw_tool`, the redaction texts of 5e-1 and INSTALL, which stay verbatim) and `docs_nested_result_guards.rs` (every schema property, now including `filtered`, is named in 5n-1 "What you receive"; recipe 8's input sentence is not changed).

## 6. Risks

- **617. A guard parser of the previous schema refuses every result, and the flag is a status, not a guarantee (tool result filtered flag).** `filtered` is a required member of a closed schema: a guard that validates its input against the previous schema, or parses it into a type that refuses unknown members, fails on every `on_tool_result` request until it takes the new schema, and under `on_error: "closed"` that withholds every tool result. The flag says only what the operator's rules did: `false` does not mean the text is the tool's own output (a guard may have replaced it, and a nested result is filtered only by rules flagged `apply_to_nested`), and a `true` on a nested result tells the caller that some rule matched, which the markers and the fixed withheld text mostly showed already; it never says which rule. Cheap check: validate the guard's parser against the published schema.

## 7. What does not change

The activity `filtered` (still the stronger of both passes) and every admin view's shape; the task views' field set (FF8 only fills `result_filtered` on one more row kind); metrics, audit rows and log lines; the model's text and the tool row; `on_task_complete` (no flag; a task result there is opt-in text); the run views of `GET /v1/agent-runs[/:id]` and the foreground `POST /v1/agent-runs` answer (JSON views of a model-written report, not MCP tool results); `POST /v1/tool-calls` answers; a capability's own task read and list; the order rules then guards; the second pass over a guard replacement; `include_content`; recipe 8's input sentence. Declined: rule names in any capability-facing field, a debug field, a count of hits.

## 8. Tests

Each command runs one test binary.

### 8.1 Unit

- `turn/hooks.rs`: the `native_result_args_are_unchanged` goldens gain `"filtered":false` (alphabetical: after `capability`); `a_task_result_args_carry_the_pair_only_when_the_row_recorded_its_tool` gains `"filtered": false`; the gateway goldens (`gateway_result_args_carry_the_nested_members`, the member count 6 becomes 7 in `gateway_result_args_omit_calling_capability_for_a_tool_caller`) gain it; new `result_args_carry_filtered_on_every_path`: `filtered: true` gives `true` in `tool_result_args` for every source and in `tool_result_args_for`, and both validate; the schema test: every accepted case carries `filtered`, a case without `filtered` is refused, `"filtered": "true"` and `"filtered": 1` are refused, `filtered: true` accepted under every `turn_kind`.
- `task/delivery.rs`: `build_injection` and `build_group_injection` set `result_filtered` `true` for a row with `ResultFiltered::Redacted` and `::Withheld`, `false` for `::None`.
- `gateway/mcp.rs`: `delivered_filtered` truth table (first `None`/`Redacted`/`Withheld` × guard `None`/`Passed`/`Replaced`/`Withheld` × second `None`/`Redacted`/`Withheld`, the expected value from FF7); `nested_rules.rs`: `mark_filtered` sets exactly `{"_meta": {"kubeclaw/filtered": true}}` on an object and leaves a string alone; `FILTERED_META_KEY == "kubeclaw/filtered"`.
- `capability-sdk/tests/hooks.rs`: a payload with `"filtered": true` reads `true`; the existing payloads carry `"filtered": false` and read `false`.
- `conformance/capability` `hook_sample.rs`: the sample validates and carries `"filtered": false`.

### 8.2 Integration (real Postgres)

- `crates/coordinator/tests/tool_output_rules_turn.rs`: `guard_sees_redacted_text_never_the_secret` asserts the guard's arguments carry `"filtered": true`; `rule_withhold_shown_to_guard_as_fixed_text` likewise; a guard over a clean result gets `"filtered": false`.
- `crates/coordinator/tests/guard_hooks_turn.rs`, `hook_scope_own_runs.rs`, `background_tasks_delivery.rs`, `task_self_cancel_delivery.rs`: exact payloads gain `"filtered": false`; `background_tasks_delivery.rs` new `a_task_result_stored_redacted_is_shown_to_the_guard_as_filtered` (a capability row completed with `result_filtered = 'redacted'` → `true`; a clean row → `false`); `task_self_cancel_delivery.rs` new `a_reason_the_rules_redacted_is_shown_to_the_guard_as_filtered`.
- `crates/coordinator/tests/task_self_cancel_gateway.rs` `rules_redact_and_withhold_the_reason_before_it_is_stored`: the redacted row's `result_filtered` is `Redacted`, the withheld and unfit rows' are `Withheld`, a reason no rule matches and a cancel without a reason leave `None`.
- `crates/store/tests/task_self_cancel.rs`: `cancel_by_capability` with `ResultFiltered::Redacted` stores it; every other caller of the function in the tree passes `ResultFiltered::None`.
- `crates/coordinator/tests/gateway_pipeline.rs`: the nested redaction result carries `_meta` `{"kubeclaw/filtered": true}`; every exact rule-withheld result (the `WITHHELD_RESULT` uses and `nested_withhold_replaces_the_result_and_drops_structured_content`) carries it; `rule_without_the_flag_leaves_nested_results_untouched` and a clean call have no `_meta`.
- `crates/coordinator/tests/mcp_tool_result_guard.rs`: `meta_args` gains `"filtered": false`; exact withheld results gain `_meta` where FF7 says; new `the_filtered_flag_describes_the_text_the_caller_gets`: (redact, guard passes) → `_meta` true and the guard's arguments `filtered: true`; (redact, guard replaces with clean text) → no `_meta`; (no hit, guard replaces with text a redact rule matches) → `_meta` true; (redact, guard denies) → `guard_refused` result without `_meta`; (withhold, guard passes / replaces / denies) → `_meta` true; (no rule, guard passes) → no `_meta` and `filtered: false`.

### 8.3 Cluster e2e (compile-checked by the builder, run by the controller)

- `e2e/tests/capability_composition.rs`: `nested_withhold_rule_hides_a_callee_result_from_the_caller` asserts `v["result"]["_meta"]["kubeclaw/filtered"] == true`; `rule_without_the_flag_does_not_until_the_flag_is_set` asserts no `_meta` while unflagged and `true` once withheld; new `nested_redact_rule_marks_the_result_filtered` (rule `c6-nested-redact`, `redact`, `apply_to_nested: true`, added to `clear_c6_rules`): the content and the `structuredContent` leaf read `has [redacted] inside`, `_meta` is `{"kubeclaw/filtered": true}`, and the response holds neither `nested-secret` nor the rule name.

### 8.4 Docs test

Section 5.5.

## 9. Out of scope

- Rule names, hit counts or a debug field in any capability-facing surface (declined).
- A flag on run views, `POST /v1/tool-calls` answers, `on_task_complete`, a capability's task read, or the model's text.
- A flag for the guard's own verdicts (they are already in the guard's audit rows and fixed texts).
- Any change to which rules apply where.

## 10. Rollout

One release, no migration. There are no current deployments; the CHANGELOG lines are the notice.
