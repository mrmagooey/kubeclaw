# v2 hook notices: `_meta["kubeclaw/notice"]`

Status: approved (auto-develop; design coherence review passed after two rounds). Cycle 3 of the second scenario-gap
programme (`docs/scenario-gaps.md`, cross-cutting gap 3). Date 2026-10-30. Base: `v2` @ `bba700e8` (drafted against
`ab2faf76`; reconciled with gap 1 and gap 2, see the last section).

## 1. Problem

`on_tool_result`, `on_turn_post` and `on_task_complete` can observe failures and outcomes, but nothing they return
reaches the user. `on_turn_post`'s result is discarded entirely (`crates/coordinator/src/turn/mod.rs`, "Step 10", ~line 3039);
`on_task_complete`'s result is reduced to ok/error by `delivery_outcome` (`crates/coordinator/src/lifecycle.rs:125`);
an `on_tool_result` guard can only pass, replace or withhold the result the model sees. A failure-notifier capability
(scenario 9) can therefore reach only one fixed external destination; an escalation for a denied reply (scenario 5) and
scan findings or completion (scenario 8) cannot be shown in the chat where they happened. There is no principal-to-channel
routing, and this spec does not build one: the notice goes to the conversation the hook ran for.

Capability text that reaches a user must be sanitised and attributed (precedent: `sanitize_user_message`, wire form
`<cap>: <message>`, the adapter rule "render third-party text as plain text").

## 2. Goals and non-goals

Goals:
- A hook-returned instruction to tell the user something: `_meta["kubeclaw/notice"]` on the result of `on_tool_result`,
  `on_turn_post` and `on_task_complete`.
- Delivery as a plain `ORIGIN_UNSOLICITED` Start + End to the originating conversation, durable (survives an offline
  adapter and a coordinator restart), with no LLM call and no quota.
- Sanitised, attributed, length-capped text; bounded volume per capability; audit rows that never carry the text.
- Reference vehicle (`reference/capability-echo`), docs, tests at all three levels.

