# v2 hook extensions: reply veto, turn metadata, credentials on on_turn_pre

Status: approved (auto-develop; coherence review round 1 passed, amendments adopted). Cycle E of the remaining-gaps programme.
Date 2026-10-23. Branch `feat/hook-extensions` off v2 @ 72bf4639.

## 1. Problem

Three hook gaps remain after the guard-hooks cycle:

1. **G10b.** Nothing can veto or rewrite the model's reply before the user sees it. The guard-hooks spec lists it as a non-goal
   because replies stream: `run_turn_body` sends an `OutboundChunk` per `TextDelta` (`turn/mod.rs:2018-2021`), including text from
   iterations before a tool call, so a hook run after the turn could only apologise for what the user already read.
2. **G12.** `on_turn_post` cannot learn which tools ran, how they ended, how long they took or what the turn cost, without
   `include_text` (which discloses content).
3. **Credentials.** `on_turn_pre` is the retrieval/memory hook, and it cannot act for the user because hooks never carry the
   per-user credential token (`run_phase` passes `None`).

All three are content-free platform interfaces. Core never inspects text.

## 2. Goals and non-goals

Goals:
- New hook `kubeclaw.on_turn_reply` (slash `kubeclaw/on_turn_reply`): pass, deny or replace the reply before `OutboundEnd`.
- A covered turn emits no `OutboundChunk` at all and persists no unvetted model text.
- `hook_config.include_metadata` on `on_turn_post`: `tools` and `usage`, never arguments, results or text.
- `x-kubeclaw-user-credentials` plus `_meta["kubeclaw/user_services"]` on `on_turn_pre` for a capability that declares
  `user_credentials`, best effort, direct turns only.

Non-goals: guarding failed, cancelled or refused endings (their texts are static platform text); streaming a vetted reply
incrementally; credentials on any other hook; per-token or per-chunk hooks; tool arguments or results in metadata; usage of
compaction summarisation calls; cost in currency.

## 3. The interface

### 3.1 Hook name

| Spelling | String |
|---|---|
| dotted (preferred) | `kubeclaw.on_turn_reply` |
| slash | `kubeclaw/on_turn_reply` |

The convention is unchanged: both accepted, dotted wins if both are stored, PUT refuses both
(`doubly_declared_hooks`). Verified sites to change:
- `crates/store/src/hook_names.rs`: `HookKind::OnTurnReply`; `ALL` becomes `[HookKind; 8]`; `slash()`, `dotted()` arms;
  `all_names()` now returns 16 names (the "fourteen" doc comments update). Lifecycle mapper: non-lifecycle.
- `crates/coordinator/src/turn/hooks.rs`: coordinator `HookKind::OnTurnReply` (`reserved_name()` = `kubeclaw/on_turn_reply`,
  `hook()`); `is_guard()` includes it; `row_policy` uses `row.hook_on_error(kind.hook())`.
- `crates/proto/schemas/manifest-capability.schema.json`: the `hooks[]` item enum and the `hook_config` `propertyNames` enum
  both gain the two strings (16 each).
- `crates/coordinator/src/admin/validation.rs`: `unknown_hooks` needs no code change (it uses `canonical`); its test counts
  and the `hook_config_errors` rules of 3.2 change.
- No SQL migration (`hooks` is `TEXT[]`, `hook_config` JSONB).

The hook is a capability tool of the declared name, never model-visible, never gateway-callable (reserved prefix).

### 3.2 `hook_config` keys

| Key | Type | Allowed on | Default |
|---|---|---|---|
| `budget_secs` | integer 1..30 | now also `on_turn_reply` | 10 |
| `on_error` | `"open"` \| `"closed"` | `on_turn_pre`, `on_tool_result`, **`on_turn_reply`** | reply: `"closed"` |
| `include_text` | boolean | `on_turn_pre`, `on_turn_post`, **`on_turn_reply`** | false |
| `include_metadata` (new) | boolean | **`on_turn_post` only** | false |

`HookConfig` gains `include_metadata: Option<bool>`; `include_metadata_for(config, kind)` is true only for `OnTurnPost` and an
explicit `true`; `CapabilityRow::hook_include_metadata`. `on_error_for` returns `Closed` by default for `OnTurnReply` and honours
the configured value; `budget_for` covers it; `include_text_for` covers it. The lenient DB read treats a non-boolean
`include_metadata` as false (warn) and ignores `on_error` on kinds that do not allow it, as today.

