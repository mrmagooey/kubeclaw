# v2 guard hooks: pre-model veto and tool-result hook

Status: approved (auto-develop; design coherence review passed in round 2). Cycle C of the interface-gaps programme.
Date 2026-10-22. Base: v2 after the tool-approval merge.

## 1. Problem

Hooks are advisory contributors today. `kubeclaw.on_turn_pre` can add context, but it is fail-open and cannot refuse a
message; the only fail-closed hook is `kubeclaw.on_attachment`, fixed per kind. And nothing the platform's tools return is
visible to any outside party before the model reads it: a web fetch, a mail body, a stored message from another conversation
or a background task's output reaches the model as it came. The project requires that scanning and classification stay out
of core, so the only way an injection scanner, DLP filter or input policy can exist is as an independent capability behind
a platform interface. That interface is missing (roadmap items G10a, the pre-model veto, and G11, the tool-result hook;
both are one design here).

The platform needs two content-free interfaces: a way for a capability to veto a user message before the model sees it and
before it is stored, and a hook on every tool result that can pass, withhold or replace it, with an operator-configurable
failure policy. Core never inspects content.

## 2. Goals and non-goals

Goals:
- A new hook kind `kubeclaw.on_tool_result` (slash spelling `kubeclaw/on_tool_result`).
- An explicit result verdict, `_meta["kubeclaw/verdict"]`, distinct from a malfunction.
- A per-capability, per-hook failure policy `hook_config.on_error` (`"open"` or `"closed"`) on `on_turn_pre` and
  `on_tool_result`.
- An `include_content` opt-in (disclosure) on `on_tool_result`, in the style of `include_text`.
- A vetoed user message is neither shown to the model nor persisted; a vetoed or replaced tool result is what history holds.
- An audit row per non-pass guard outcome.
- A reference vehicle (`reference/capability-echo`), conformance sample, docs and tests at all three levels.

Non-goals:
- Rewriting user input. A guard can only veto a message; it never supplies replacement text for it.
- Superseded: pre-send reply veto is `kubeclaw.on_turn_reply` (2026-10-23-v2-hook-extensions.md); covered turns do not stream.
- Guarding traffic inside workloads or the workload gateway (`/mcp`, `/v1/messages`): see section 9.
- Sending tool arguments to guards (superseded for `on_tool_call` by docs/specs/2026-10-30-v2-tool-call-guard.md: that hook, and only that hook, receives arguments).
- Scanning, classification or any content logic in core.
- Priority or ordering fields. Order is capability name; there is no other knob.

## 3. The interface

### 3.1 Hook kind names

Exact strings:

| Spelling | String |
|---|---|
| dotted (preferred) | `kubeclaw.on_tool_result` |
| slash | `kubeclaw/on_tool_result` |

Both are accepted; if a capability declares both, the existing rule applies (dotted wins, and PUT refuses a manifest that
declares both spellings as `doubly_declared_hooks` does today). Changes:

- `crates/store/src/hook_names.rs`: store `HookKind` gains `OnToolResult`; add it to `ALL`, the slash and dotted tables,
  `canonical()`, `all_names()` (now 14 names) and `declared_spelling`. The lifecycle mapper treats it as a non-lifecycle kind.
- `crates/coordinator/src/turn/hooks.rs`: coordinator `HookKind` gains `OnToolResult` (`reserved_name()`, `hook()`). The
  hard-coded `fails_closed()` is removed as the policy source (section 3.4); `OnAttachment` keeps its fixed closed posture.
- `crates/proto/schemas/manifest-capability.schema.json`: both enums (`hooks[]` items and the `hook_config` `propertyNames`)
  gain the two strings.
- New `crates/proto/schemas/hook-on-tool-result-args.schema.json` (section 4.2), registered in `crates/proto/src/schema.rs`
  and covered in `crates/proto/tests/schemas.rs`.
