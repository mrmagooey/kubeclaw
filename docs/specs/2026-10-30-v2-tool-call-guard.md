# v2 tool-call guard: `kubeclaw.on_tool_call`

Status: approved (auto-develop; design coherence review passed in round 1 with four in-design fixes applied). Cycle 1 of
the second scenario-gap programme (`docs/scenario-gaps.md`, cross-cutting gap 1). Date 2026-10-30. Base: `v2` @ `ab2faf76`.

## 1. Problem

Grants stop at `tool:<name>` and `capability:<c>/<tool>`, and guard hooks never receive tool arguments
(`2026-10-22-v2-guard-hooks.md` §2 non-goal). The platform therefore cannot enforce "this user may scan only
10.20.0.0/16" (scenario 8) or "mail only to @example.com" (scenario 6): the tool must police itself and a human approver
is the only platform check. Policy content (scope records, CIDR lists, recipient lists) is third party; core must provide
the interface a policy capability plugs into.

## 2. Goals and non-goals

Goals:
- A new guard hook `kubeclaw.on_tool_call` (slash spelling `kubeclaw/on_tool_call`) that receives a tool call's
  validated arguments before the approval prompt, before any Job is spawned and before any capability is dialled.
- Verdicts: pass (no verdict), `deny`, `rewrite` (replacement arguments).
- Operator failure policy `hook_config.on_error` (default `closed`) and `budget_secs` (default 10, 1..=30).
- Audit rows for every non-pass outcome; never the arguments.
- Reference vehicle (`reference/capability-echo`), conformance sample and check, docs, tests at all three levels.

Non-goals:
- Declarative `arg_constraints` in core (a tool's own `args_json_schema` already constrains shape).
- An escalate-to-approval verdict; chaining or ordering several rewriters.
- Auditing or persisting arguments beyond what history already stores.
- Rewriting arguments of builtin (`kubeclaw/*`) tools (§4.4).
- **Guarding calls made through the workload gateway `/mcp`** (capability→capability, no turn). This is a known bypass
  of an argument guard and is documented loudly as a turn-path-only control (superseded for user-mode `/mcp` calls: `on_tool_call` now also runs there, see `2026-10-30-v2-mandatory-hook-coverage.md` section 4.7); it is handed to cycle 5 of this programme
  (gap 6, mandatory hook coverage), which must decide gateway coverage for all guards. Delivered for user-mode calls by `2026-10-30-v2-mandatory-hook-coverage.md` section 4.7; service-mode `/mcp` stays unguarded (amended 2026-12-08, tool-exec C8: now guarded as `svc:<capability>`; see `2026-10-30-v2-mandatory-hook-coverage.md` 4.10).
- Mandatory scope (gap 6). Scope follows the existing guard rule.

## 3. Decisions

| # | Decision |
|---|---|
| D1 | Mechanism is a capability-served guard hook, reusing the guard machinery in `crates/coordinator/src/turn/hooks.rs`. |
| D2 | Verdicts `deny` and `rewrite`; absent verdict passes. |
| D3 | Runs in `admit_tool_call` after argument schema validation, before the egress-profile gate and `approval_gate`. |
| D4 | A rewrite is re-validated against the tool's input schema; invalid ⇒ that row's guard failure (follows `on_error`). |
| D5 | Covers all tool sources (builtin, registry incl. background, capability); `rewrite` is invalid for builtins (§4.4). |
| D6 | `/mcp` gateway calls are not guarded; documented as a turn-path-only control; handed to gap 6 (delivered for user-mode calls by `2026-10-30-v2-mandatory-hook-coverage.md` section 4.7). |
| D7 | Scope: the existing guard rule (`invoke capability:<name>` under the channel ceiling). |
| D8 | `on_error` default `closed`; `budget_secs` default 10. Each guarded call can add up to the largest budget in latency. |
| D9 | Several guards run concurrently: deny > closed failure > single rewrite > pass; two or more rewrites ⇒ refused (ambiguous). |
| D10 | Deny text to the model: `tool call refused by <cap>` plus `: <message>` when the guard sets a sanitised `kubeclaw/user_message`. |
| D11 | After a rewrite the result gets a leading fixed text block; history keeps the model's original `tool_use`. |
| D12 | Payload `{tool, source, turn_kind, arguments, capability?, raw_tool?}`; `tool_use_id` in `_meta`. |
| D13 | Declaring the hook is the disclosure opt-in; admin PUT logs the widening. |
| D14 | Guard reasons `call_denied`, `call_rewritten` (audit verdict allow), `call_guard_failed`, `call_ambiguous`. |
| D15 | The `tool_invocation` quota is consumed before the guard (order unchanged). |

## 4. The interface

### 4.1 Declaration and config

`hooks: ["kubeclaw.on_tool_call"]` in the capability manifest. `hook_config["kubeclaw.on_tool_call"]` accepts
`budget_secs` and `on_error`; no `include_*` keys. The store's `hook_names::HookKind` gains `OnToolCall` (10 kinds, 20
spellings); the manifest schema's `hooks` enum and `hook_config` property names gain both spellings;
`admin/validation.rs::hook_config_errors` accepts the two keys for it. Admin PUT of a manifest that newly declares the
hook logs a warning naming the capability ("now receives tool arguments"), in the style of the `include_content`
widening log, and returns it in the PUT warnings.