Non-goals:
- Principal-to-channel routing (notifying a user on a channel or conversation other than the one the hook ran for).
- Notices from `on_attachment`, `on_turn_pre`, `on_turn_reply`, `on_tool_call` (gap 1's argument guard), the lifecycle
  hooks, or the guard `user_message` path (guards already have `user_message` for refusals; lifecycle hooks have no conversation).
- Persisting a notice in `message` or showing it to the model.
- A notice verdict. The gap's word "verdict" is deliberately not used: a notice is orthogonal to verdicts (D2).
- Admin-configurable rate limits; a new `QuotaKind`; a `Features` flag.
- Deduplication against gap 2's typed `tool_failures` on the End (D13).

## 3. Decisions

| # | Decision |
|---|---|
| D1 | Only `on_tool_result`, `on_turn_post` and `on_task_complete` may notify; the gap names them and a notice from any other hook (including the later `on_tool_call` guard) is an unasked second channel. |
| D2 | The carrier is `_meta["kubeclaw/notice"]` (a string), not a verdict value: it must compose with `pass`/`replace`/`deny` on `on_tool_result`, and the other two hooks have no verdicts. |
| D3 | Destination is the originating conversation (`TurnContext` for turn hooks, the task row for `on_task_complete`); no routing table exists. |
| D4 | Delivery is a durable table `hook_notice` drained by a worker modelled on `secrets/notice.rs::run_notice_pass`: at-least-once, survives offline adapters and restarts, multi-replica safe. |
| D5 | Turn-hook notices are buffered in the turn's `trail` and inserted in one transaction right after `run_turn_post_hooks` returns, on every ending path; the turn's End is therefore always already sent. |
| D6 | Notices are wire-only: never shown to the model, never persisted to `message` (a new role would touch context, compaction, export and erasure). |
| D7 | Text goes through `sanitize_user_message` with a new max-chars parameter (300 for existing callers, 500 for notices); wire text is `<cap>: <sanitised text>`; empty-after-sanitising is ignored; a non-string value is ignored with a warning. |
| D8 | At most one notice per (hook, capability) per turn or per task event; first wins, enforced by `dedupe_key UNIQUE` with `ON CONFLICT DO NOTHING`. |
| D9 | At most 20 notices per (principal, capability) per rolling hour, counted from `hook_notice` rows and enforced under `pg_advisory_xact_lock`; excess is dropped and audited. |
| D10 | Audit rows: resource `notice:<cap>`, verb `invoke`, reasons `notice_queued` (allow) and `notice_rate_limited` (deny), never the text; written only when an insert or a rate-limit drop actually happens. |
| D11 | `on_task_complete` honours a notice from an ok result and from an `isError` result (the failure-notifier case); the delivery outcome is still judged as today. |
| D12 | Rows are never deleted on send (`sent_at` is set); pruned 24 h after `created_at`. Channel gone, conversation erased or principal disabled drops a row; an offline instance waits. |
| D13 | Typed `tool_failures` on the End (gap 2) are platform-classified fixed text; notices are separate capability-authored messages; no deduplication between them. |
| D14 | Notices do not pass through `on_turn_reply`: a deliberate carve-out that gap 6 (mandatory hook coverage) must honour. |
| D15 | No new authorization surface: a hook only runs for principals in its scope, and `on_task_complete` keeps its existing checks. |
| D16 | No `Features` flag: unsolicited Ends are base protocol (scheduled turns, task follow-ups, service notices), and the worker sends only to an instance with a live session. |

## 4. The interface

### 4.1 Carrier and hooks

A capability sets `_meta["kubeclaw/notice"]` to a string in the result of `kubeclaw.on_tool_result`,
`kubeclaw.on_turn_post` or `kubeclaw.on_task_complete` (either spelling of the hook name). It is not a verdict: it is read
independently of `_meta["kubeclaw/verdict"]` and composes with any outcome, including `deny`, `replace`, a guard
failure and an `isError` result. No manifest declaration or `hook_config` key is needed; declaring the hook is enough.
The key is ignored on every other hook, `on_tool_call` included: its records come through the same `run_phase`, but
`combine_tool_call` never calls `read_notice`. The `_meta` is read by the coordinator only; it is never forwarded to the model.

`crates/proto/schemas/hook-result.schema.json` documents `_meta["kubeclaw/notice"]` (`{"type": "string"}`) and its
`description` names the three hooks; the schema stays open (`additionalProperties` unconstrained).

### 4.2 Reading and sanitising

`hooks::read_notice(meta: Option<&serde_json::Value>) -> Option<String>`:
- absent key: `None`, silent;
- non-string value: `None` plus a `tracing::warn!` (capability and hook name, never the value);
- string: `sanitize_user_message(raw, NOTICE_MAX_CHARS)`; `None` when nothing is left.

`sanitize_user_message` (`crates/coordinator/src/turn/hooks.rs:338`) becomes `sanitize_user_message(raw: &str,
max_chars: usize) -> Option<String>`. Every existing caller passes `USER_MESSAGE_MAX_CHARS` (300, unchanged); a test pins
that, including the callers `deny_user_message` (hooks.rs:481, which serves `on_turn_pre`, `on_turn_reply` and `on_tool_call` denies) and the inline call at hooks.rs:1833. `pub const NOTICE_MAX_CHARS: usize = 500`. The rules are
unchanged: drop control (Cc) and format (Cf: bidi, zero-width) characters, NFC, collapse all whitespace to single spaces,
trim, truncate to `max_chars` characters.

The cap applies to the capability text before the prefix. The wire text is `<capability>: <sanitised text>`, at most
500 + the capability name + 2 characters (capability names are bounded by the registry name rule). Raw third-party text
is logged at DEBUG only, as for `user_message`.

### 4.3 Limits

- **Per event:** at most one notice per (hook, capability) per turn; at most one per `on_task_complete` event per
  capability. The first one wins; later ones for the same key are dropped silently (the unique `dedupe_key`).
- **Per (principal, capability):** at most 20 notices in a rolling hour (`created_at > now() - interval '1 hour'`),
  across hooks and conversations. This is deliberate: it bounds one capability's volume per user. Constants
  `NOTICE_HOURLY_LIMIT = 20` and `NOTICE_MAX_AGE = 24 h` are documented, not configurable.
- Redelivery of an `on_task_complete` event and any repeated insert of the same `dedupe_key` do not count toward the limit.

### 4.4 Table and migration

Migration `crates/store/migrations/0060_hook_notice.sql` (0059 is the latest: `0059_blob_size_large.sql`):

```sql
CREATE TABLE hook_notice (
    id               UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    principal        UUID        NOT NULL,
    capability       TEXT        NOT NULL,
    hook             TEXT        NOT NULL,
    channel_instance TEXT        NOT NULL,
    conversation_ref TEXT        NOT NULL,
    turn_id          UUID        NULL,
    text             TEXT        NOT NULL,
    dedupe_key       TEXT        NOT NULL UNIQUE,
    created_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    sent_at          TIMESTAMPTZ NULL
);
CREATE INDEX hook_notice_due_idx   ON hook_notice (created_at) WHERE sent_at IS NULL;
CREATE INDEX hook_notice_rate_idx  ON hook_notice (principal, capability, created_at);
CREATE INDEX hook_notice_conv_idx  ON hook_notice (channel_instance, conversation_ref);
```

(spec decision) No foreign keys: the table is pruned and erased explicitly, an audit-adjacent row must not vanish through
a cascade the rate limit relies on, and channel/principal state is re-checked at send time.
`text` holds the sanitised capability text without the prefix; `hook` holds the canonical slash spelling
(`kubeclaw/on_tool_result`, `kubeclaw/on_turn_post`, `kubeclaw/on_task_complete`); `turn_id` is the originating turn
(NULL for `on_task_complete`). A new store module `crates/store/src/hook_notice.rs` owns the SQL (enqueue, due-live
selection, mark sent, prune, erase).

**Dedupe key:** `turn:<turn_id>:<hook>:<cap>` for turn hooks (so `on_tool_result` and `on_turn_post` from the same
capability in the same turn are distinct, and each is capped at one), `event:<task_event_id>:<cap>` for
`on_task_complete` (`<hook>` is the canonical slash spelling).

**Enqueue** (`hook_notice::enqueue`, one transaction per batch of notices from one turn or one event):
1. For each distinct (principal, capability) in the batch, in capability-name order, take
   `pg_advisory_xact_lock(hashtextextended('hook_notice:' || principal || ':' || capability, 0))`.
2. For each notice: if a row with its `dedupe_key` exists, skip silently (no audit, no count). Otherwise count
   `hook_notice` rows for (principal, capability) with `created_at > now() - interval '1 hour'`; if the count is >= 20,
   write the `notice_rate_limited` audit row and insert nothing; else
   `INSERT ... ON CONFLICT (dedupe_key) DO NOTHING` and, when a row was actually inserted, write the `notice_queued` audit
   row.
3. Commit. The audit rows are written in the same transaction, so "insert happened" and "audit written" cannot diverge.

(spec decision) The audit rows are written inside the enqueue transaction rather than best-effort afterwards (as
`write_guard_audits` does), because the rule "audit only when an insert or a rate-limit drop actually happens" is only
checkable there. An enqueue failure is logged (ids and reason, never text) and loses that batch's notices; it never
changes the turn's outcome or the task event's delivery outcome.

**Pruning:** rows with `created_at < now() - interval '24 hours'` are deleted by the worker pass (sent or not).

### 4.5 Buffering and enqueue points

**In-turn hooks.** `TurnTrail` (`turn/mod.rs`, `struct TurnTrail`) gains a mutex-guarded notice buffer keyed by
(hook, capability), at most one entry each (first wins), holding the sanitised text.
- `on_tool_result`: `hooks::run_tool_result_hooks` (hooks.rs:1028) already holds the `Vec<HookRecord>`; it now also returns
  the notices read from them (`read_notice` per record, every outcome that carries a result). Both callers pass them to
  the trail: the call at `turn/mod.rs:1438` (in `call_and_guard_tool`, which receives `guard_authz`; it gains a
  `&TurnTrail` parameter, threaded from its one caller at `turn/mod.rs:2614` inside `run_turn_body`, where `trail` is a
  parameter) and the call at `turn/mod.rs:2216` (the task-result injection path in `run_turn_body`, `trail` in scope). A
  call refused before dispatch (including an `on_tool_call` deny) never reaches `on_tool_result`, so it yields no notice;
  an injection with `core_text` (the core timeout text) skips the result hooks and so yields none either.
- `on_turn_post`: Step 10 already receives `Vec<HookRecord>` from `run_turn_post_hooks` (currently discarded after
  `if let Err`). Its records are read with `read_notice` into the buffer.
- Immediately after `run_turn_post_hooks` returns (success or error) in `run_turn`, the trail's buffered notices are
  enqueued in one `hook_notice::enqueue` call. Step 10 runs after `send_end` on every ending path, so the notice follows
  the turn's End. The worker has no "turn still active" check and no in-process state (multi-replica safe).

**Ending-path matrix.** Step 10 runs for every `Ending`, so buffered notices are enqueued for: completed, errored
(`turn_error`), cancelled, turn-timed-out (`end_interrupted`), guard-refused (`on_turn_pre` deny), and reply-denied or
reply-replaced (`on_turn_reply`) turns. The denied-reply case is scenario 5's escalation use. `on_turn_post`'s own notice
exists only when that hook ran (it is skipped when the turn ended before it could be called). All paths deliver.

**Lost notices (documented).** (a) A notice from an `on_tool_result` call that is mid-flight when the turn is
cancelled or times out is lost: the call's future is dropped before it returns, so there is no record to read. A notice
from an `on_tool_result` that already returned is buffered and survives. (b) A coordinator crash or panic before Step 10
loses that turn's buffered in-turn notices; durability covers everything after enqueue.

**`on_task_complete`.** `task/events.rs::deliver_one` (:262) calls the capability with `call_tool` (:279) and passes the result
to `delivery_outcome`, which sees only `is_error`. It changes to `call_tool_with_meta` (`capability/mod.rs:319`; takes
`(endpoint, token, tool, arguments, delegation, user_credentials, &CallContext)`, passing `None` for delegation and for
user credentials exactly as the current call passes no delegation; returns `CallOutcome { result, meta }`; the in-turn
hook phase `run_phase` already calls it, hooks.rs:1745), keeps `delivery_outcome(&outcome.result)` for the delivery decision, and reads the
notice from `outcome.meta` via `read_notice` whether the result was ok or `isError`. The notice is enqueued for the
task's `channel_instance` + `conversation_ref` with dedupe key `event:<task_event_id>:<cap>`, after `prepare`'s existing
checks (principal active, channel exists, grant, identity mint) and only when the capability call returned a result
(not on a timeout or transport error). Enqueue happens before the outbox row is marked finished, so a crash in between
re-delivers the event and the dedupe key absorbs the duplicate. A task whose `conversation_ref` was erased (the
placeholder `erased:...`) enqueues nothing (the worker would drop it; skipping avoids a pointless row). The payload and
the existing checks of `2026-10-28-v2-task-complete-hook.md` are unchanged.

### 4.6 Worker

`crates/coordinator/src/hook_notice.rs` (new, in the coordinator crate next to `secrets/notice.rs`), with
`run_hook_notice_pass(pool, outbound)` and `spawn_hook_notice_worker`, started in
`crates/coordinator/src/bin/kubeclaw-coordinator.rs` beside `spawn_service_notice_worker` (tick 10 s, batch 50).

Per pass:
1. Prune rows older than 24 h (by the database clock).
2. Select due rows (`sent_at IS NULL`) only for channel instances where `outbound.has_session(instance)` is true, so an
   offline adapter cannot crowd healthy ones out of the batch (as `service_notice::due_live`). Claim a row with
   `FOR UPDATE SKIP LOCKED` so replicas do not double-send.
3. Drop (delete the row) when: the channel instance no longer exists; the conversation `(channel_instance,
   conversation_ref)` no longer exists (erased); or the principal is not active (`kubeclaw_store::task::principal_is_active`,
   the check `task/events.rs` and `task/delivery.rs` use; (spec decision) it is used instead of `notice.rs`'s
   `user_is_enabled_human` because a notice may belong to a non-human or anonymous principal's conversation). The channel
   learns nothing.
4. If the instance went offline since selection, leave the row for a later pass.
5. Otherwise send: `turn_id = uuid::Uuid::new_v4()`; `outbound.bind_turn(&turn_id, instance)`;
   `outbound.send_start(&turn_id, conversation_ref)`; `outbound.send_end(&turn_id, "<cap>: <text>", None,
   OutboundRich::default())`. The Start is `ORIGIN_UNSOLICITED` (a turn id with no recorded meta starts unsolicited,
   `channel/sink.rs` `shape_start`). No error code, no rich content, no attachments.
6. On `Delivered`, `Buffered` or `Deduped`: set `sent_at = now()` (the row stays for the rate limit and is pruned at 24 h).
   On `UnknownInstance`, `Dropped` or a send error: leave the row for the next pass (warn, ids only). Delivery is at least
   once: a crash between `send_end` and the `sent_at` update can repeat a notice.

Interleaving with a following turn in the same conversation is accepted: a notice is a self-contained Start + End with its
own `turn_id`, exactly like service notices. Ordering across notices is by `created_at`.

### 4.7 Audit

Written by `hook_notice::enqueue` through a new store function (the existing `audit::insert_guard_audit` takes a pool and
a fixed `guard:` resource, so it is not reused): `authz_audit` row with `principal` = the notified principal,
`resource` = `notice:<cap>`, `verb` = `invoke`, `verdict` = `allow` for `notice_queued` and `deny` for
`notice_rate_limited`, `reason` = the reason string, `turn_id` = the originating turn (NULL for `on_task_complete`),
`via` = `channel:<instance>`. The text is never written. A dedupe-skipped redelivery writes no audit row.

### 4.8 Erasure

- `store::conversation::erase` and `erase_by_id` (`crates/store/src/conversation.rs:781`, :791; both go through
  `erase_core`) delete `hook_notice` rows with `channel_instance = $1 AND conversation_ref = $2` inside the same
  transaction, beside the `channel_outbound` delete ("#155"), and report the count in `EraseCounts`.
- `store::principal_erase::erase_principal_rows` deletes `hook_notice` rows with `principal = $1` in its transaction and
  reports the count in `PrincipalEraseCounts`.
- A disabled principal's pending rows are dropped at send time (4.6 step 3), as service notices are.

### 4.9 Carve-outs and isolation

- **No `on_turn_reply`.** A notice is capability-authored, attributed, sanitised, length-capped text; it does not pass
  through `on_turn_reply` (which reviews model output). This is recorded as a deliberate carve-out that gap 6
  (mandatory hook coverage) must honour: a mandatory-coverage model for reply guards must not be read as covering
  notices, and must not add a hook pass over them.
- **Model and history isolation.** A notice never enters the prompt, `message`, a summary, an export or any
  `TurnContext` field: `_meta` of a hook result is read by the coordinator only, and the worker writes only to the wire. A
  test pins that the text appears in no model request and in no `message` row.
- **Gap 2.** `tool_failures` on the End (`OutboundEnd.tool_failures = 8`, gated by `Features.tool_events = 10`) are
  separate; a failed tool with a notifying `on_tool_result` produces both, and they are not deduplicated. A notice End is
  sent with `OutboundRich::default()`, so its `tool_failures` is empty and `tool_events` is irrelevant to it; no `Features`
  field is added (the next free number, 11, stays free). The follow-up End that reports a failed or timed-out background
  task is the platform's; an `on_task_complete` notice is the capability's, and they do not interact.
- **Adapters.** The text is untrusted third-party text prefixed with its source; adapters render it as plain text, never
  markup, and do not turn a URL in it into a trusted link (existing rule, `docs/channel-adapter-guide.md`, third-party
  text). No adapter change is required.

## 5. Reference vehicle and conformance

`reference/capability-echo` (`reference/capability-echo/src/main.rs`) returns `_meta["kubeclaw/notice"]` on the trigger string `notice-me`; its `on_tool_call` guard does not react to it:
- `kubeclaw/on_tool_result`: matched against the tool result's `content[].text` (the same haystack as the existing
  `guard-*` triggers); notice text `echo noticed a tool result`;
- `kubeclaw/on_turn_post`: matched against `arguments.text` and `arguments.reply`, which echo receives only when its
  `hook_config` opted in with `include_text`; notice text `echo noticed a finished turn`;
- `kubeclaw/on_task_complete`: matched against the event payload's `description` (and `result` when `include_result`
  is set); notice text `echo noticed a finished task`.