- `hook-result.schema.json` documents `_meta["kubeclaw/verdict"]` (section 5.1).
- `crates/coordinator/src/admin/validation.rs`: `unknown_hooks` accepts the new names.
- No SQL migration: `capability_manifest.hooks` is `TEXT[]` with no CHECK and `hook_config` is JSONB.

The hook is served as a capability tool of the declared name and is never model-visible nor callable through the gateway
(it carries the reserved `kubeclaw.`/`kubeclaw/` prefix: `hook_not_callable`), exactly as the other hooks.

### 3.2 `hook_config` members

Capability manifest `hook_config` (`manifest-capability.schema.json`, value objects keep `additionalProperties: false`):

| Member | Type | Allowed on | Default |
|---|---|---|---|
| `budget_secs` | integer 1..30 | `on_attachment`, `on_turn_pre`, `on_turn_post`, **`on_tool_result`** | 10 |
| `mime` | array 1..16 | `on_attachment` (unchanged) | none |
| `include_text` | boolean | `on_turn_pre`, `on_turn_post` (unchanged) | false |
| `on_error` (new) | `"open"` \| `"closed"` | `on_turn_pre`, `on_tool_result` only | `on_turn_pre`: `"open"`; `on_tool_result`: `"closed"` |
| `include_content` (new) | boolean | `on_tool_result` only | false |

`HookConfig` (`crates/store/src/hook_config.rs`, `deny_unknown_fields`) gains `on_error: Option<String>` and
`include_content: Option<bool>`, with accessors `on_error_for(kind)` (returns the configured value or the kind default) and
`include_content_for(kind)` (only `OnToolResult`, only explicit `true`), and `CapabilityRow` helpers beside
`hook_include_text`. `budget_for` is extended to `OnToolResult` (clamp 1..30, default 10 s).

`on_attachment` stays fixed fail-closed (its posture is not configurable). `on_turn_post` has no failure policy (it runs after
the reply is sent) and lifecycle hooks are outbox-driven; `on_error` is refused for both.

PUT validation (`hook_config_errors`, `PUT /admin/registry/capabilities/:name`): a violation returns `400` with the
existing validation-error body, naming the member and hook, in the style of the existing `include_text` message:

- `hook_config on_error is only allowed on kubeclaw.on_turn_pre and kubeclaw.on_tool_result, not {hook}`
- `hook_config on_error must be "open" or "closed"` (for any other string value; a non-string value is refused earlier by the
  manifest schema, which types `on_error` as a string, with the schema validation error)
- `hook_config include_content is only allowed on kubeclaw.on_tool_result, not {hook}`
- `budget_secs` on `on_tool_result` is accepted; the range message is unchanged.

Lenient DB read (`hook_config_from_db`): a stored value is never a startup or turn error.
- Unknown or non-string `on_error` reads as `"closed"` (fail toward safe) and logs `warn`; a missing `on_error` reads as the kind
  default.
- Non-bool `include_content` reads as `false` (disclosure fails closed), with the same `warn` as `include_text` today.
- `on_error` stored on a kind that does not allow it is ignored with `warn`.

Disclosure widening: enabling `include_content` (false or absent to true, or a new capability that declares it true) is logged
at the existing site (`registry_routes.rs`) alongside `include_text`: `tracing::info!/warn "admin registry hook include_content
widened"`, log only (no audit row), as for `include_text`.

### 3.3 The verdict

A guard answers through the hook call's result `_meta`:

```json
{ "content": [], "isError": false, "_meta": { "kubeclaw/verdict": "deny", "kubeclaw/user_message": "..." } }
```

`_meta["kubeclaw/verdict"]` is a string with exactly these values:

| Value | Meaning | Allowed on |
|---|---|---|
| `"deny"` | veto | `on_turn_pre`, `on_tool_result` |
| `"replace"` | replace the tool result with the hook's text | `on_tool_result` only |

