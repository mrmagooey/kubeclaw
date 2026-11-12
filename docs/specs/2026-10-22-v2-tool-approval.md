# Tool approval: `requires_approval`, `approval_tools` and `/approve`

Status: approved (auto-develop; coherence review passed 2026-10-22 after 3 rounds). Cycle B of the interface-gaps
programme. Branch `feat/tool-approval` off v2 @ 1c0d1875.

## 1. Problem

A tool or capability that does something the user would want to confirm (send mail, delete, spend money) has no way to
say so. Today the only gate is the grant: once a principal may use a tool, the model can call it with any arguments, with
no further consent. A prompt-injected or mistaken model can therefore cause an irreversible action. Asking the model to
"confirm first" is not a control: the model can fake the confirmation.

The platform needs one content-free interface: a manifest flag that suspends the call, asks the human who started the
turn through the channel the turn came from, and resumes only on an answer that the platform itself intercepted (never
model text).

## 2. Goals and non-goals

Goals:
- A registry tool manifest flag `requires_approval` and a capability manifest list `approval_tools`.
- A pending call suspends inside the running turn; the originating channel conversation gets a prompt; the turn's own
  sender answers with the text commands `/approve <code>` or `/deny <code>`, which the platform intercepts before the model
  sees anything.
- Fail closed everywhere: no live human (scheduled and task-result turns), a workload calling through the gateway, a
  prompt that cannot be delivered, a timeout, oversized arguments.
- An audit row per decision.

Non-goals: flagging platform builtins; approving anything for someone other than the turn's sender; a persisted pending
approval or resuming across a coordinator restart; per-argument policies; batching several calls into one prompt; a new
wire field or any change to a channel adapter; approving hook calls; an approval UI beyond text.

## 3. The interface

### 3.1 Registry tool manifest (`crates/proto/schemas/manifest-tool.schema.json`)

New optional property, next to `user_services`:

```json
"requires_approval": {
  "type": "boolean",
  "description": "Every call to this tool is held until the user who started the turn answers /approve or /deny. Default false."
}
```

Absent means `false`. `additionalProperties: false` is unchanged, so the property is the only new accepted key. It may be
combined with `background`; the approval gate runs before the Job starts (section 4.1). `ToolManifest` (store),
`ToolManifestRow` (coordinator jobs) and the loader gain `requires_approval: bool`. The admin `PUT /admin/registry/tools/:name`
accepts it and `GET` returns it (stored `false` is returned as `false`, never omitted).

### 3.2 Capability manifest (`crates/proto/schemas/manifest-capability.schema.json`)

New optional property, next to `hooks`:

```json
"approval_tools": {
  "type": "array",
  "maxItems": 64,
  "uniqueItems": true,
  "items": { "type": "string", "pattern": "^(\\*|[A-Za-z0-9_-]{1,64})$" }
}
```

- An item is `"*"` (every model-visible tool of the capability) or the capability's OWN (unqualified) tool name, using the
  character set and length that the model-name rule already imposes on a capability tool (`is_valid_model_tool_name`,
  `crates/coordinator/src/turn/tools.rs`: `^[a-zA-Z0-9_-]{1,64}$`). That set contains neither `/` nor `.`, so no item can
  start with `kubeclaw/` or `kubeclaw.`: those prefixes are the reserved hook names (`is_reserved_hook_prefix`), which are
  never model-visible and never gated. A tool name outside the set cannot be offered to the model at all, so it cannot be
  flagged.
- Absent or `[]` means no tool is gated. `"*"` covers model-visible tools only; hooks (turn and lifecycle) are never gated.
- A tool of the capability is gated when `"*"` is in the list or its raw name equals an item (exact, case-sensitive).
- The list is not validated against `tools/list` (tools are dynamic). At each `tools/list` the coordinator reads for a turn
  or for the gateway, an item that is not `"*"` and matches no listed tool logs one `WARN` per listing naming the capability
  and item. The flag fails closed for a renamed tool only through `"*"`; the capability guide recommends `"*"` for
  capabilities whose tool names may change.