(spec decision) Fixed notice texts per hook, so e2e assertions are exact and the notice never echoes user content back.
The notice rides alongside the hook's existing behaviour (no verdict is changed by it; an `on_tool_result` that also
matches a `guard-*` trigger keeps that verdict). A second trigger `notice-me-long` returns a 600-character string to
exercise the cap, and `notice-me-twice` is not needed (the per-key dedupe is covered by calling two hooks).

**Conformance kit: no new check** (decision). C17 asserts a hook's result shape (a `content` array, `isError` absent or
false) against fixed sample payloads, and the notice is optional and trigger-driven, so no sample payload would elicit
one; a check would test nothing a capability can fail. C17 already accepts extra `_meta` keys. The only conformance
change is wording: the C17 row in `docs/capability-author-guide.md` section 5l notes that a string
`_meta["kubeclaw/notice"]` is accepted on the three observer hooks. The reference capability still passes C17 unchanged. (C17 now also covers `on_tool_call`; a notice there is ignored by design.)

## 6. Docs

- `docs/capability-author-guide.md`: a "Notices: telling the user" subsection (new section `5o-1`, after "5o. Task
  completion hook", which is followed by 5p): carrier, three hooks, sanitising (500 chars, `<cap>: ` prefix), limits (1
  per hook per event, 20 per hour per capability), delivery (after the End, durable, 24 h, plain Start + End), the
  lost-notice rules, `on_task_complete` honouring `isError`, no `on_turn_reply`, never shown to the model; cross-links
  from 5n-1 (`on_tool_result`), the `on_turn_post` description, and 5o; 5n-3 (`on_tool_call`) states it cannot notify; C17 row note.