PUT messages (`hook_config_errors`; the three changed ones replace today's strings):
- `hook_config include_text is only allowed on kubeclaw.on_turn_pre, kubeclaw.on_turn_reply and kubeclaw.on_turn_post, not {hook}`
- `hook_config on_error is only allowed on kubeclaw.on_turn_pre, kubeclaw.on_turn_reply and kubeclaw.on_tool_result, not {hook}`
- `hook_config include_metadata is only allowed on kubeclaw.on_turn_post, not {hook}`

Disclosure widening: turning `include_metadata` on, or `include_text` on for `on_turn_reply`, is logged at the existing site
(`registry_routes.rs`): `admin registry hook include_metadata widened` (`widened_include_metadata`), and
`widened_include_text` covers the third kind. Log only.

### 3.3 `on_turn_reply` arguments

New schema `crates/proto/schemas/hook-on-turn-reply-args.schema.json` (`SchemaKind::HookOnTurnReplyArgs`),
`additionalProperties: false`, required `turn_kind` and `reply`:

```json
{"turn_kind": "inbound" | "scheduled" | "task_result", "reply": "...", "text": "..."}
```

- `reply`: `final_text`, the model text of the whole turn (all iterations, concatenated), exactly what `OutboundEnd.text` would
  carry. `""` when the model produced only rich output. Always sent: declaring the hook is the opt-in.
- `text`: only for a row with `include_text: true`, and then exactly the `on_turn_post` `text` rule (inbound text, `""` for
  an attachment-only message, schedule payload; absent for a task-result turn).
- Request `_meta` carries `kubeclaw/turn_id` as for every hook.
- The existing 8 MiB inline ceiling applies per row; over it the row is a Failure (3.5).

### 3.4 Verdict

`_meta["kubeclaw/verdict"]` as defined in guard-hooks 3.3: no key = pass; `"deny"` (with optional
`_meta["kubeclaw/user_message"]`, sanitised by `sanitize_user_message`, 300 chars); `"replace"` (the result `content` text
blocks joined with `"\n"`, non-empty, at most `REPLY_REPLACE_MAX_BYTES` = 65536 bytes). `judge` gains `OnTurnReply`: deny reads
the user message (as `OnTurnPre`); replace is valid (as `OnToolResult`) against that ceiling. Failure keeps the one
definition (timeout, transport, mint, oversize payload, `isError` without verdict, unknown verdict, empty or oversize replace).

### 3.5 Policy and combine

Combine rule `combine_reply(records) -> (ReplyVerdict, Vec<GuardAudit>)`, built on `classify`: deny > closed Failure > replace;
two or more valid replaces are ambiguous. Records are examined in capability-name order; an open Failure warns and
contributes nothing. `ReplyVerdict` is `Pass`, `Replaced(String)` or `Withheld(String)` (the full delivered text).

### 3.6 Delivered texts (exact; sit beside `withheld_by` / `withheld_unavailable` / `MESSAGE_DECLINED` in hooks.rs)

The delivered text is the reply text of a normal completed turn (`OutboundEnd.text`, no error code), not a wire error.

| Case | Delivered text |
|---|---|
| deny with a usable `user_message` | `<cap>: <message>` |
| deny without one (`REPLY_DECLINED = "reply declined"`) | `<cap>: reply declined` |
| closed Failure (`reply_withheld_unavailable(cap)`) | `reply withheld: guard <cap> unavailable` |
| two or more replaces (`reply_withheld_by(cap)`, `cap` = the first replacing guard in capability-name order, e.g. `alpha` for replacers `alpha` and `beta`) | `reply withheld by alpha` |
| one valid replace | the hook's text |

The model never sees these (the turn is over). The `user_message` is third-party text shown to the user, with the same
plain-text rule as `GuardDenied`.

### 3.7 `on_turn_post` metadata

`hook-on-turn-post-args.schema.json` gains three optional properties (still `additionalProperties: false`):

```json
{"turn_kind": "inbound", "outcome": "completed",
 "tools": [{"name": "echo__echo", "source": "capability", "outcome": "ok", "duration_ms": 12}],
 "tools_truncated": true,
 "usage": {"input_tokens": 1830, "output_tokens": 214, "model_calls": 2}}
```

Present only for a row with `include_metadata: true`, on every outcome. Then `tools` (possibly `[]`) and `usage` are always
present; `tools_truncated` only when `true`.
- `tools[].name`: the name the model used (`cap__tool`, registry name, builtin name). For a call whose name is not in the
  visible list the name is `kubeclaw/unknown_tool` (model-chosen text is never forwarded) and `source` is `unknown`.
- `tools[].source`: `capability` | `registry` | `builtin` | `unknown`. The `kubeclaw/task_result` marker call reports
  `builtin`.
- `tools[].outcome`: `ok` | `error` | `refused` | `denied` | `withheld` (section 4.6).
- `tools[].duration_ms`: integer milliseconds, 0 allowed.
- `tools`: in call order, at most 64 entries; further calls are dropped and `tools_truncated: true` is set.
- `usage.model_calls`: the number of main-loop model requests the turn made (required). Compaction summarisation requests are
  not counted.
- `usage.input_tokens` / `usage.output_tokens`: sums over the turn's model calls of the provider's reported prompt tokens
  (the `StreamEvent::Usage` measure, cache fields included, so a long tool loop counts the shared prefix per call) and output
  tokens. Each is present only if at least one call reported it, so a provider that reports no output tokens yields no
  `output_tokens` key. Sums saturate at `u64::MAX` (schema `integer`, minimum 0).

### 3.8 Amendments to the design (deliberate)

- `usage.input_tokens` / `output_tokens` are optional (the design listed them as always present): a provider or a failed
  call may report neither, and a fabricated 0 would be a false measurement. `model_calls` is the required field.
- `tools[].source` gains `unknown` (the design had three values): a tool name the model invented is not in `visible`, so no
  `ToolSource` exists for it.
- Such a call is named `kubeclaw/unknown_tool`, not the model's text: the metadata is promised content-free and a
  model-chosen name is arbitrary model output. The reserved prefix cannot collide with a real tool.

## 4. Behaviour

### 4.1 Which turns are covered

`hooks::reply_hooks_in_scope(deps, ctx, &guard_authz)` runs once per turn, just before the model loop in `run_turn_body`
(after `on_turn_pre`), and returns `Option<ReplyPlan>`: `Some` iff a keyring exists and at least one capability declares
`on_turn_reply` and the principal holds `invoke capability:<name>` (the existing hook scope rule; `GuardAuthz` memoises the
decision so it is audited once per turn). `ReplyPlan` is a snapshot of the planned rows (the authorized `CapabilityRow`s,
declared spelling, budget, `on_error`, `include_text`), taken before the first delta. `reply_covered = plan.is_some()`. The
reply phase (`run_turn_reply_hooks(deps, ctx, &plan, ..)`) calls exactly those rows and does NOT re-enumerate manifests or
re-authorize: a hook registered, removed or re-configured mid-turn changes nothing for this turn (identity and delegation
tokens are still minted at call time). Every turn kind is covered (inbound, scheduled, task follow-up). An `Err` from the
manifest load fails the turn, as the other guard phases do. A covered turn that completes always runs the reply phase,
including a rich-only reply.

### 4.2 Streaming suppression

When `reply_covered`, the `StreamEvent::TextDelta` arm still appends to `turn_text` but does not call
`deps.outbound.send_chunk`. This covers text before tool calls: a covered turn sends zero `OutboundChunk`s, on every channel,
and on cancelled and failed endings too (those send no model text; their End carries the static platform text).
Presence is independent of chunks: `PresenceGuard` (`turn/presence.rs`) uses `send_start`, `send_presence` and `send_presence(false)`
only, and `OutboundSink::send_end` needs no preceding chunk. So a covered turn still shows typing until the verdict, `finish()`
sends `typing = false` before `OutboundEnd`, and a channel that did not declare presence shows nothing until the End.

### 4.3 Where the phase runs

Inside `run_turn_body`, at the point a model response has no tool calls (the `tool_calls.is_empty()` return), so it runs under
the turn's cancel token and deadline race: a cancel or timeout during the phase drops it, and the turn ends as cancelled or
failed with no model text sent and no unvetted text persisted. Order at that point:

1. `reply_covered == false`: today's code, unchanged (append the final row, `finish_turn`).
2. Otherwise run `hooks::run_turn_reply_hooks(deps, ctx, &plan, args, inbound_text)`; combine; write the guard audit rows
   (`write_guard_audits`, best effort).
3. Persist per 4.4.
4. `Pass`: `finish_turn` as today (rich parts kept). `Replaced`/`Withheld`: return `TurnOutput { text: delivered, rich:
   OutboundRich::default() }` and do not call `store_outbound_attachments`: staged attachments and consulted links are dropped
   (the hook judged text only).

Accepted race: `resolve_end` honours a cancel recorded after the body finished (spec R7). If that happens after step 3, the
final row (and any stored rich blobs) are already persisted, vetted, while the user receives the cancelled End. History then
holds a reply the user never saw; it is vetted text, so this is accepted.

5. `run_turn_inner` is unchanged: `post_reply = out.text`, so `on_turn_post` receives the delivered text, and the outcome is
   `completed`.

### 4.4 Persistence of a covered turn

Assistant rows are persisted per iteration by `append_message` (`turn/mod.rs:2059`) and consumed by `load_context`, compaction,
`reconcile_unanswered_tool_uses`, history export and `read_message`. For a covered turn:

- An iteration with tool calls appends its row with the `tool_use` blocks only (text block omitted), exactly as today in every
  other respect (`prompt_tokens` = `measured`, `trail.record`). Its full content (text block first) is kept in a per-turn
  `HeldRows: Vec<(i64, serde_json::Value)>`. An iteration with no text holds nothing.
- The turn loop keeps `ctxw.messages` in memory with the FULL content, so the model's own context within the turn (next
  iteration, `splice_prompt`, estimation) is unaffected.
