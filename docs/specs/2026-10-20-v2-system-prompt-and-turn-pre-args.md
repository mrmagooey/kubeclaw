# Operator system prompt and `on_turn_pre` arguments

Status: approved direction (user, 2026-10-20: "Yes, design and build the first two"; scope
"Instance plus deployment default"; text access "Opt-in via hook_config"; design approved in chat,
then "deliver using auto-develop"). Two independent coherence reviews; the second found it coherent.
Decision log with rationale: session scratchpad `sp-decisions.md` (rows D1-D28, revisions R1-R9).
Base: `v2` @ 53b9956b. Branch: `feat/system-prompt-turn-pre-args`.

## 1. Problem

Nothing an operator configures reaches the model before the conversation: every turn's main LLM
request is sent with `system: None` (`crates/coordinator/src/turn/mod.rs` ~1647), and there is no
setting for one. The only programmable pre-fill is the `kubeclaw/on_turn_pre` hook, which is called
with `{}` (`turn/mod.rs` ~1582): a retrieval capability cannot see the question it should retrieve
for, and cannot tell a conversation's first turn from a later one.

## 2. Goals and non-goals

Goals:
- An operator can set a system prompt per channel instance, and a deployment-wide default used by
  instances that set none.
- An `on_turn_pre` capability learns the turn's kind and whether it is the conversation's first
  turn, and — only if its manifest declares it — the turn's text.
- Existing deployments, instances and capabilities behave exactly as before unless configured.

Non-goals (YAGNI): a per-instance opt-out of the default; text for `on_turn_post`; attachments or a
turn count in `on_turn_pre` arguments; a hook-contributed system prompt; persisting hook output;
any built-in retrieval or memory (core ships interfaces, not content).

## 3. System prompt

### 3.1 Configuration

- Per instance: optional `system_prompt` on the channel-instance manifest
  (`crates/proto/schemas/manifest-channel-instance.schema.json`: `{"type":"string","minLength":1}`).
  Semantic checks in `validate_put_body` (`admin/channel_instance_routes.rs`), each a 400 with a
  message naming `system_prompt`: more than 32768 UTF-8 bytes; whitespace-only; contains NUL.
- Stored in a new nullable column `channel_instance.system_prompt TEXT`, migration
  `crates/store/migrations/0050_channel_instance_system_prompt.sql` (comment header and
  `COMMENT ON COLUMN`, like 0048). Existing rows read NULL.
- A PUT is a full replace, as for every other optional instance field: a PUT without
  `system_prompt` clears it (the store `UPDATE` writes every column).
- Deployment default: env `KUBECLAW_DEFAULT_SYSTEM_PROMPT`, read once at coordinator startup into a
  new `TurnDeps` field beside `model`/`context_window_tokens`. Unset, empty or whitespace-only means
  no default. Over 32768 bytes: startup fails with an error naming the variable and the cap. It is
  not set in `deploy/base`; INSTALL shows a kustomize patch that sets it.

### 3.2 Resolution and use

- Pure function `effective_system_prompt(instance: Option<&str>, default: Option<&str>) ->
  Option<String>`: the instance's value if set, else the default if set, else `None`.
- Read per turn: one query (`SELECT system_prompt FROM channel_instance WHERE id = $1`) in
  `run_turn_body` before the LLM loop; a missing row is treated as unset. An admin PUT therefore
  applies from the next turn.
- Applies to every turn kind (inbound, scheduled, task-result follow-up): every turn has a
  `channel_instance`.
- Sent as `CompletionRequest.system` on the turn loop's requests only. The compaction request keeps
  `context::SUMMARIZE_SYSTEM_PROMPT` unchanged.
- `context::estimate` takes `system: Option<&str>` and adds its chars/4 in the fallback arm (the
  measured-anchor arm already includes it, since providers count `system` in `prompt_tokens`).

### 3.3 Exposure and audit

- Returned by the admin GET and list of channel instances (serialised like the other optional
  fields: omitted when unset). Nothing else ever sees it: not capabilities, hooks, the workload
  gateway, channels or logs.