- `docs/capability-server-guide.md`: hooks table gains the notice key on the three hooks.
- `docs/channel-adapter-guide.md`: unsolicited Ends can carry capability text prefixed `<cap>: `; render as plain text.
- `docs/INSTALL.md`: the limits and the `notice_queued` / `notice_rate_limited` audit reasons; 24 h retention.
- `docs/specs/2026-10-28-v2-task-complete-hook.md`: a pointer that the result's `_meta` notice is now honoured.
- `docs/specs/2026-10-22-v2-guard-hooks.md` and `docs/specs/2026-10-30-v2-tool-call-guard.md`: a pointer for the `on_turn_reply` carve-out (D14) and that `on_tool_call` cannot notify.
- `docs/PROJECT-STATE.md` (line ~2233): narrow "No principal-to-channel routing" (the hook now reaches the originating conversation);
  `docs/scenario-gaps.md` gap 3 marked delivered; `CHANGELOG.md` `[0.1.0]` entry.
- `crates/proto/schemas/hook-result.schema.json` (4.1).

## 7. Testing

Per the project rule all three levels exist and pass.

### Unit
- `read_notice`: valid string; absent key; non-string (number, object, null, bool) ignored with a warning; empty and
  whitespace-only after sanitising ignored; control/bidi/zero-width stripped; whitespace collapsed; truncated to exactly
  500 characters; `NOTICE_MAX_CHARS == 500`.