No verdict key means pass. A verdict wins over `isError`: a guard may answer `deny` with `isError: true`. The existing
`_meta["kubeclaw/user_message"]` is read only for an `on_turn_pre` deny (sanitised as in section 5.4). On `on_attachment`,
`on_turn_post` and lifecycle hooks a verdict is ignored (logged at `debug`) and the existing behaviour is unchanged.

**Failure** (the single definition used by every policy below): a timeout; a transport error; an identity or delegation mint
failure; an oversize payload; an `isError: true` result WITHOUT a valid verdict; an unknown verdict string; a non-string
verdict; a `replace` with no non-empty text block; a `replace` on `on_turn_pre`; a replacement text over the size ceiling
(section 5.3).

### 3.4 Failure policy and the verdict table

Policy is per row: `run_phase` selects by the row's `on_error` for `on_turn_pre`/`on_tool_result`, and by the fixed rule for
`on_attachment` (closed), `on_turn_post` (open) instead of `kind.fails_closed()`.

| Kind | Result | `on_error: "open"` | `on_error: "closed"` |
|---|---|---|---|
| `on_turn_pre` | no verdict, ok | pass; content injected as today | same |
| `on_turn_pre` | `deny` (isError or not) | turn refused: wire `<cap>: <sanitized kubeclaw/user_message>` or `<cap>: message declined`; user row not persisted; outcome `refused`; audit `turn_denied` | same |
| `on_turn_pre` | `replace` | Failure | Failure |
| `on_turn_pre` | Failure | `warn`, continue (as today) | turn ends: wire `<cap>: guard unavailable`; user row not persisted; outcome `failed`; audit `turn_guard_failed` |
| `on_tool_result` | no verdict, ok (content ignored) | pass | pass |
| `on_tool_result` | `deny` | withheld: model gets isError `tool result withheld by <cap>`; audit `result_denied` | same |
| `on_tool_result` | `replace` (valid) | result = hook text blocks joined with `"\n"`, `is_error` kept from the original; audit `result_replaced` | same |
| `on_tool_result` | Failure | pass (`warn`) | withheld: isError `tool result withheld: guard <cap> unavailable`; audit `result_guard_failed` |
| `on_attachment` / `on_turn_post` / lifecycle | any verdict | ignored (`debug`); existing behaviour unchanged | n/a |

`<cap>` is the capability name. A `deny` is honoured under both `on_error` values: policy governs malfunctions, never
decisions.

## 4. What a guard receives

### 4.1 `on_turn_pre`

Arguments unchanged: `{"turn_kind": "inbound"|"scheduled"|"task_result", "first_turn": bool}` plus `"text"` only for a row
with `include_text: true` and a text present. `first_turn` is now computed before the user row is inserted (section 7.2).
`hook-on-turn-pre-args.schema.json` is unchanged.

### 4.2 `on_tool_result`

Arguments (`hook-on-tool-result-args.schema.json`, `additionalProperties: false`, "the exact object the turn loop builds"):

```json
{
  "tool": "echo__echo",
  "source": "capability",
  "is_error": false,
  "turn_kind": "inbound",
  "content": [ { "type": "text", "text": "..." } ]
}
```

- `tool` (string, required): the model-visible tool name. For `source: "task"` it is the originating tool's name.
- `source` (string, required): the full enum `"builtin" | "registry" | "capability" | "task"`.
- `is_error` (boolean, required): the result's `isError`.
- `turn_kind` (string, required): `"inbound" | "scheduled" | "task_result"`.
- `content` (array of MCP content blocks, optional): the raw MCP `content` array exactly as the tool returned it, present ONLY
  for a row with `include_content: true`. Never normalised, truncated or rendered.