- The final iteration's row (no tool calls) is NOT inserted before the verdict. A text-only row would otherwise have to
  persist as `[]`, and an empty assistant content is rejected by the provider if a crash left it. It is inserted at step 3.
- Step 3 is one new store function, `kubeclaw_store::conversation::finish_assistant_rows(pool, conv, restores:
  &[(i64, Value)], final_content: &Value, prompt_tokens: Option<i32>) -> Result<i64>`, in ONE transaction:
  `UPDATE message SET content = $2 WHERE id = $1 AND conversation_id = $3 AND role = 'assistant'` per restore (a row erased
  meanwhile updates zero rows and is not an error), then the insert of the final row (NUL-scrubbed like `append_message`),
  returning its id (which `finish_turn` and `trail.record` use).
  - `Pass`: `restores` = every held row (text blocks put back); `final_content` = the original blocks.
  - `Replaced`/`Withheld`: `restores` = empty (earlier rows keep only their `tool_use` blocks and never regain text);
    `final_content` = `[{"type":"text","text": <delivered>}]`. History, export and the next turn's context hold what the
    user saw, so a redaction does not leak through them.
- A crash, cancel or error before step 3 leaves history without any of the turn's model text, never with unvetted text. The
  existing reconcile paths read `tool_use` blocks and are unaffected.