- `kubeclaw-admin channel-instance put --file` passes bodies through already; its help text names
  `system_prompt`.
- The existing "admin registry put" tracing line for instances gains `system_prompt_bytes` (0 when
  unset). The content is never logged.
- Docs state that whoever holds the admin grant on channel instances can read and set the prompt;
  it is operator configuration, not a secret.

## 4. `on_turn_pre` arguments

### 4.1 Shape

Schema `crates/proto/schemas/hook-on-turn-pre-args.schema.json` (`SchemaKind::HookOnTurnPreArgs`),
`additionalProperties: false`:

```json
{"turn_kind": "inbound" | "scheduled" | "task_result", "first_turn": true, "text": "..."}
```

`turn_kind` and `first_turn` are required; `text` is optional.

### 4.2 Turn kind

New `TurnKind { Inbound, Scheduled, TaskResult }`, a REQUIRED field of `TurnContext` (no
`Default`), set at the three production construction sites: `channel/mod.rs` (~2092, Inbound),
`schedule/mod.rs` (~564, Scheduled), `task/delivery.rs` (~377, TaskResult). Every test helper that
builds a `TurnContext` sets it explicitly.

### 4.3 First turn

Ordering fact this relies on: the turn's own user row (the inbound text, or the schedule payload)
is appended (`turn/mod.rs` ~1477-1545, setting `current_message_id`) before `on_turn_pre` runs
(~1582).

- Inbound and Scheduled: `first_turn` = `NOT EXISTS (SELECT 1 FROM message WHERE
  conversation_id = $1 AND id < $current_message_id)`, queried from `message` directly (compaction
  keeps rows; the loaded context starts after the summary). A scheduled turn that is the
  conversation's first message is a first turn.
- TaskResult: always `false` (a task result always follows an earlier turn).
- A turn with no user row (`current_message_id` is None): `false`.

### 4.4 Text (opt-in)

- Declared per capability: `hook_config: {"kubeclaw.on_turn_pre": {"include_text": true}}` (either
  spelling of the key, as for `budget_secs`/`mime`). Schema: boolean `include_text` in the hook
  entry. `hook_config_errors` (`admin/validation.rs`) refuses it on any other hook: "hook_config
  include_text is only allowed on kubeclaw.on_turn_pre, not {hook}".
- Stored-config reader (`crates/store/src/hook_config.rs`): a non-boolean `include_text` is logged
  at WARN and read as `false` (disclosure fails closed).
- Content: Inbound — the inbound text exactly as received (`""` for an attachment-only message);
  Scheduled — the schedule payload; TaskResult, or no user row — key absent.
- Plumbing: new `hooks::Payload::TurnPre { args, text }`; per capability row, `text` is added only
  if that row's config says `include_text`. Capabilities without it receive `turn_kind` and
  `first_turn` only — these are protocol metadata, not user content, and are sent to every
  `on_turn_pre` capability (the opt-in option the user chose said so explicitly).
- No new size cap. `on_turn_pre` is fail-open: a payload over the existing 8 MiB inline ceiling
  skips that capability's contribution (logged at WARN with the capability name) and the turn
  continues.
- Widening: a capability PUT that turns `include_text` on (a new capability with it on, or a re-put
  flipping false/absent to true) logs `tracing::info!(…, "admin registry hook include_text
  widened")`, like `log_identity_claims_widening`.

### 4.5 Compatibility

- Existing capabilities: no `include_text` in their manifest, so they never receive text after
  upgrade.
- A hook server whose `inputSchema` forbids extra properties and enforces it would now error on the
  new arguments; `on_turn_pre` fails open, so the turn continues without that context, and the
  failure is logged at WARN naming the capability. CHANGELOG carries an upgrade note.

## 5. Reference and test support

- `fake-llm`: when the last user text is exactly `SHOW_SYSTEM`, reply `system: <system>` or
  `system: <none>` (the summarise-prefix branch still wins).