Request `_meta` carries `"kubeclaw/turn_id"` (as for every hook) and, new for this hook, `"kubeclaw/tool_use_id"` (the
existing `CallContext.tool_use_id` field). Tool arguments are never sent (superseded for `on_tool_call` by docs/specs/2026-10-30-v2-tool-call-guard.md: that hook, and only that hook, receives arguments). The payload is built per row (content is never
shared with a row that did not opt in) under the existing 8 MiB per-row inline ceiling (`MAX_INLINE_CONTENT_BYTES`);
oversize follows the row's `on_error` (Failure).

## 5. Behaviour: results

### 5.1 Combining several guards

All rows of a phase run concurrently (`run_phase`, latency = the maximum budget, not the sum). Records are examined in
capability-name order. For `on_tool_result`:
- any `deny` wins; the reason names the first denying guard by name;
- otherwise exactly one valid `replace` applies;
- two or more valid `replace` verdicts: the result is withheld, audit `result_ambiguous`;
- a Failure from a closed guard withholds the result (`result_guard_failed`); a deny outranks a replace, and an
  unavailable closed guard outranks a replace (a replace never overrides a withheld result);
- a replacement text is trusted and is not re-scanned by peer guards (documented).

For `on_turn_pre`, any `deny` ends the turn (the first denying guard by name supplies the wire text); a closed Failure ends it
(the first failing guard by name); a deny outranks a closed Failure. A veto does not cancel peers: every guard in the phase is
already in flight.

Operators are told to install at most one redacting guard per principal.

### 5.2 Model-facing and wire texts (exact)

| Case | Text | Where |
|---|---|---|
| `on_tool_result` deny / ambiguous | `tool result withheld by <cap>` | `tool_result` content, `is_error: true` |
| `on_tool_result` closed Failure | `tool result withheld: guard <cap> unavailable` | `tool_result` content, `is_error: true` |
| `on_turn_pre` deny with message | `<cap>: <message>` | wire error text |
| `on_turn_pre` deny without a usable message | `<cap>: message declined` | wire error text |
| `on_turn_pre` closed Failure | `<cap>: guard unavailable` | wire error text |

The wire error code stays `turn_error`. A deny uses a new typed error (`GuardDenied`, carrying the capability and the
sanitised message; `wire_text()` = `<cap>: <message>`) alongside `HookFailed`; `wire_error_text` downcasts both. Display/Debug
never carry capability-authored text; the raw message is logged at `debug` only.

### 5.3 Replacement size ceiling

A `replace` text larger than the call's `max_response_bytes` (the same ceiling the tool call carried) is a Failure. The
replacement text is the hook's text blocks joined with `"\n"`; non-text blocks are ignored; it then flows through the normal
normalisation (`normalize_tool_content`), truncation and framing like any result.

### 5.4 `user_message` sanitisation

`_meta["kubeclaw/user_message"]` on an `on_turn_pre` deny goes through the existing `sanitize_user_message` unchanged
(controls and bidi/zero-width characters removed before NFC, whitespace collapsed, trimmed, truncated to
`USER_MESSAGE_MAX_CHARS` = 300 characters; empty after sanitising means none, giving `<cap>: message declined`). It is ignored
on `on_tool_result`: the model-facing texts of section 5.2 are fixed so a guard cannot inject text into the model through
a deny.

### 5.5 Turn outcome mapping

`on_turn_pre` deny: turn ends, `ending_outcome` and the `on_turn_post` outcome are `refused` (a policy refusal like quota).
Closed Failure: `failed`. `GuardDenied` joins the refusal classification (`is_refusal`, beside `QuotaExceeded`,
`AnonymousQuotaDenied`, `PrincipalDisabled`). An `on_tool_result` withhold does not end the turn: the model receives the
fixed isError text and the turn continues, so it can tell the user.

## 6. Where guards run

### 6.1 Scope

A guard runs for a turn iff the turn principal (plus the channel ceiling) holds `invoke capability:<name>`: the existing hook
rule, because hooks are not RBAC-exempt. A guard is NOT applied to principals without the grant, and its text is never sent
to a capability the principal was not granted. Coverage equals the grant. Docs tell operators to bind guards to every
principal (group or wildcard binding). No startup warning.