- `sanitize_user_message(raw, 300)` pins: every existing call site passes 300 (`USER_MESSAGE_MAX_CHARS`), the existing
  sanitiser tests keep passing with the explicit argument, and a 400-char input is 300 at the old sites and 400 at 500.
- Wire text is `<cap>: <text>`, and at most 500 + name + 2 characters.
- `TurnTrail` buffer: first notice per (hook, capability) wins; distinct hooks and capabilities coexist; drain empties it.
- Dedupe-key builders: `turn:<id>:<hook>:<cap>` and `event:<id>:<cap>`; `on_tool_result` and `on_turn_post` keys differ.
- Rate-limit decision function: 19 in the hour allows, 20 refuses, rows older than an hour do not count.
- echo: each of the three hooks returns the notice on `notice-me` and nothing otherwise; `notice-me-long` is 600 chars;
  a guard trigger and `notice-me` together keep the verdict and add the notice.
- `hook-result.schema.json` accepts a string notice and the pinned `_meta` keys; migration present as `0060`.

### Integration (coordinator and store, real Postgres, in-process fake capability and fake sink)
- `on_tool_result` notice is delivered once, after the turn's End, as an `ORIGIN_UNSOLICITED` Start + End with text
  `<cap>: <text>` and a `turn_id` different from the turn's; `hook_notice.sent_at` is set and the row remains.