- `capability-echo`: `on_turn_pre` keeps its `HOOK_CONTEXT` block first and byte-identical, and adds
  a second text block `on_turn_pre args: <compact JSON of arguments>` only when `arguments` is a
  non-empty object (so `{}` from an older coordinator gives the old output). This supersedes D22.
- Conformance kit: `--hook` also accepts `kubeclaw.on_turn_pre` / `kubeclaw/on_turn_pre`; C17 sends
  `sample_turn_pre_arguments()` (schema-pinned, includes `text`) for those and the attachment sample
  for `on_attachment`. The check count stays 17; C17's label becomes "hook call".
- e2e coordinator: `e2e/manifests` kustomization adds `KUBECLAW_DEFAULT_SYSTEM_PROMPT=e2e-default`.
  It only shows in replies to `SHOW_SYSTEM`; its estimate cost is ~3 tokens.

## 6. Tests

Unit:
- `effective_system_prompt` precedence (4 cases); default env parsing (unset, blank, valid, over
  cap with the error text).
- `validate_put_body`: valid, over 32768 bytes, whitespace-only, NUL.
- `context::estimate` counts `system` in the fallback arm; a 3-token system does not move a
  compaction boundary case in `context.rs` tests.
- `TurnPre` payload builder: each turn kind, `first_turn` true/false, text present/absent per row
  config; drift pin validating the real payload against `HookOnTurnPreArgs` (like
  `real_attachment_payload_validates_against_the_on_attachment_schema`).
- `hook_config_errors`: `include_text` allowed on on_turn_pre (both spellings), refused elsewhere;
  lenient reader: non-boolean → false.
- Widening detection; fake-llm `SHOW_SYSTEM`; echo second block present/absent; conformance
  `parse_hook` and `sample_turn_pre_arguments` schema pin.

Integration (Postgres fixture):
- Migration 0050: existing rows read NULL. Store PUT round trip; PUT without the field clears it.
- Admin route: PUT 400 for an oversized prompt; GET and list return it.
- Startup: the coordinator's config load with an oversized default returns an error.
- A turn's `CompletionRequest.system` is the instance prompt, else the default, else None (fake
  LLM provider capturing requests); the compaction request still uses the summarise prompt.
- `on_turn_pre` args: first turn true then false; scheduled kind; task-result kind; a capability
  without `include_text` gets no `text` key (upgrade case); with it gets the text; an oversized text
  (> 8 MiB, `TurnContext` built directly, since channels refuse it earlier) skips the hook and the
  turn completes; the user row is written before the hook sees `first_turn`.

e2e (real cluster, real admin routes):
- `kubeclaw-admin channel-instance put --file` sets `system_prompt` on a seeded instance; a turn
  sending `SHOW_SYSTEM` replies with it; a PUT without it falls back to `e2e-default`.
- capability-echo registered through the admin capability PUT with `on_turn_pre`: turn 1 shows
  `first_turn: true`, `turn_kind: inbound`, no text; after a re-put with `include_text: true`,
  turn 2 shows `first_turn: false` and the text.
- A docs-gate test (like the existing `docs_*` files) pins the doc claims below.
- The full e2e gate runs on the branch before merge (covers the context-window tests under the e2e
  default).

## 7. Docs

- `docs/INSTALL.md`: env table row, kustomize patch example, the startup failure on an oversized
  default, the channel-instance `system_prompt` field and its precedence, who can read it.
- `docs/capability-server-guide.md`: the hook table's `on_turn_pre` arguments column; `hook_config`
  line gains `include_text`.
- `docs/capability-author-guide.md`: `hook_config` reference with `include_text`; a short
  "Retrieval before the model" note (how to use `first_turn` and `text`; injected context is per
  turn, not stored).
- Conformance kit docs for `--hook` (wherever C17 is documented).
- `CHANGELOG.md` [0.1.0]: Added (system prompt; on_turn_pre arguments); upgrade notes (PUT without
  `system_prompt` clears it; strict hook `inputSchema`s and the new arguments).