- `CapabilityManifest` (store), `CapabilityRow` and the registry loader gain `approval_tools: Vec<String>`. Admin `PUT` accepts,
  `GET` returns it (always an array).

### 3.3 Migration

`crates/store/migrations/0052_tool_approval.sql` (the highest existing is `0051_service_position_query_json.sql`):

```sql
ALTER TABLE tool_manifest ADD COLUMN requires_approval BOOLEAN NOT NULL DEFAULT false;
ALTER TABLE capability_manifest ADD COLUMN approval_tools JSONB NOT NULL DEFAULT '[]';
```

with `COMMENT ON COLUMN` lines in the style of 0048. Existing rows keep today's behaviour (nothing gated). A stored
`approval_tools` value is read tolerantly: a non-array or a non-string member is ignored with a `WARN` (never gates
less than the valid members say, never panics).

### 3.4 Configuration

`KUBECLAW_APPROVAL_TIMEOUT_SECONDS`: unset = `120`; otherwise ASCII digits only within `10..=3600`; anything else is a
startup error naming the variable (`parse_bounded_seconds("KUBECLAW_APPROVAL_TIMEOUT_SECONDS", raw, 120, 10, 3600)`,
`crates/coordinator/src/config.rs`). Read once at startup.

### 3.5 The commands

Recognised only in a text-bearing Inbound with `control == None`, on the effective text (for `signed_webhook` the verified
body's text, never `Inbound.text`, exactly as `/secret` does in `prepare`).

Grammar, applied to the effective text:
1. Strip leading Unicode whitespace.
2. The next characters must be `/approve` or `/deny`, compared ASCII case-insensitively, and must be followed by end of
   text or a whitespace character. (`/approved`, `/denying` are ordinary messages.)
3. The remainder is split on Unicode whitespace. Zero tokens, or more than one token, is the usage reply (below).
4. The single token is the code, compared ASCII case-insensitively (it is upper-cased before comparing). A token that is
   not a well-formed code (not 6 characters of the alphabet) is not a usage error: it takes the no-match path, so the
   reply does not reveal the code format check.

A message that is a command is ALWAYS intercepted, whether or not an approval is pending; it never reaches the model, the
queue or conversation history.

Replies (a one-shot reply on a fresh turn id, as `/secret` replies are sent):

| Case | Reply |
|---|---|
| `/approve` matches | Ack text `Approved.` |
| `/deny` matches | Ack text `Denied.` |
| no pending approval matches (unknown, expired, wrong owner, already decided, malformed code, nothing pending) | Error, code `no_pending_approval`, message `No pending approval matches that code.` |
| missing code, or extra tokens | Error, code `approval_usage`, message `Usage: /approve <code> or /deny <code>` |

The no-match reply is one string for every cause: it is not an oracle for other users' pending calls.

### 3.6 The code

6 characters from the alphabet `23456789ABCDEFGHJKMNPQRSTUVWXYZ` (31 characters: no `0`, `1`, `I`, `L`, `O`), drawn from the
operating system CSPRNG by rejection sampling (accept a random byte only if it is below `248 = 31 * 8`, then take it
modulo 31), so there is no modulo bias. 31^6 is about 8.9e8. The code is single-use, bound to one pending call and its
sender, and lives at most the approval timeout; it is a nonce, not a credential.

### 3.7 The prompt

Sent to the originating conversation (section 4.4). Exact template (five lines and one blank line, `\n` separators, no
trailing newline):

```
Approval needed: the assistant wants to run the tool {tool} with these arguments:
{args}

To allow it, reply: /approve {code}
To refuse it, reply: /deny {code}
This request expires at {expiry} UTC (in {seconds} seconds).
```

- `{tool}`: the qualified tool name (`<capability>__<tool>` or the registry name), as the model called it.
- `{args}`: the canonical JSON of the call's arguments, in full: compact serialization (no insignificant whitespace) with
  object keys sorted lexicographically at every level, UTF-8, never truncated.
- `{code}`: the 6-character code, upper case.
- `{expiry}`: `HH:MM:SS` UTC of the pending entry's expiry; `{seconds}`: the whole seconds from sending to expiry (the
  configured approval timeout).