### 4.2 When it runs

`admit_tool_call` (`crates/coordinator/src/turn/mod.rs`) order becomes:
1. task-result marker refusal; 2. `tool_invocation` quota; 3. visibility lookup; 4. re-authorization;
5. argument schema validation (registry and capability tools; builtins validate in `call`);
**6. `on_tool_call` guards (new)**; 7. egress-profile gate; 8. approval gate.

Every turn kind (`inbound`, `scheduled`, `task_result`) is guarded. A background registry tool is guarded when it is
called, not when its result is delivered. A principal outside a guard's scope is not guarded by it (D7).

### 4.3 Payload

Args (schema `crates/proto/schemas/hook-on-tool-call-args.schema.json`, `additionalProperties: false`):

```json
{"tool": "<model-visible name>", "source": "builtin|registry|capability", "turn_kind": "inbound|scheduled|task_result",
 "arguments": { ... }, "capability": "<cap>", "raw_tool": "<tool>"}
```

`capability` and `raw_tool` are present only for `source: "capability"`. `arguments` is the validated object the model
sent. `_meta["kubeclaw/tool_use_id"]` carries the call id, as for `on_tool_result`. The call's identity token is the
usual hook identity token (principal claims per the manifest's `identity_claims`). A payload above the existing 8 MiB
inline ceiling is not sent and counts as that row's failure.

### 4.4 Verdicts

Read from `_meta["kubeclaw/verdict"]`:
- absent ⇒ pass (an `isError` result with no verdict is a failure, as for other guards);
- `"deny"` ⇒ refuse. Optional `_meta["kubeclaw/user_message"]` is sanitised by the existing `sanitize_user_message`
  (300 chars, control and bidi characters stripped, whitespace collapsed);
- `"rewrite"` ⇒ `_meta["kubeclaw/arguments"]` must be a JSON object whose canonical serialisation is ≤ 65 536 bytes.
  It is re-validated against the tool's input schema. Missing, non-object, oversize or schema-invalid ⇒ that row's
  failure. **`rewrite` on a builtin tool is a failure** (builtins have no admission-time schema, so an invalid rewrite
  could not be caught before approval);
- `"replace"` or any other value ⇒ failure.

`read_verdict` gains the `rewrite` value; `rewrite` is valid only for `OnToolCall`, and `replace` stays invalid for it.

### 4.5 Combination and effect

`combine_tool_call` mirrors `combine_tool_result`:
- any deny ⇒ refused with `tool call refused by <cap>` (`: <message>` appended when given), first denier by capability
  name;
- else any closed failure ⇒ refused with `tool call refused: guard <cap> unavailable`;
- else exactly one rewrite ⇒ the call proceeds with the rewritten arguments;
- else two or more rewrites ⇒ refused with `tool call refused: guards disagree`;
- else pass. Open failures only warn.

A refusal is `ToolCallOutcome::Refused(RefusalKind::Policy, …)`: the model receives an `isError` tool result, nothing is
spawned or dialled, no approval prompt is shown, and `on_tool_result` does not run (as for every refusal). The
`Refused` contract comment in `turn/mod.rs` is amended: refusal text is a fixed core string, except that an
`on_tool_call` deny may append one sanitised guard message.

### 4.6 Rewrite flow

`admit_tool_call` returns `Admitted { tool, arguments: serde_json::Value, rewritten_by: Option<String> }` instead of the
bare tool. The effective arguments flow into the egress gate, `approval_gate` (which canonicalises and shows them; when
`rewritten_by` is set the prompt adds the line `arguments were modified by guard <cap>`) and `dispatch_tool_call`.
After dispatch, `run_one_tool_call` prepends a text block `arguments were modified by guard <cap>` to the result's
content, before rich normalisation and before `on_tool_result` runs (result guards see the note). The stored assistant
`tool_use` keeps the model's original arguments.

### 4.7 Audit and metrics

New `GuardReason`s: `call_denied`, `call_rewritten`, `call_guard_failed`, `call_ambiguous`, written through
`write_guard_audits` as `guard:<cap>` rows. `insert_guard_audit` writes verdict `allow` for `call_rewritten` (alongside
`result_replaced` and `reply_replaced`). Arguments are never written to audit.

## 5. Reference vehicle and conformance

`reference/capability-echo` declares `kubeclaw.on_tool_call` and reacts to trigger strings anywhere in the arguments:
`guard-call-deny` (deny with a user message), `guard-call-rewrite` (replace each trigger occurrence with
`guard-call-rewritten`), `guard-call-bad-rewrite` (rewrite to a schema-invalid object), `guard-call-fail` (`isError`
without verdict), `guard-call-sleep` (sleep past the budget). The conformance kit adds an `on_tool_call` sample payload
and extends C17 to accept `rewrite` with an object in `kubeclaw/arguments`.

## 6. Docs

- `docs/capability-author-guide.md`: new §5n-3 "Argument guard (`on_tool_call`)" (payload, verdicts, ordering vs approval,
  the rewrite note, builtins, the `/mcp` turn-path-only warning (superseded for user-mode calls, see `2026-10-30-v2-mandatory-hook-coverage.md`), latency), hooks lists, conformance rows.
- `docs/capability-server-guide.md`: hooks table; the sentence that a `tools/call` carries the model's arguments only.
- `docs/ADMIN-API.md`: ten reserved hooks; `hook_config` keys.
- `docs/INSTALL.md`: guard section and the widening warning.
- `docs/specs/2026-10-22-v2-guard-hooks.md` §2 and §~182 amended with a pointer here; `2026-10-22-v2-tool-approval.md`
  ordering note.
- `CHANGELOG.md` `[0.1.0]`, `docs/PROJECT-STATE.md`, `docs/scenario-gaps.md` gap 1 marked delivered.

## 7. Testing

- **Unit:** verdict parsing (rewrite valid; missing/non-object/oversize arguments; replace on OnToolCall; rewrite on
  builtin); `combine_tool_call` matrix incl. ambiguous and open failure; payload pinned to the schema; hook-name and
  manifest-schema counts (20 names); `hook_config_errors` messages; `insert_guard_audit` allow-list; sanitised and
  capped deny message cannot carry control or bidi characters.
- **Integration (coordinator, in-process fake capability):** deny refuses before the approval prompt and before any Job
  is created; capability tool deny never dials the capability; rewrite reaches dispatch, schema-invalid rewrite blocks
  (closed) and passes the original (open); approval prompt shows rewritten arguments and the note; result carries the
  note and a result guard sees it; timeout follows `on_error`; builtin rewrite is a failure but builtin deny works;
  background tool guarded at call time; ungranted principal not guarded; audit rows per reason.
- **e2e:** extend `e2e/tests/guard_hooks.rs`: echo guard deny/rewrite/fail through a real turn driven by fake-llm
  `CALL_TOOL`, `guard:` audit rows, no tool Job created on deny; docs pin in `e2e/tests/docs_guard_hooks.rs`;
  `capability_conformance` covers the new sample. New or changed e2e files mapped in `e2e/gate/affected.map`.

## Addendum (2026-10-30): notices

Note: on_tool_call cannot notify. `_meta["kubeclaw/notice"]` is ignored there (`docs/specs/2026-10-30-v2-hook-notices.md`, D1); a refusal reaches the user through `user_message`. A notice also bypasses `on_turn_reply` by design, which gap 6 must honour.