### 6.2 Synchronous tool path

New step in the turn loop (`crates/coordinator/src/turn/mod.rs`): between the `Ok(result)` arm of `run_one_tool_call` and
`rich::normalize_tool_content`, on the raw MCP result. It covers EVERYTHING that `run_one_tool_call` returns from dispatch:
builtins (including `read_message`, which returns stored text from the user's other conversations), registry Job tools,
capability tools, and dispatch-time error mappings (a job's exit status plus stderr, transport failures, background start
acks), because those can carry capability-authored text.

NOT guarded: refusals produced before dispatch (unknown tool, quota, re-authorization, argument-schema violation, approval
refusals, the `TASK_RESULT_TOOL` refusal) and the core timeout text of a timed-out task; they are fixed core strings with no
external input.

Running before `normalize_tool_content` matters: normalisation stages rich content (links, images, attachments) for the user
as a side effect, so a withheld or replaced result must not stage anything; the replacement then goes through normalisation.
The history row stores the normalised string of the guarded result, so what later turns see is the guarded text.

### 6.3 Background task results

`task::delivery::build_injection` is split. `TaskInjection` carries the RAW `{content, isError}` (at most 16 MiB, already moved
out of the row, so no extra copy). Normalisation, truncation, framing and rich state move in-turn, after the verdict.

On a `TaskResult` turn the result guard runs inside the turn, before `inject_result` persists the assistant/tool pair, on the
raw result, with `source: "task"` and `turn_kind: "task_result"`. The scope principal and the audit `turn_id` are the
`TaskResult` turn's (the task owner's). A deny or closed Failure persists the pair with the fixed withheld text and the task
is marked delivered: the result is never dropped silently and the model is told it was withheld. A guard outage therefore
permanently withholds that result, the same as on the synchronous path (documented). If `inject_result` returns
`AlreadyHandled` after the guard ran, nothing is persisted and the audit rows written by that attempt stand (they record a
verdict, not a delivery). A redelivered task result is guarded again; `inject_result` is reachable only through this path, so
no persisted pair is unguarded. A timed-out task carries core text and skips the guard.

On a `TaskResult` turn `on_tool_result` precedes `inject_result` and `on_turn_pre` follows it: a pre-model veto leaves the
already guarded pair persisted.

## 7. Behaviour: the user message

### 7.1 Veto semantics

On `on_turn_pre` deny or closed Failure the turn ends before the model call. Because `OutboundStart` is sent first and text
streaming starts only at the model call, the channel sees only Start plus End(error). The wire text is in section 5.2.

### 7.2 Persistence reordered

The user row used to be persisted before the hooks, so a vetoed message would reach the model on the next turn as history.
Instead of rewriting the row, persistence moves: the turn's user row is inserted only after `on_attachment` and `on_turn_pre`
have run with no deny and no closed Failure, and before `load_context`, so `splice_prompt` and `hook_mark` still see the user
row last.

- `first_turn` is computed before the insert as "the conversation has no message rows" (a `TaskResult` turn: false). Hook
  arguments are unchanged.
- Nothing is persisted for a vetoed message: no placeholder, no in-place mutation, no crash window.
- Behaviour change, all pre-model refusals: a message refused by a fail-closed `on_attachment` hook, an
  `AudioTranscriptionUnavailable` refusal, and an `on_turn_pre` deny or closed Failure no longer leave the user row in history.
  Existing tests that assert otherwise are updated.
- Fail-open failures persist the row as today. A cancel or crash during the hook phase loses the not-yet-persisted message (the
  turn produced nothing anyway).
- Attachment blobs survive the hook window (the orphan sweep deletes only blobs older than 1 hour); `BlobGone` still maps to
  a clean turn error.
- A capability that calls back for history during `on_attachment` or `on_turn_pre` does not yet see the current message.