If the canonical args exceed 4000 bytes, no prompt is sent and the call is refused (section 4.2, reason `args_too_large`).
Amended by docs/specs/2026-11-09-v2-approval-args-ceiling.md: the ceiling is `KUBECLAW_APPROVAL_MAX_ARGS_BYTES` (default 4000, 1000 to 32768).
The turn's own time limit may end the wait before the stated expiry; a later `/approve` then gets the no-match reply.

## 4. Behaviour

### 4.1 Order inside `run_one_tool_call` (`crates/coordinator/src/turn/mod.rs`)

Ordering note: the `kubeclaw.on_tool_call` guard runs before the approval prompt (docs/specs/2026-10-30-v2-tool-call-guard.md 4.2), and the prompt shows the guard's rewritten arguments.

Existing order, unchanged: task-result marker refusal, `quota::check_and_consume(ToolInvocation)`, lookup in `visible`,
re-authorize (`authorize_capability` / `authorize_tool`), args-schema check (skipped for builtins). The approval gate is a new
step immediately after the args check and before the `match &tool.source` dispatch (registry, background and capability
alike, so a flagged `background` tool is approved once, before `background::start`). A call that quota, authorization or
the schema check refuses never produces a prompt; the quota unit is consumed at the loop top as for any call.

The gate, for a tool whose source is `Registry` with `requires_approval` or `Capability` gated by `approval_tools`
(builtins are never gated):

1. If the tool's qualified name is in the turn's refused set (section 4.3): return that tool's recorded refusal result at
   once, audit `repeat_declined`, no prompt.
2. If `ctx.kind != TurnKind::Inbound` (Scheduled, TaskResult): refuse with reason `no_user`.
3. Compute the canonical args; if over 4000 bytes: refuse with reason `args_too_large`.
   Amended by docs/specs/2026-11-09-v2-approval-args-ceiling.md: the ceiling is `KUBECLAW_APPROVAL_MAX_ARGS_BYTES` (default 4000, 1000 to 32768).
4. Register a pending entry (section 4.2) and send the prompt (section 4.4). A `RouteOutcome` other than `Delivered` (or an
   error) removes the entry and refuses with reason `prompt_failed`; no wait.
5. Await the first of: the decision, the approval timeout, the turn being dropped (cancel or turn deadline).
6. Decision `approve`: write the audit row `approved`; if that insert fails the call is NOT run and the model gets the
   result `The approval could not be recorded, so the tool call was not run.`. Otherwise dispatch with the args value
   unchanged (it is not touched after the gate; credential, `user_services`, identity-claim and delegation minting happen
   later, inside dispatch, and inject credentials, never arguments).
7. Decision `deny`: refuse with reason `declined`. Timeout: refuse with reason `expired`.

Every refusal (steps 1-7) returns an `isError` tool result and the turn continues, so the model can explain. A refusal row
is written best-effort (a failed insert is logged, never blocks).

Model-visible refusal texts (exact):

| Reason | `tool_result` text |
|---|---|
| `declined` | `The user declined this tool call.` |
| `expired` | `This tool call was not approved before the approval request expired.` |
| `no_user` | `This tool requires approval but no user is present to approve it.` |
| `args_too_large` | `This tool call needs approval but its arguments are too large to review.` |
| `prompt_failed` | `The approval request could not be delivered to the user, so the tool call was not run.` |
| `repeat_declined` | the same text the first refusal of that tool in this turn returned |