- `on_turn_post` notice delivered; `on_task_complete` notice delivered to the task's conversation from an ok result and
  from an `isError` result, while the delivery outcome is still judged as today (isError retries/gives up as before).
- A notice alongside a `replace`, a `withhold` (deny), and a closed-guard failure verdict is still delivered.
- Ending paths: completed, errored, cancelled (a notice from an `on_tool_result` that returned before cancel survives; one
  mid-flight is lost), timed-out, `on_turn_pre` deny, `on_turn_reply` deny and replace.
- Same (hook, cap) twice in a turn yields one row; redelivering the same `on_task_complete` event yields one row and one
  audit row.
- Offline adapter: nothing sent, row retained, sent once on reconnect; a restarted worker resends an unsent row; a
  stale (>24 h) row is pruned unsent; a sent row is pruned at 24 h; failed send is retried.
- Drops: channel instance deleted, conversation erased, principal disabled; an offline instance cannot starve a healthy
  one in the batch.
- Rate limit: the 21st notice in an hour for one (principal, capability) is not inserted and writes one
  `notice_rate_limited` deny audit row; a different capability or principal is unaffected; concurrent enqueues cannot
  exceed 20 (advisory lock); a later-hour notice is accepted.
- Audit rows: resource `notice:<cap>`, verb `invoke`, reasons as specified, never the text; none for dedupe skips.
- Erasure: conversation erase (by ref and by id) removes the conversation's `hook_notice` rows and reports the count;
  principal erase removes the principal's rows; other conversations' rows stay.