### 7.3 Peers and `on_turn_post`

All `on_turn_pre` hooks run concurrently, so a capability granted `include_text` receives every message text, including one
another guard denies. A two-phase run is rejected (it doubles the latency of every turn, and `include_text` is already an
all-messages disclosure the operator granted). Documented, not prevented.

After a guard deny or an `on_turn_pre` closed Failure, `on_turn_post` receives neither `text` nor `reply`, even for a row with
`include_text: true`: the vetoed text is never handed out after the verdict. Its `outcome` is `refused` or `failed` per
section 5.5.

## 8. Audit

One `authz_audit` row per non-pass guard outcome, written by a store helper that sets the `turn_id` column (like
`insert_approval_audit`; no migration: `resource` is free text and the verb CHECK allows `invoke`):

| Column | Value |
|---|---|
| `principal` | the turn's principal |
| `resource` | `guard:<capability>` (a different prefix from `capability:<name>`, so no authz-denial query matching `capability:` misreads it) |
| `verb` | `invoke` |
| `verdict` | `allow` for `result_replaced`; `deny` for every other reason |
| `reason` | one of `turn_denied`, `turn_guard_failed`, `result_denied`, `result_replaced`, `result_guard_failed`, `result_ambiguous` |
| `turn_id` | the turn's id |
| `via` | `channel:<instance>` |

Pass outcomes write nothing (they would flood). The args, content, message text and replacement text are never written to the
row, the logs (above `debug`) or a metric label. The write is best-effort: a failed insert is logged at `ERROR` (the product
has no metrics export), and the guard action itself is already in the safe direction, so it is never undone or blocked. The
docs list the reason vocabulary.

## 9. Not covered

- The workload gateway: results a capability obtains through `/mcp` or `/v1/messages` (for example a summarising capability's
  sub-loops) are inside that capability and guards do not inspect them. What the capability returns to the coordinator is a
  capability tool result and IS guarded.
- Superseded: pre-send reply veto is `kubeclaw.on_turn_reply` (2026-10-23-v2-hook-extensions.md); covered turns do not stream.
- Core-authored refusals (section 6.2).

## 10. Reference vehicle: `reference/capability-echo`

`reference/capability-echo/src/main.rs` declares `kubeclaw.on_tool_result` / `kubeclaw/on_tool_result` in both spellings (the
declared-hooks list and the tool list) and adds triggers, following the existing magic-name pattern (`fail-user-message`,
`sleep-<n>`):

| Hook | Trigger | Behaviour |
|---|---|---|
| `on_turn_pre` (row with `include_text`) | `text` contains `guard-deny` | `_meta` verdict `deny` with `kubeclaw/user_message` |
| `on_turn_pre` | `text` contains `guard-fail` | `isError` with no verdict (a Failure) |
| `on_turn_pre` | `text` contains `guard-sleep` | sleeps past the budget |
| `on_tool_result` (row with `include_content`) | content contains `guard-withhold` | verdict `deny` |
| `on_tool_result` | content contains `guard-redact` | verdict `replace` with text `[redacted by echo]` |
| `on_tool_result` | content contains `guard-fail` | `isError` with no verdict |
| `on_tool_result` | content contains `guard-sleep` | sleeps past the budget |

`conformance/capability/src/hook_sample.rs` and check C17 gain the `on_tool_result` sample and the verdict key; the
`--hook` flag accepts it.

## 11. Docs

- `docs/capability-author-guide.md` hooks section: the new kind, the `_meta` verdict values, the `on_error` and
  `include_content` members, the verdict table, the Failure definition, the args and the `tool_use_id` meta, the combine rule
  and "install at most one redacting guard", the scope rule and "bind guards to every principal", the user-row behaviour
  change, peers seeing text (section 7.3), `on_turn_post` receiving no text after a deny, the audit reasons, the
  unguarded set and gateway non-goal, and that `user_message` is not honoured on `on_tool_result`.