Scheduled and TaskResult turns are built at `crates/coordinator/src/schedule/mod.rs` (~565) and
`crates/coordinator/src/task/delivery.rs` (~378); both carry `native_identity: None` and a not-direct origin. They auto-deny
at this same gate, so a flagged background tool can start only from an approved Inbound turn. Reconcile adoption of a
background Job after a restart does not re-dispatch, so it needs no second gate.

### 4.2 The pending registry (`crates/coordinator/src/turn/approval.rs`, new)

`ApprovalRegistry` is in memory, owned by the coordinator, keyed by `SlotKey { channel_instance, conversation_ref }`
(`crates/coordinator/src/turn/control.rs`). At most one pending entry per key (turns are sequential per slot; approval-gated calls
never overlap any other call, they are barriers in the parallel schedule, `2026-11-08-v2-parallel-tool-calls.md`). An entry holds: code, `Owner`, qualified tool name, `expires_at`, and a
`oneshot::Sender<Decision>`.

- `register(key, owner, tool, timeout) -> (code, Receiver, Guard)`. The `Guard` removes the entry on drop (cancel, deadline,
  timeout, normal finish); the guard is held across the await.
- `decide(key, owner, code, Decision) -> Result<(), NoMatch>`: (1) no entry, an expired entry, or `owner != entry.owner`
  returns `NoMatch`; (2) otherwise the code is compared in constant time; a mismatch returns `NoMatch`; (3) a match removes
  the entry atomically under the same lock and sends the decision. A wrong code or a wrong owner never consumes or cancels
  the pending entry. There is no attempt limit (owner-bound, `<= 3600` s life, one generic reply). A second `/approve` for
  the same code finds no entry and gets `NoMatch`.
