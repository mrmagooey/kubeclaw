# v2 tool-call rationale: the model states why it calls each tool

Date 2026-11-21. Branch `feat/tool-rationale` off main b725f798. Companion UI change: kc-approval-ui branch `feat/rationale`.

## 1. Request

> For the tool calling, is there any way to have the agents provide a rationale or description for each tool call? This would be
> passed to the approval system and logged

then, after the recommendation: "Yes, auto-develop the rationale feature".

## 2. Summary

Every tool definition sent to the model gets one optional property, `kubeclaw_rationale`: a one-sentence statement of why the
call is needed. The coordinator takes it out of the arguments as soon as the model's tool calls are collected, sanitizes and caps
it, and carries it beside the call. Nothing downstream sees it in the arguments: not the history, schema validation, guard hooks,
the approval digest, the size ceiling, decline memory, or the tool itself. Where it goes:

- the approval request (column `approval_request.rationale`, the `/v1/approvals` JSON and SSE events, the admin approval routes,
  proto `Approval.rationale`);
- the chat-channel approval prompt, as one quoted line marked unverified;
- the audit log (column `authz_audit.rationale`) on the per-call tool authorization row written at admit time, and on the approval
  decision row;
- kc-approval-ui, as "Assistant's stated reason (unverified)".

The rationale is **untrusted model text**. A prompt-injected model can lie in it. It never feeds a policy, guard, approval or
digest decision. It is display and audit material only, and every surface labels it as the assistant's claim.

## 3. Decisions