- `docs/capability-server-guide.md` section 6: the hook table gains `on_tool_result`; the failure-policy sentence at `:97`
  ("You cannot change it, because the manifest has nowhere to carry an override") becomes false and is rewritten to describe
  `on_error`.
- `docs/INSTALL.md`: guard hooks note (scope = grant, wildcard binding, defaults).
- `CHANGELOG.md` under `[0.1.0]`: Added (hook kind, `on_error`, `include_content`, verdicts, audit) and Changed (user row no
  longer persisted for pre-model refusals).
- Docs-gate test `e2e/tests/docs_guard_hooks.rs` (pure file reads, like `docs_tool_approval.rs`) pins: both hook spellings,
  the member names and values, `kubeclaw/verdict` and its values, the exact texts of section 5.2, the audit reason
  vocabulary and resource prefix, the replaced server-guide sentence, the INSTALL note and the CHANGELOG entry.

## 12. Tests

Unit (store, proto, coordinator):
- Verdict parsing: `deny`, `replace`, absent, unknown string, non-string, `replace` on `on_turn_pre`, `replace` with no text,
  over-ceiling replacement, verdict on a kind that ignores it.
- Policy selection per row: `on_error` and kind defaults (`on_turn_pre` open, `on_tool_result` closed); `on_attachment` fixed
  closed; `on_turn_post` open.
- Combine rules: deny dominates; one replace applies; two replaces give ambiguous; replace never overrides a closed Failure;
  ordering by capability name.
- `sanitize_user_message` reuse (300 chars, bidi stripped, empty gives `message declined`); `GuardDenied` wire text and
  `is_refusal`; `ending_outcome` for deny and closed failure.
- Exact model-facing and wire strings of section 5.2.
- `hook_config`: PUT validation for each rule and message in section 3.2 (including `on_error` on `on_attachment`,
  `on_turn_post` and lifecycle, `include_content` on `on_turn_pre`, `budget_secs` on `on_tool_result` accepted); lenient DB
  read (bad `on_error` gives closed with `warn`, bad `include_content` gives false); `widened_include_content`.
- Schemas: `hook-on-tool-result-args` accepts all four sources and refuses an unknown key; manifest enums accept both
  spellings; `hook-result` verdict pin test beside `hook_result_schema_names_the_user_message_key_the_runtime_reads`.
- Store: `HookKind` round trip for both spellings, `all_names()` length 14.
- Insertion helpers: split `build_injection` returns the raw result; normalisation after the verdict.

Integration (`crates/coordinator/tests/capability_hooks.rs` and siblings: `FakeCapability`, real Postgres, real registry):
- `on_turn_pre`: deny (open and closed) refuses with the wire text; closed Failure refuses; open Failure continues; verdict
  `replace` is a Failure.
- User row absent after a deny and after a closed Failure; row present after an open Failure; first_turn correct on the first
  message; an `on_attachment` fail-closed refusal also leaves no row.
- `on_turn_post` gets no `text` and no `reply` after a deny, with `include_text: true`, and the outcome is `refused`.
- `on_tool_result`: pass; deny; closed Failure; open Failure; valid replace (is_error kept); replace without
  `include_content`; ambiguous replaces (two guards) withheld; deny plus replace gives withheld; guards ordered by name.
- A principal without the grant is not guarded and the result passes.
- A `read_message` builtin result is guarded.
- A registry Job tool error (exit plus stderr) and a capability transport-error mapping are guarded; pre-dispatch refusals
  (unknown tool, schema violation) are not.
- A redelivered task result is guarded again and never persisted unguarded; task deny persists the withheld pair and marks the
  task delivered; `AlreadyHandled` persists nothing.
- A withheld result stages no rich content for the user.
- Audit rows: one per non-pass outcome with `resource` `guard:<cap>`, `verb` `invoke`, correct `verdict`, `reason`, `turn_id`,
  `via`; none for pass; a failing audit insert is logged and does not alter the verdict.