- The `Owner` is captured at registration from the running turn's admitting sender: `Owner::new(ctx.principal,
  ctx.native_identity)` (anonymous senders are told apart by `native_identity`, exactly as cancel does). A different
  member of a group conversation sending the right code gets `NoMatch`.

### 4.3 Per-turn refused set

The turn keeps a map from QUALIFIED tool name to the refusal text first returned for it. Refusal reasons `declined`,
`expired`, `no_user`, `args_too_large` and `prompt_failed` insert the tool; later calls to that tool in the same turn return
the recorded text immediately with reason `repeat_declined` (audited each time), without a prompt. The map lives for the
turn only. Worst case for a model that keeps retrying other flagged tools is bounded by `MAX_TURN_ITERATIONS` (25) and the
turn deadline; the docs say so.

### 4.4 Delivery of the prompt

The prompt is a one-shot message on a fresh `turn_id`, sent while the running turn keeps its own bindings. It must neither
be stored nor be resent. `RegistryOutboundSink::finish` (`crates/coordinator/src/channel/sink.rs`) reaches the registry's
unbuffered route only in its `EnqueueOutcome::NoConversation` arm; for an existing conversation on an adapter that
declared `acks` it enqueues into `channel_outbound` first, and `respond()`/`end_ack` (used for `/secret` acks) is durable for
such adapters. So the existing path does NOT serve the prompt. Add a sink method built on the existing registry primitive
`route_end_unbuffered_to` (`crates/coordinator/src/channel/registry.rs`, which keys dedupe on `(turn_id, END_KIND)` only and
has no one-active-turn-per-conversation assumption):

`OutboundSink::send_ephemeral_reply(&self, running_turn_id: &str, fresh_turn_id: &str, conversation_ref: &str, text: &str)
-> RouteOutcome` (a trait method, with an implementation in the unit-test fake sink). `RegistryOutboundSink` implements it with the full respond-style
sequence on the fresh `turn_id`:
1. `bind_turn(fresh, instance)`;
2. `pin_turn(fresh, <the session `running_turn_id` is pinned to>)`: the originating session.
   Without the pin an unbuffered End goes to whatever session is live;
3. `set_start_meta(fresh, origin = REPLY)`;
4. `send_start` (live only, via `route_start_to`; never stored);
5. the End with the prompt text, with `apply_features` for the pinned session's declared `Features`, sent through
   `route_end_unbuffered_to(instance, end, pinned_target)` and NEVER enqueued into `channel_outbound`;
6. release the fresh turn's state (`forget_turn`).

The returned `RouteOutcome` decides `prompt_failed`: only `Delivered` counts as sent; `Dropped` (no live session),
`Deduped`, `Buffered`, `UnknownInstance` and any error are `prompt_failed` (fail closed). A lost prompt that was reported `Delivered` cannot be
answered by the user, so the entry expires and the call is denied (`expired`).

Consequences, all pinned by tests: the prompt and its code are never in `channel_outbound`, so the coordinator does not hold
them at rest and never resends them after the decision or expiry; they are never written to conversation history, so the
code never enters model-visible context; `/approve` and `/deny` messages are intercepted before turn admission and are not
written to history either. The adapter's own transcript may keep the prompt and the commands. That is accepted: the code is
a single-use, owner-bound, short-lived nonce (section 3.6), not a credential, and there is no scrub step (the channel
adapter guide says so). A user never sees the prompt on an adapter whose session is gone; the call then fails with
`prompt_failed`.

### 4.5 Interception (`crates/coordinator/src/channel/mod.rs`)

In `prepare` (after `verify_inbound`, after the conversation-owner fast path, after the dedupe key is computed, beside the
`/secret` check and before `refuse_for_dm_only`) a new `Admit::Approval { decision, code, owner, idem, ... }` is produced
when section 3.5 matches. Properties:
- It is not DM-only (unlike `/secret`): a group conversation may use it; the owner match is what binds it.
- It works on every verification scheme, because the command is message text, which `matrix_event` and `signed_webhook`
  authenticate (unlike `CONTROL_CANCEL`, which those schemes refuse).
- It is deduplicated like any Inbound: in the sequenced phase of `handle_inbound_body` it calls `record_seen` on its
  idempotency key; a duplicate delivery gets Start + End `duplicate_delivery` and decides nothing; a dedupe-store failure
  answers `identity_unavailable` as the other branches do.
- Sequencing: the sequence gate orders admission only and the slot is released at enqueue, so `Admit::Approval` does not
  wait for the running turn; it is handled while that turn is blocked awaiting the decision. An ordinary message sent while
  an approval is pending queues behind the running turn as it does behind any running turn; only `/approve`, `/deny` and
  `CONTROL_CANCEL` act on it.
- The sequenced handler resolves the key `SlotKey { instance_id, conversation_ref }` and the owner
  `Owner::new(verified principal, inbound.native_identity)`, calls `ApprovalRegistry::decide`, writes nothing to history,
  and answers with `respond()` using the table in section 3.5.

### 4.6 Cancel, deadline, restart

- Cancel (`CONTROL_CANCEL`) while pending: the existing cancel drops the turn body; the guard removes the entry; the turn
  ends `turn_cancelled` and closes the unanswered tool use with the existing synthetic result. A later `/approve` gets the
  no-match reply. No approval audit row is written for a call that was interrupted (the cancel is audited already).
- Turn deadline (`KUBECLAW_TURN_MAX_SECONDS`): the same path; whichever of the approval timeout and the turn deadline comes
  first wins.
- Coordinator restart: the pending entry is in memory and the in-flight turn is lost with it (existing behaviour: orphan
  tool uses are closed on the next turn). Nothing is persisted; a late `/approve` gets the no-match reply.
- Shutdown while pending is the same as restart.

### 4.7 The workload gateway

The gateway's `/mcp` `tools/call` (`crates/coordinator/src/gateway/mcp.rs`, `tools_call`) refuses any tool that the callee
capability's `approval_tools` covers: there is no human on that path. After the callee manifest is loaded (`get_capability`)
and the hook-prefix check, before `admit_target` and before anything is minted or dialled:

- New `Reason::ApprovalRequired` (`crates/coordinator/src/gateway/error.rs`): HTTP `403`, Anthropic type `permission_error`,
  OpenAI type `permission_error`, message exactly
  `approval_required: this tool requires user approval and cannot be called by a workload`. The code (the part before the
  first `:`) is `approval_required`, consistent with every other gateway refusal (`HookNotCallable` is the model).
- Audit: through `refuse()` is not enough because the row must name the tool, so write one `authz_audit` row with resource
  `approval:<qualified tool>` (`<capability>__<tool>`), verb `invoke`, verdict `deny`, reason `workload_call`, `via` =
  the caller's verified `claims.via`, `turn_id` = the delegation's `turn_id`, principal = the charged principal. If that
  insert fails the refusal still stands (the call is never made); the error is logged.
- `tools/list` is unchanged: the tool stays listed (the flag is not a visibility control).
- Hooks are not gated at the gateway or in the turn (they are `kubeclaw/` and `kubeclaw.` names, refused as
  `hook_not_callable` or invoked by the platform).
- A registry tool with `requires_approval` is not reachable through the gateway (`/mcp` serves capabilities only), so no
  further rule applies.

## 5. Audit

One `authz_audit` row (table from `0004_audit_quota.sql`; `via` column exists) per decision:

| Column | Value |
|---|---|
| `principal` | the turn's principal (gateway: the charged principal) |
| `resource` | `approval:<qualified tool>` (registry name, or `<capability>__<tool>`) |
| `verb` | `invoke` |
| `verdict` | `allow` for `approved`; `deny` for every other reason |
| `reason` | one of `approved`, `declined`, `expired`, `no_user`, `workload_call`, `args_too_large`, `prompt_failed`, `repeat_declined` |
| `turn_id` | the turn's id (gateway: the delegation's turn id) |
| `via` | `channel:<instance>` for the turn path; the caller's `claims.via` for `workload_call` |

A new store helper writes the row with the `turn_id` column (the existing `insert_audit` does not set it, as
`audit_turn_cancel` also writes directly). The args and the code are never written to the audit row, the logs or any
metric label. A `tracing` line at `info` per decision carries `turn_id`, tool and reason, never the args or the code.

## 6. Security and leakage

- The decision comes only from an intercepted command whose sender passed `verify_inbound` and equals the turn's admitting
  sender; the model cannot produce it, and the code never enters model-visible context (section 4.4).
- Owner-bound, single-use, constant-time compare, owner checked before the code, no consuming on a miss (section 4.2).
- Reply strings are identical for every non-match (section 3.5).
- Arguments are shown in full or the call is refused; the user approves exactly the args dispatched.
- Fail closed: no human, workload caller, undeliverable prompt, timeout, oversized args, unreadable audit (for `approved`).
- A group conversation sees the prompt (it is the user's own action in that conversation); only the sender can answer.
- Not an authorization grant: approval never widens what the principal may call; it is checked after authorization.
- Ordering constraint: there is no pre-call arg-mutating hook today. A future one must run before this gate, never after;
  the planned tool-result hook acts on results only. Credential, identity and delegation minting inject credentials, not args.

## 7. Compatibility

Additive. Existing manifests deserialize unchanged (both new fields default to "nothing gated"); the migration adds
defaulted columns. A message that starts with `/approve` or `/deny` and was previously an ordinary message now becomes a
command (documented in the CHANGELOG). Adapters need no change: the commands are text, the prompt and replies are ordinary
one-shot Start + End pairs. An older coordinator given a manifest carrying the new fields refuses it
(`additionalProperties: false`), so register the new fields only after the coordinator upgrade. CHANGELOG [0.1.0] Added.

## 8. Tests

Unit (coordinator, store, proto):
- Command parser: `/approve CODE`, `/DENY code`, leading whitespace and newlines, `/approved` and `/denying` not commands,
  missing code and extra tokens -> usage, malformed token -> no-match path, effective text used for `signed_webhook`.
- Code generator: alphabet only, length 6, no excluded characters, rejection sampling accepts only bytes below 248, outputs
  differ across calls.
- `ApprovalRegistry`: match approve and deny; wrong owner leaves the entry; wrong code leaves the entry; case-insensitive
  code; second decide is `NoMatch`; expired entry is `NoMatch`; guard drop removes the entry; anonymous owners with
  different `native_identity` do not match; one entry per key.
- Prompt rendering: the exact template, canonical (sorted, compact) args, multi-byte UTF-8 args intact, 4000-byte boundary
  (4000 allowed, 4001 refused).
- Schema: `requires_approval` accepts true/false, refuses a string; `approval_tools` accepts `"*"`, `"send_mail"`, refuses
  `"kubeclaw/on_turn_pre"`, `"kubeclaw.on_turn_post"`, `""`, a 65-character name, a name with `.`, `/` or a space, duplicate
  items, more than 64 items.
- Config parser: unset = 120, `10`, `3600` ok; `9`, `3601`, `-1`, ` 5`, empty rejected.
- Gateway `Reason::ApprovalRequired`: status, both error types, message, code `approval_required`.
- Gate decision function for each tool source: builtin never gated; registry flag; capability exact name, `"*"`, non-match.

Integration (turn loop with a fake sink, a fake tool/capability, real Postgres and the real registry):
- Approve: prompt arrives, `decide(approve)` runs the tool, audit row `approved`/`allow` with `turn_id`, `via`, resource.
- Deny, timeout (short test timeout), wrong owner (turn stays pending, then right owner approves), second `/approve`
  no-match, cancel while pending (entry removed, later `/approve` no-match, turn ends `turn_cancelled`).
- Scheduled and TaskResult turns auto-deny (`no_user`, no prompt sent); a flagged background tool starts only after an
  Inbound approval.
- Oversized args refused with no prompt (`args_too_large`); `prompt_failed` for each `RouteOutcome` other than `Delivered`
  (`Dropped`, `Deduped`, `Buffered`, `UnknownInstance`); the call does not run and no wait occurs.
- Repeat-declined: a second call to the same qualified tool in one turn returns the same text, no second prompt, audit
  `repeat_declined`; a different flagged tool still prompts; a new turn prompts again.
- Delivery: with an `acks` adapter no `channel_outbound` row exists for the prompt `turn_id` (End or Start); the prompt goes
  to the originating pinned session even when another session of the instance is attached; the running turn's bindings are
  untouched; after an approval the conversation's `message` rows contain neither the prompt nor the commands.
- `/approve` is handled while the turn is blocked awaiting approval (not queued behind it); the prompt send does not wait on
  the turn slot; an ordinary message sent meanwhile queues.
- Interception: `/approve` in a group conversation, on `matrix_event` and `signed_webhook` verified channels, with a
  duplicate idempotency key (`duplicate_delivery`, nothing decided), from a non-owner of an owned conversation
  (`conversation_not_owned`, as today).
- Store: migration `0052` applies on a database at 0051; manifest round trip for both fields through the loader; admin `PUT`
  accepts and `GET` returns `requires_approval` and `approval_tools`; admin `PUT` refuses a bad item with `400`.
- Gateway: `tools/call` on a gated capability tool refused with `403 approval_required`, nothing dialled, audit row
  `workload_call`; an ungated tool of the same capability and a `"*"` capability behave as specified; hooks unchanged.
- A tool that reaches `tools/list` for the unmatched item logs the single warning.

E2E (real cluster; the reference `channel-http` adapter, `fake-llm`, `capability-echo`, as existing suites use):
new `e2e/tests/tool_approval.rs` (run with `--test-threads=1`, `ensure_control_plane()`):
- Registry tool: register the existing `http_get` fixture tool (`tool-http-get:e2e`) with `requires_approval: true`. The
  turn `CALL_TOOL:http_get:{...}` is posted in the background (`say_in_background`); the prompt is read from the adapter's
  `GET /unsolicited` ring (it is an End with no waiting request); the test posts `/approve <code>` through `POST /message`
  and asserts the reply `Approved.`, the turn finishes with the tool's output, a Job ran, and the audit row exists. Then a
  second turn: `/deny <code>` -> reply `Denied.`, the turn's reply carries `The user declined this tool call.`, and no new
  Job ran.
- Wrong sender and wrong code: another native identity's `/approve <right code>` and the owner's `/approve ZZZZZZ` both get
  `No pending approval matches that code.` and the turn stays pending until the owner answers.
- Capability path: `capability-echo` registered with `approval_tools: ["echo"]` (the seed helper `seed-e2e-fixture` gains
  `--capability-approval-tools <name>:<tool,tool|*>` next to `--capability-uses`); `CALL_TOOL:echo__echo:{...}` prompts,
  approves and returns the echo; `echo__whoami` (not flagged) runs with no prompt.
- Gateway refusal: with a capability that declares `uses.capabilities` of the flagged capability, a gateway `tools/call`
  returns `403` with `approval_required`, and the audit shows `workload_call` (the existing `capability_composition.rs`
  vehicle; if the shipped echo tool cannot make a nested call, the test mints a delegation token via the existing helper).
- Scheduled-turn auto-deny: a schedule whose prompt triggers the flagged tool (existing `schedule_lifecycle.rs`
  mechanism) ends with the `no_user` text and no Job runs. If the schedule vehicle cannot be bound to `CALL_TOOL` in this
  harness the case is covered at integration level only and the plan says so.
- Expiry is covered at integration level only (changing the shared cluster's timeout per test is impractical); the e2e
  asserts the prompt states `in 120 seconds` (the default).

A docs-gate test `e2e/tests/docs_tool_approval.rs` (pure file reads, like `docs_cred_positions.rs`) pins: the two field
names and example in the tool and capability guides, the exact command and reply strings, the refusal texts, the env var
name, default and bounds in INSTALL, the gateway refusal message, the admin API rows, the adapter-guide notes
(section 9), and the CHANGELOG entry.

The full e2e gate runs on the branch before merge, split in two chunks.

## 9. Docs

- `docs/tool-author-guide.md`: manifest section `requires_approval` with the user flow, the prompt, the commands, the
  refusal texts the model sees, the unattended-turn auto-deny, restart behaviour, and that the tool receives exactly the
  approved args. A note in "Limits and refusals" and "Restarts".
- `docs/capability-author-guide.md`: `approval_tools` (items, `"*"`, recommend `"*"` for changing tool names, hooks never
  gated), the gateway refusal `approval_required` for workload callers, the tool's view (it simply is not called on a
  decline), and that a cancelled or timed-out pending call never reaches the capability.
- `docs/ADMIN-API.md`: `requires_approval` on tool `PUT`/`GET`; `approval_tools` row in the capability manifest table with
  its `400` conditions.
- `docs/channel-adapter-guide.md`: no adapter change is required; `/approve` and `/deny` are ordinary text intercepted by
  the coordinator on every verification scheme (not DM-only); the prompt and replies are one-shot Start + End pairs on fresh
  turn ids; the prompt and commands are not stored in the coordinator's durable outbox or history but an adapter's own
  transcript may keep them (a single-use nonce, no scrub needed); adapters must not assume one in-flight `turn_id` per
  `conversation_ref`: they can see an extra Start + End pair while another turn on the same conversation is in flight (as
  with `/secret` replies today).
- `docs/INSTALL.md`: row `KUBECLAW_APPROVAL_TIMEOUT_SECONDS` | `120` | `10..=3600`, digits only, in the environment table.
- `CHANGELOG.md` [0.1.0] Added: tool approval entry covering both fields, migration `0052_tool_approval.sql`, the commands,
  the env var, the gateway refusal, and the compatibility note that a leading `/approve` or `/deny` message is now
  intercepted.