- Mid-turn compaction (`build_prompt` reloads `ctxw` from the database): `HeldRows` is passed to `build_prompt`; after the
  reload each held id still present gets its full content back in memory, and `compact` summarises a copy of `ctxw.messages`
  with held text stripped, so unvetted text can never enter a persisted summary.
- Accepted consequences: `compact` never reads `HeldRows`; it sees only the stripped copy. A summary built from stripped rows
  permanently drops the turn's pre-tool text even when the verdict is `Pass`. A held row already folded into a summary
  (covered by `covers_through`) is skipped by the restore, which only touches ids present in `ctxw.messages`, and the database
  restore (step 3) still updates it harmlessly.
- Other readers see held-back state only until the verdict; `prompt_tokens` is unchanged.

### 4.5 Credentials on `on_turn_pre`

In `run_phase`, for `kind == OnTurnPre` only, in the serial planning loop and after the RBAC check, for a row whose
`user_credentials` is non-empty:
1. If `!ctx.origin.direct`, skip (no query, no audit row). Scheduled and task turns are never direct (`require_direct`).
2. Else call `capability_user_credentials(deps, keyring, ctx, &row, declared)`. It stays a private fn of `turn/mod.rs`: `hooks`
   is a child module of `turn`, so it reaches it as `super::capability_user_credentials` (and `CapabilityUserCredentials`)
   with no visibility change. It performs D0
   (`authorize_credential`, audited as for `tools/call`), resolve (`resolve_capability_user_credentials`), the broker-origin
   check and the mint (`USER_CREDENTIAL_TTL`). `Ok(Some(c))` fills the row's `Planned.user_creds`. Any `Err` (D0 denied, not
   keyed, pending, disabled user, no broker origin, mint failure) is dropped: the hook runs without credentials. The only log
   is the fixed string `on_turn_pre user credentials unavailable; calling without` at `debug` with the capability name;
   nothing from the returned `Value` (refusal text), the token or its claims reaches logs, audit or error text. `Planned`
   and `CapabilityUserCredentials` get manual `Debug` impls that print the capability and service names only.