- The `tool_use_id` meta is present on the `on_tool_result` call and the hook call still carries `turn_id`; tool arguments
  are absent from the payload.
- Migration-free: the new hook name and members round trip through the loader and admin `PUT`/`GET`.

E2E (real cluster; `reference/capability-echo`, `fake-llm`, the reference `channel-http` adapter; new
`e2e/tests/guard_hooks.rs`, `--test-threads=1`, `ensure_control_plane()`):
- `on_turn_pre` guard: a message containing `guard-deny` returns the channel error `capability-echo: <message>`; the
  database holds no user row for that turn; a later turn does not see the vetoed text; the audit row `turn_denied` exists.
- `guard-fail` with `on_error: "closed"` returns `capability-echo: guard unavailable` and audit `turn_guard_failed`; with
  `on_error` open the turn proceeds.
- `on_tool_result` guard: a tool result containing `guard-withhold` reaches the model as `tool result withheld by
  capability-echo` and the turn completes; `guard-redact` yields `[redacted by echo]` in history; `guard-sleep` with the
  default closed policy yields `tool result withheld: guard capability-echo unavailable`.
- A principal without the grant is not guarded.
- Audit rows for each case are queried through the existing helper.
Task-result guarding is covered at integration level only unless the existing background-task e2e vehicle can drive a
`guard-*` result; the plan says which.

The docs-gate test is `e2e/tests/docs_guard_hooks.rs` (section 11). The full e2e gate runs on the branch before merge, split
in two chunks.

## 13. Compatibility and risks

- Additive for manifests and wire. A manifest carrying `kubeclaw.on_tool_result`, `on_error` or `include_content` is refused
  by an older coordinator (`additionalProperties: false`), so register them after the upgrade.
- Behaviour change: pre-model refusals (section 7.2) no longer persist the user row.
- Latency: a guard adds up to its `budget_secs` per tool result, only when an operator installs one; the per-phase latency is
  the maximum budget because rows run concurrently. Default-closed `on_tool_result` means a flaky scanner withholds results
  but never ends the turn.
- A closed outage on the task path permanently withholds that task result.
- A deny may be answered by a guard that also saw the text; peers granted `include_text` see vetoed text (documented).
- Coverage depends on grants: an ungranted principal is unguarded (documented, by the existing hooks-are-not-RBAC-exempt rule).
- Audit insert failures are logged only; operators lose evidence but never safety.

## 14. Rulings (formerly open questions)

1. `result_ambiguous`: the model-facing text names the first replacing guard by capability name
   (`tool result withheld by <cap>`); one audit row with reason `result_ambiguous` is written for EACH replacing guard.
2. `kubeclaw/tool_use_id` for `source: "task"` is the synthetic tool_use id of the injected pair (the id the persisted
   `tool_use`/`tool_result` rows carry, derived from the task id); it is always present.
3. One audit row per non-pass guard whose record was examined (records are examined in capability-name order), not only for
   the deciding one: every deny and every closed Failure is audited. A `replace` that did not take effect (outranked by a deny
   or a closed Failure) writes no `result_replaced` row, because that row's `allow` verdict would be false evidence.

## Addendum (2026-10-30): notices

`_meta["kubeclaw/notice"]` (`docs/specs/2026-10-30-v2-hook-notices.md`) is read from `on_tool_result` independently of the verdict. A notice never passes through `on_turn_reply` (decision D14): this is a deliberate carve-out that gap 6 (mandatory hook coverage) must honour.

## Addendum (2026-10-30): mandatory scope

The scope rule above (coverage equals the grant) is superseded for a guard whose `hook_config.<hook>.scope` is `"all"`: that guard runs for every principal. See `docs/specs/2026-10-30-v2-mandatory-hook-coverage.md`.