- Isolation: the notice text appears in no model request body, no `message` row and no summary; a model-visible tool
  result is unchanged by a notice.
- `read_notice` plumbing: `run_tool_result_hooks` returns the notice with the verdict; enqueue failure does not change
  the turn's End or the task event outcome.

### e2e (`e2e/tests/hook_notices.rs`, new; docs pin `e2e/tests/docs_hook_notices.rs`)
- An echo-declared `on_tool_result` notice through a real turn (fake-llm `CALL_TOOL` of a tool whose result contains
  `notice-me`): the http test adapter's `/unsolicited` ends contain `echo: echo noticed a tool result` after the turn's
  own End, the turn's `message` rows contain no notice text, and an `authz_audit` row `notice:echo` / `notice_queued` exists.
- `on_turn_post` notice (echo with `include_text`, user text `notice-me`): read from `/unsolicited`.
- `on_task_complete` notice: a background capability task completing (and a failing one, `isError`) delivers the notice to
  the task's conversation.
- Offline then reconnect: the notice arrives once the adapter reattaches.
- Rate limit: 21 triggering turns produce 20 unsolicited notices and one `notice_rate_limited` audit row.
- Conversation delete removes a pending notice (nothing arrives afterwards).
- Docs pin: the guide section, INSTALL limits and the reason strings exist as documented.
- `capability_conformance` stays green unchanged (no new check). New or changed e2e files are mapped in
  `e2e/gate/affected.map` (add `hook_notices` to the `crates/coordinator/src/turn/*`, `crates/coordinator/src/task/*`,
  `crates/store/src/*` and coordinator-root lines); every e2e test calls `ensure_control_plane()`.