3. At call time the row's `CallContext` carries `user_services` (so `_meta["kubeclaw/user_services"]` lists exactly what the
   token includes) and the token is passed as the existing `user_credentials` argument of `call_tool_with_meta`
   (`USER_CREDENTIALS_HEADER` = `x-kubeclaw-user-credentials`) instead of `None`. `call_ctx` becomes per-row.

At most one mint per capability per turn (the phase runs once). It applies regardless of `on_error`: availability of the hook
never depends on a user's keys (a closed-policy guard that needs them denies by itself). Other hooks keep `None`. Tool calls to
the same capability keep their whole-call refusal rule unchanged.

### 4.6 Tool outcome classification and timing

`admit_tool_call` returns `Err((RefusalKind, Value))` instead of `Err(Value)`; `ToolCallOutcome::Refused` carries the kind.
`call_and_guard_tool` returns `(Value, ToolRecord { source, outcome })`. The loop in `run_turn_body` takes `Instant::now()`
before the call and records into `TurnTrail.metrics` after it (success or `Err`), so the collector outlives a dropped body.
`duration_ms` is the whole of `call_and_guard_tool`: admission (including quota and any wait for `/approve`), dispatch and
the result guard. A call dropped by cancel or timeout is not recorded.

| Outcome | Code path |
|---|---|
| `ok` | `Dispatched`; after the guard verdict (`Pass`, or `Replaced` with the original `isError`) `result_is_error` is false |
| `error` | `Dispatched` with `isError` true (builtin failure, job failure, capability transport error, credential-denied-in-dispatch); or `call_and_guard_tool` returned `Err` (the turn then fails) |
| `refused` | `RefusalKind::Platform`: `TASK_RESULT_TOOL` marker, `tool_invocation` quota (exceeded and anonymous-denied), unknown tool, argument-schema violation |
| `denied` | `RefusalKind::Policy`: step-9 re-authorization failure, and every approval-gate refusal (declined, expired, `NoUser`, `ArgsTooLarge`, `PromptFailed`, `repeat_declined`, `RECORD_FAILED_TEXT`) |
| `withheld` | `Dispatched` and `ToolResultVerdict::Withheld` (deny, closed Failure, ambiguous). Precedence: `withheld` beats `error`, even when the dispatched result was `isError` |

A `Replaced` result is classified by the ORIGINAL result's `isError` (original error gives `error`, original success `ok`).
`source` comes from `ToolSource` (`Capability`, `Registry`, `Builtin`); a name not found in `visible` is `unknown`. The
task-result injection guard (a task follow-up turn) is not a model tool call and is not listed.

### 4.7 Usage collection