| # | Decision | Why |
|---|---|---|
| D1 | **Mechanism: an injected optional schema property.** Rejected alternatives: capturing the assistant text before the `tool_use` (absent often, ambiguous with several calls per response) and a separate "explain" model call (cost and latency per call, no more trustworthy). | Per-call, free, one provider. |
| D2 | **Name `kubeclaw_rationale`.** A tool whose own input schema already declares a `kubeclaw_rationale` property is neither injected nor stripped (its argument is its own). | Avoids colliding with a tool's real `rationale` argument. |
| D3 | **Scope: every model-callable tool** (registry, built-in, capability MCP), except the inert `kubeclaw/task_result` definition. | Gating is dynamic (a guard can `ask`), and every call is logged (D10). |
| D4 | **Optional, never required.** The property description: `Why you are making this call, in one short sentence for the user who may need to approve it. Always provide it.` | A missing rationale must never block a call. |
| D5 | **Inject only into the request-time `ToolDef` copy** (`turn/mod.rs`, the `VisibleTool` to `ToolDef` map). Add the property to `properties` when the schema is an object schema (`type: "object"`, or no `type` and no `oneOf`/`anyOf`/`allOf`/`$ref` at the top). Create `properties` if it is absent. Skip it otherwise, and log the skipped tool names once per turn at debug level. `required` and `additionalProperties` are left alone. | `VisibleTool.input_schema` (args validation) and tool-surface pin digests stay byte-identical. |
| D6 | **Strip at collection.** Where the turn collects the model's tool calls, remove `kubeclaw_rationale` from each call's top-level arguments object. Do this unconditionally (also when injection is switched off) unless the tool itself declares the property. The result travels in a `ModelCall { id, name, arguments, rationale: Option<String> }` struct. A mechanical refactor commit replaces the `(String, String, Value)` tuple first. History persists the stripped arguments. **Resume:** if any path re-admits calls from persisted history or held state (restart, covered turn, `held::tool_use_only`), the implementer verifies it. Where one does, the sanitized rationale is persisted beside the call (not inside the replayed `tool_use` block, which goes back to the provider), with a resume test. | Guards, validation, digest, ceiling, decline memory, dispatch and history replay never see it. |
| D7 | **Sanitize** with `hooks::sanitize_user_message` (drops Cc/Cf, collapses whitespace, NFC). Cap at 500 characters, counted in chars, **including** a trailing `…` added when truncated. A non-string, an empty string, or one that is empty after sanitizing becomes `None`, and is still stripped. | Untrusted text. |
| D8 | **Excluded from `arguments_sha256`, the args ceiling and decline memory.** | The digest covers what runs. A varying rationale must not defeat a decline. |
| D9 | **Migration 0071:** `approval_request.rationale TEXT NULL` and `authz_audit.rationale TEXT NULL`. | Additive, nullable. |
| D10 | **Audit.** The admit-time tool authorization audit row (`authorize_tool`) and the approval decision audit rows (`insert_approval_audit*`, including the no-row refusals) carry the rationale. `authorize_tool` and the audit inserts take `rationale: Option<&str>`. Every non-model caller (list-time authorization, gateway `/mcp`, schedule and task paths) passes an explicit `None`. The admin audit API exposes `rationale` (null when absent). | Every model call is logged, not only gated ones, on rows that already exist per call. |
| D11 | **API and proto.** `ApprovalView.rationale: Option<String>` (JSON `rationale`, string or null) reaches `/v1/approvals` list/detail/decision, SSE `snapshot` / `approval.created` / `approval.resolved`, and the admin approval routes. Proto `kubeclaw.channel.v1.Approval` gains `string rationale = 15;` (empty = none). | Additive; older adapters ignore the field. |
| D12 | **Chat prompt.** `render_prompt_asked` adds one line after the arguments, only when a rationale is present: `The assistant gave this reason (unverified): "<rationale>"`. The text is already sanitized (single line, no control or format characters) and quoted, so it cannot produce an `/approve` or `/deny` line of its own. | Text-only channels (Signal and others) get it with no adapter change. |
| D13 | **Switch** `KUBECLAW_TOOL_RATIONALE=on|off` (default `on`), read once at startup like the other coordinator knobs. `off` stops injection only; stripping stays (D6). Flipping it changes the tool list, and therefore the provider's prompt-cache prefix, which is documented. | Reversible; saves prompt tokens. |
| D14 | **Guard rewrites** keep the model's original rationale. `rewritten_by` still shows. | The reason was given for the call the model asked for. |
| D15 | **Gateway `/mcp` calls** have no model and therefore no rationale (null everywhere). | |
| D16 | **fake-llm unchanged.** Tests put `kubeclaw_rationale` in `CALL_TOOL:` / `CALL_TOOLS:` JSON input, which passes through verbatim. | |
| D17 | **kc-approval-ui** shows an "Assistant's stated reason (unverified)" row in each card's metadata and in history rows, through `S()`. It shows "No reason given" when the value is null or absent, so it works with an older core. `kca-fake` gains the field. | Its own spec addendum lives in that repo. |

## 4. Tests

- Unit:
  - injection over the schema shapes (object, no `properties`, no `type`, `oneOf`/`$ref` skipped, pre-declared name, `additionalProperties: false`);
  - strip (present, absent, non-string, tool declares it, switch off);
  - sanitize and cap (multi-byte boundary, ellipsis within 500, empty after sanitize gives `None`);
  - the prompt line;
  - the config knob.
- Integration (coordinator tests, scripted `FakeLlm`):
  - the tools sent carry the property;
  - the tool's dispatch and the history row do not;
  - the approval row, the `/v1/approvals` and SSE JSON, the admin route and the audit rows carry it;
  - the digest is unchanged by it;
  - a gateway call audits null;
  - the proto roundtrip;
  - the resume path, if D6 finds one.
- e2e: `structured_approvals` drives a gated call with a `kubeclaw_rationale` and asserts it in the API, the prompt and audit, and that the tool did not receive it. `docs_tool_call_rationale` pins the docs.
- UI: node unit tests for the row, and a Playwright test against `kca-fake` (present, absent, hostile text escaped).

## 5. Docs

ADMIN-API (approval fields, audit field), channel-adapter-guide (proto field, prompt line), INSTALL (`KUBECLAW_TOOL_RATIONALE`),
CHANGELOG, PROJECT-STATE, `e2e/gate/affected.map`.

## 6. Non-goals

Requiring a rationale; using it in policy, guards or automatic approval; storing tool arguments; a rationale for gateway calls.