## 8. Accepted limits and follow-ups

- Same-conversation only; a user cannot be notified on another channel (principal-to-channel routing is a separate
  product decision).
- A notice from an `on_tool_result` mid-flight at cancel or timeout is lost; a crash or panic before Step 10 loses that
  turn's buffered in-turn notices.
- Delivery is at least once: a crash between send and `sent_at` can repeat a notice. Without adapter `acks`, the sink's
  256-frame in-memory buffer for an instance can drop the oldest frames, as for every unsolicited End.
- A notice may interleave with a following turn in the same conversation; it is self-contained and has its own `turn_id`.
- The 20-per-hour limit is per (principal, capability) across conversations and is not configurable; a skipped duplicate
  does not count.
- Notices bypass `on_turn_reply` (D14); gap 6 must honour the carve-out.
- No per-notice severity, structure, links or attachments; plain text only.
- A tool-result `kubeclaw/notice` from a task-injection (`on_tool_result` at `turn/mod.rs:2061`) is buffered like any
  other and delivered after that follow-up turn's End.

## 9. Reconciliation with gaps 1 and 2

Base moved from `ab2faf76` to `bba700e8` (gap 1 merge `a1706946`, gap 2 merge `bba700e8`).

- Line numbers refreshed: `sanitize_user_message` 335->338, its callers 447/1615->481/1833, `run_tool_result_hooks` 897->1028,
  `call_tool_with_meta` 294->319, the tool-result hook calls 1303/2061->1438/2216 (callers named by function), because
  both merges inserted code ahead of them.
- The in-turn call site is `call_and_guard_tool` (called once, at `turn/mod.rs:2614`), not a "per-call function"; `run_one_tool_call`
  (which holds `admit_tool_call` and the gap 1 guard) does not run `on_tool_result`, so no change there.
- `on_tool_call` (gap 1) shares `run_phase` and its `HookRecord.meta`, so a notice could be read from it; decided it is NOT
  accepted, consistent with D1 (stated hook set is the three observers) and with guards owning `user_message` for refusals. Added
  to non-goals, D1, 4.1 and the docs list; the echo `on_tool_call` guard ignores `notice-me`.
- A call refused before dispatch (including an `on_tool_call` deny) never runs `on_tool_result`, so no notice; documented in 4.5.
- A task injection with `core_text` skips the result hooks (existing code at `turn/mod.rs:2206`): no notice there; documented.
- `deliver_one` switch to `call_tool_with_meta` updated for the new 7-argument signature (`user_credentials` added); still
  passes `None` for delegation and user credentials so the out-of-band call is unchanged.
- Gap 2: a notice End carries empty `tool_failures` (`OutboundRich::default()`); `Features.tool_events` is field 10, so no flag is
  added and 11 remains free; D13 text extended with the proto numbers. The gap 2 follow-up End for failed background tasks does
  not interact with `on_task_complete` notices.
- Audit: confirmed `audit::insert_guard_audit` (`crates/store/src/audit.rs:279`) is pool-based with a fixed `guard:` resource and
  a reason-derived verdict, so the new in-transaction audit insert for `notice:<cap>` is still required (no reuse).
- Docs: author guide now has 5n-3 (`on_tool_call`) and C17 covers `on_tool_call`; 5o-1 stays after 5o (next is 5p); the
  tool-call-guard spec gets the same pointer as the guard-hooks spec. `affected.map` lines named for the new e2e test.
- Migration number confirmed: latest on disk is `0059_blob_size_large.sql`, so `0060_hook_notice.sql` stands.

## Addendum (2026-10-30): mandatory scope

The carve-out of this section is honoured by `docs/specs/2026-10-30-v2-mandatory-hook-coverage.md` (decision D13): a mandatory `on_turn_reply` guard does not review notices.