`StreamEvent::Usage` becomes `Usage { input_tokens: u32, output_tokens: Option<u32> }` (an additive, optional field; contract
change: a provider that does not report output tokens sends `None`). `anthropic.rs`: `message_start` keeps decoding
`input_tokens` (cache fields summed) with `output_tokens: None` (the `message_start` count is a placeholder, ignored); the
per-stream decoder state, next to `tool_blocks`, remembers that input total, and a `message_delta` whose `usage.output_tokens`
is a valid non-negative integer yields, before its `End`, `Usage { input_tokens: <remembered>, output_tokens: Some(n) }`
(same input value, so the loop's `measured` is unchanged). If `message_start` yielded no usable usage, no event is added and
the call reports no output tokens (a malformed usage block never fails the stream, as today). `FakeLlm` scripts events; it
emits usage when the test script contains `Usage` events, so the `Usage {` sites that construct or match `StreamEvent::Usage` (43 `Usage {` sites under `crates/`, some of them the unrelated gateway `Usage` structs) gain `output_tokens: None` or `..` and the turn
loop pattern uses the new field. Accumulation is drop-safe: `TurnTrail.metrics` is updated inside the event loop as each `Usage` event arrives (the call's
reported values are stored as the call's current figures, replacing that call's earlier ones, and folded into the totals by a
`CallUsage` guard whose `Drop` adds them). So the `event?` error path, a cancel and a deadline still count the call's
usage seen so far. `model_calls` += 1 when `complete()` returns a stream.

## 5. Persistence

No migration. New store function `finish_assistant_rows` (4.4). `HookConfig` JSON gains `include_metadata`. In-memory only:
`HeldRows`, `TurnTrail.metrics`.

## 6. Audit

Guard audit rows (`insert_guard_audit`, resource `guard:<capability>`, verb `invoke`, `turn_id`, `via` as in guard-hooks 8).
`GuardReason` gains:

| Reason | Verdict column | When |
|---|---|---|
| `reply_denied` | deny | every deny (each denying guard is audited) |
| `reply_guard_failed` | deny | every closed Failure |
| `reply_replaced` | allow | exactly one valid replace that took effect |
| `reply_ambiguous` | deny | one row per replacing guard when two or more replace |

A replace outranked by a deny or closed Failure writes no `reply_replaced` row. Pass writes nothing. Reply text,
`user_message`, replacement text, args and the credential header never appear in audit, logs above `debug` or error text.
Credential D0 decisions on `on_turn_pre` are audited by the existing `authorize_credential` path.

## 7. Errors

- Reply hook infrastructure error (manifest load): the turn fails with the generic `TURN_ERROR_MESSAGE`, nothing persisted for
  the final row.
- Failure under `on_error: "open"`: warn, the original reply is delivered (a pass). Under `"closed"` (default): delivered
  text `reply withheld: guard <cap> unavailable` and `reply_guard_failed`. Docs warn that a down reply guard withholds every
  covered reply.
- `finish_assistant_rows` failure: the turn fails (`?`), no text sent, the `tool_use` rows are reconciled as for any failure.
- `hook_config` PUT violations: 400 with the messages of 3.2. Manifests carrying the new hook or key are refused by an older
  coordinator (`additionalProperties: false`): register after upgrading.
- Credential mint problems never surface (4.5).

## 8. Docs to change (implementation edits; this spec changes none)

- `docs/specs/2026-10-22-v2-guard-hooks.md`: non-goal at line 34 ("A pre-send reply veto (G10b)...") and section 9 (line 343,
  "Reply text that the model has already streamed (G10b)"): replace each with a pointer to this spec: "Superseded: pre-send
  reply veto is `kubeclaw.on_turn_reply` (2026-10-23-v2-hook-extensions.md); covered turns do not stream."
- `docs/specs/2026-10-18-v2-capability-user-credentials.md` section 10 (line 190): "hooks, tasks and gateway calls carrying
  user credentials" becomes "tasks and gateway calls ...", plus "`on_turn_pre` (only) carries them since the hook-extensions
  spec, best effort and direct turns only."
- `docs/capability-server-guide.md` section 6: hook table row for `on_turn_reply`; rows for `on_turn_pre` (credentials) and
  `on_turn_post` (`include_metadata`); the member-list paragraph (`include_text` now on three hooks, `on_error` on three,
  `include_metadata`); the failure-policy paragraph; a covered-turn paragraph (no streaming, rich dropped on deny/replace).
- `docs/capability-author-guide.md`: a new section after 5n-1, "Reply hooks: vetoing or rewriting the reply" (args, verdicts,
  texts of 3.6, `on_error` default closed and the outage warning, no-streaming trade-off, history rewrite, audit reasons,
  "install at most one redacting guard", bind to every principal); the "Learning from turns" note gains metadata (`tools`,
  `usage`, outcome meanings, 64 cap, input tokens count repeated prefixes) and the hook_config reference; the retrieval note
  gains the credential header on `on_turn_pre`.
- `docs/INSTALL.md`: what hooks can see (metadata, credentials on `on_turn_pre`) and the covered-turn behaviour.
- `CHANGELOG.md` `[0.1.0]`: Added (hook, `include_metadata`, usage output tokens, credentials on `on_turn_pre`); Changed
  (covered turns no longer stream; `StreamEvent::Usage` has `output_tokens`; the three PUT messages).
- Docs gate `e2e/tests/docs_hook_extensions.rs` (pure file reads) pins both spellings, the key names, the exact texts of 3.6,
  the four audit reasons, the superseding pointers above, the amended user-credentials sentence and the CHANGELOG entries.

## 9. Testing

Unit:
- store: `HookKind` round trip for both spellings of `on_turn_reply`, `all_names().len() == 16`, `canonical`;
  `hook_config_from_db`/`include_metadata_for` (true only on `OnTurnPost`, non-bool reads false with warn), `on_error_for`
  default closed for reply and honours `open`, `include_text_for`/`budget_for` for reply.
- `hooks.rs`: `judge` for reply (deny with and without message, valid replace, empty replace, over `REPLY_REPLACE_MAX_BYTES`,
  unknown verdict); `combine_reply` (deny beats replace and closed failure; closed failure beats replace; open failure passes;
  one replace; two replaces ambiguous naming the first; name ordering); exact texts of 3.6; audit reasons and verdict columns
  including "no `reply_replaced` row when outranked"; `turn_reply_row_payload` (text only with include_text; drift pin against
  `HookOnTurnReplyArgs`); `turn_post_row_payload` with metadata pinned against the extended schema.
- proto: `hook-on-turn-reply-args` accepts the shapes of 3.3 and refuses unknown keys and a missing `reply`; post-args accepts
  `tools`/`usage`/`tools_truncated`, refuses a bad `source`, `outcome` or negative number; manifest enums accept both spellings.
- `validation.rs`: the three messages of 3.2, `include_metadata` refused on every other kind, `on_error` accepted on reply,
  `widened_include_metadata`, and the old tests updated for the changed strings.
- `anthropic.rs`: `message_start` yields `output_tokens: None`; `message_delta` with `usage.output_tokens` yields `Usage` then
  `End`; absent or malformed `output_tokens` yields only `End`; malformed `message_start` usage adds no output event.
- `turn/mod.rs`: tool outcome mapping as a pure function for every row of 4.6 (including each approval refusal and the
  unknown-tool name masking); 64-entry cap and `tools_truncated`; usage accumulation (two calls, one without output tokens,
  none at all); `strip_held`/restore helper for compaction.
- store (Postgres): `finish_assistant_rows` restores rows and inserts the final row atomically, scopes the update to the
  conversation and role, tolerates an erased row, and rolls back both on an insert failure.

Integration (`crates/coordinator/tests/capability_hooks.rs`, `FakeCapability`, `FakeLlm`, real Postgres):
- Covered pass: zero `send_chunk` calls with a tool round before the text; `OutboundEnd` carries the full text; assistant rows
  have their text blocks back after the turn; `on_turn_post.reply` equals it.
- Covered deny with and without `user_message`, closed failure, ambiguous, valid replace: delivered texts exact; rich output
  dropped; earlier assistant rows hold no text blocks and keep `tool_use`; the final row holds the delivered text; the next
  turn's request to `FakeLlm` carries the delivered text and never the original; audit rows per case.
- Open failure delivers the original; a not-in-scope principal is uncovered and streams as today (chunks sent).
- Snapshot: a reply hook registered (admin PUT) while the turn is mid-tool-call is not run for that turn (chunks were already
  suppressed only if covered at start: here the turn is uncovered, streams and persists as today, the hook is not called); a
  hook removed mid-turn is still called for a covered turn; the next turn sees the change.
- Cancel DURING the reply phase (hook sleeping): no chunk, no model text in history, `end_interrupted` End,
  `on_turn_post.outcome` cancelled. A cancel recorded after the body finished is the accepted race of 4.3 and is not asserted.
- Deadline (`TimedOut`) during the reply phase, and a stream error (`event?`) mid-turn after a tool round on a covered turn:
  each asserts zero chunks, no model text in history, and `on_turn_post.outcome` `failed`.
- A scheduled turn and a task follow-up turn are covered.
- History before the verdict: a hook that reads history during `on_turn_reply` sees no held text.
- Mid-turn compaction on a covered turn (small window): the summary request contains no held text, and the model's next prompt
  still contains it.
- Presence enabled: `typing=true` precedes the End and `typing=false` precedes the End, with zero chunks.
- Metadata: opted-in row gets `tools` (outcomes ok, error, refused via unknown tool, denied via revoked grant, withheld via a
  deny guard, denied via declined approval) with durations and `usage` summed across two scripted calls (`Usage` events with
  and without `output_tokens`); un-opted row gets the two base keys only; a turn refused before the model (guard deny on
  `on_turn_pre`) sends `tools: []` and `model_calls: 0`; a model error after the first call sends `model_calls: 1`, with that
  call's usage counted (drop-safe accumulator).
- Unit: `strip_held` is applied to every `compact` summarisation input (a test over the helper that builds the request, with
  held ids present), `compact` has no `HeldRows` parameter; `Debug`/`Display` of `Planned`, `CapabilityUserCredentials` and
  the call context never contain the token string; precedence rows `withheld` over `error`, Replaced-from-error is `error`.
- Credentials: a direct turn with a keyed template service delivers the header and `_meta["kubeclaw/user_services"]` to the
  `on_turn_pre` call of a capability declaring `user_credentials`; the token is never in logs (captured subscriber); a scheduled
  turn, an unkeyed user and a D0 denial call the hook without header or meta and the turn proceeds; `on_turn_post` and
  `on_tool_result` calls never carry the header; one D0 audit round per capability per turn.
- Admin PUT round trip of the new hook, `include_metadata` accepted on post and refused on pre.

E2E (`e2e/tests/hook_extensions.rs`, cluster; `capability-echo`, `fake-llm`, reference `channel-http`;
`--test-threads=1`; `ensure_control_plane()`; snapshot and restore echo's manifest):
- Echo declares `on_turn_reply` with triggers `reply-deny` (deny with message), `reply-redact` (replace with `[redacted by echo]`),
  `reply-fail` (isError), `reply-sleep` (past budget). Over channel-http, a covered turn's `/stream` shows no chunk frames, only
  the final End with the delivered text; deny, redact and closed failure texts exact; the database holds the delivered text
  and not the original; guard audit rows exist; with `on_error: "open"` the original is delivered.
- Echo's `on_turn_post` with `include_metadata` records args; the next `on_turn_pre` report shows `tools` and `usage` (fake-llm
  emits usage) and no `text`/`reply`.
- Scheduled turn: a schedule row (the helper pattern in `e2e/tests/tool_approval.rs`) fires a covered turn; the channel
  receives no chunk frames, only the End with the vetted text (`reply-redact` in the schedule payload gives
  `[redacted by echo]`).
- Metadata for a denied tool: with a grant revoked for one capability tool mid-conversation (admin API), the next turn's
  `on_turn_pre` report shows that call as `denied`. Refused (unknown tool, schema) and withheld outcomes are integration-only:
  fake-llm's scripted calls cannot reliably invent an unknown tool name or malformed arguments through the real pod stack.
- A keyed second manifest of echo (`user_credentials` from the `capability_user_credentials.rs` fixture) reports in its
  `on_turn_pre` block whether the header and `user_services` arrived: present on a direct turn, absent on a scheduled one.
- Docs gate `docs_hook_extensions.rs`.

The full e2e gate runs on the branch before merge, in two chunks (2 h Bash cap). Every test run is reviewed by an independent
reviewer.

## 10. Reference vehicle and conformance

`reference/capability-echo` declares `kubeclaw/on_turn_reply` and `kubeclaw.on_turn_reply`, adds the triggers of section 9,
records the last `on_turn_post` args per conversation (existing mechanism), and its `on_turn_pre` block reports the credential
header and `user_services` when present. `conformance/capability` `--hook` accepts the new hook; C17 sends
`sample_turn_reply_arguments()` (schema-pinned, includes `text`); the check count stays 17.

## 11. Compatibility and risks

- Covered turns lose incremental streaming and keep nothing on screen but typing until the verdict: latency is the model time
  plus the maximum hook budget. Operators opt in by registering the hook, and docs say so.
- A closed reply guard that is down withholds every covered reply (the default); `on_error: "open"` is the escape hatch.
- History is rewritten for the final turn only; the original text is gone after deny or replace, by design.
- `StreamEvent::Usage` gains a field: every literal in tests and the one pattern in the loop change.
- Hook peers: all `on_turn_reply` rows run concurrently and each sees the original reply; a replacement is trusted and not
  re-scanned (documented, as for tool results).
- Metadata reveals tool names and timing to a capability that opted in; widening is logged.

## 12. Not covered

- Guarding refused, failed, cancelled or timed-out endings, and `send_ephemeral_reply` texts (approval prompts, `/cancel`
  acknowledgements): static platform text.
- Incremental streaming of vetted text, or hooks on partial text.
- Task-result injection (still guarded by `on_tool_result`) in the metadata `tools` list.
- Compaction summary calls in `usage`.
- Credentials on `on_turn_post`, `on_turn_reply`, `on_tool_result` or `on_attachment`.
- Reply text that the model produced for requests made through the workload gateway by a capability's own sub-loops.

## Addendum (2026-10-30): mandatory scope

The reply-guard scope rule (the principal must hold `invoke capability:<name>`) is superseded for an `on_turn_reply` guard whose `hook_config` scope is `"all"`: the plan then includes it for every principal without authorizing. See `docs/specs/2026-10-30-v2-mandatory-hook-coverage.md`.
