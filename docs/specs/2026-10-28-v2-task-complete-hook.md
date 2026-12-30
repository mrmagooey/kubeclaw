# v2 `on_task_complete`: out-of-band notification when a task ends

Date 2026-10-28. Branch `feat/task-complete-hook` off v2 after the attachment-handles merge (cycle 3 of 4 in the scenario-gaps programme).
Code citations are against v2 unless marked "attachment-handles".

Note 2026-12-29: the decision that the hook is never sent for a cancelled task is reversed by `docs/specs/2026-12-29-v2-task-cancel-events.md`: the hook now also fires when a task becomes `cancelled`, with `end_reason` and `actor`. The text below is kept as it was written, with `[Amended 2026-12-29: ...]` marks where it no longer holds.

## 1. Context and goal

The gap audit scenario: "A user asks for an nmap scan to be run, and to be notified via email when it is finished."

Today a task ending produces exactly one thing: a follow-up model turn in the ORIGIN conversation. `task_tick` finds `delivery_status = 'pending'`
rows and runs that turn, which needs a live adapter session (`crates/coordinator/src/task/delivery.rs:335-345`) and gives up with one generic notice after
24 h or 50 attempts. If the user is offline (precisely when an email matters), nothing leaves the platform. No route lets a capability
reach a user or a conversation, and nothing tells a capability that a task ended. The existing `on_turn_post` fires on the follow-up turn but carries no task id.

**Product rule** 
The one platform interface it needs is: be told, durably and with the task's identity, that a task ended. This spec adds that interface.

**What is built**
- A reserved hook `kubeclaw/on_task_complete` / `kubeclaw.on_task_complete` (a ninth `HookKind`, 18 names), declared in a capability's `hooks[]`.
- A durable outbox `task_event_outbox`, written in the same transaction as each terminal transition, one row per declaring capability, plus a delivery worker.
- An identity token for the task's principal, carrying the capability's declared `identity_claims`, tagged `purpose = "task_event"`.
- Manifest `hook_config` members `budget_secs` and `include_result`, names, schema, validation, conformance (`--hook`, new C18), reference capability, docs, tests.

**What is NOT built**
- No SMTP, no email, no notification content, no subscription store. The notifier is an independent capability with its own subscribe tool.
- No principal-to-channel routing ("notify me on my other chat channels"): follow-up, section 7.
- No notification on cancel, no relaxing of the unverified-channel email rule (D4 of the principal-claims spec), no ordering, no replay for events before a capability registered. [Amended 2026-12-29: a cancel is now sent too, with `end_reason` and `actor`; see `docs/specs/2026-12-29-v2-task-cancel-events.md`.]
- No change to follow-up delivery, `on_turn_post`, or task statuses. A failing notifier never affects either.

## 2. Decisions

| # | Decision | Why / rejected alternatives |
|---|---|---|
| T1 | **A new lifecycle-style hook, not a turn hook.** `on_task_complete` is delivered from an outbox by a worker, outside any turn. It is added to `store::hook_names::HookKind` (`crates/store/src/hook_names.rs:24` `ALL: [HookKind; 8]` becomes 9, both spellings, 18 names) but never to the turn-path hook runner. | The follow-up turn may never run (user offline). Lifecycle outbox is the proven durable pattern (`lifecycle.rs`, migration 0047). Rejected: run inside the `task_result` follow-up turn via `run_phase` (needs a live session, so fails exactly when email matters). Rejected: a platform "notify principal" API (needs principal-to-channel routing that does not exist; the scenario does not need it). |
| T2 | **Fires on `completed`, `failed`, `timed_out`. Never on `cancelled`.** Three transitions write the outbox (section 3.2): `complete_task` normal path, `complete_task` past-deadline path, and the sweeper `timeout_overdue`. Cancel (user, operator, system, erase, conversation delete) writes none. | "Finished" includes failure and timeout. A cancel is user/operator/system initiated and already known. Docs tell a notifier that "no event" means "not finished". Cancel also leaves `delivery_status` at `none` today (`store/task.rs` `CancelTaskOutcome` doc). | [Amended 2026-12-29: a cancel is now sent too, with `end_reason` and `actor`; see `docs/specs/2026-12-29-v2-task-cancel-events.md`.]
| T3 | **One outbox row per (event, capability), fanned out at WRITE time** to the `capability_manifest` rows whose `hooks` contain either spelling, as `lifecycle_outbox::enqueue_in_tx` does (`store/lifecycle_outbox.rs:33-53`). Recipients are a snapshot: a capability registered later does not receive past events. | Deterministic recipients; one capability's failure never blocks another; no ordering between rows. Rejected: a single row fanned out by the worker (needs per-capability delivery state in a second table). |
| T4 | **Same-transaction write.** The outbox INSERT is inside the transaction (or the single CTE) that flips the task terminal, so an event exists iff the transition committed. | Lifecycle precedent (`lifecycle_outbox.rs:1-3`). Rejected: worker scanning `task` for terminal rows (no stable event id, no per-capability state, races with `result_content` nulling). |
| T5 | **Authorization: the task's principal must be allowed `capability:<name>`**, evaluated by the one `PolicyEngine::authorize` chokepoint under the TASK's recorded channel as the ceiling. Denied: give up `not_authorized` (no retry). Implemented by a new `authorize_capability_for(policy, principal, channel_instance, capability)` in `turn/tools.rs`; `authorize_resource` (`turn/tools.rs:296`) is refactored to take `(principal, channel_instance)` and the `&TurnContext` wrappers (`authorize_capability`, `:252`) call it unchanged. | Operators opt capabilities in per principal with the grants they already use (RBAC per principal, same as turn hooks). `authorize_resource` reads only `ctx.principal` and `ctx.channel_instance` (`:301-308`), so the refactor changes no behaviour. Lifecycle hooks are NOT grant-checked (the principal is the subject); here the principal's data (task text, email) is sent, so a grant is required. |
| T6 | **Payload is built at delivery time from the live task row; `status` is read from it.** Terminal statuses are immutable (`complete_task` returns early on terminal rows, `store/task.rs:589-594`; cancel only moves `running`). The outbox `status` column is audit-only and never read to build the payload. | One source of truth. Exception: the optional result is snapshotted into the row (T9). |
| T7 | **Identity: a `purpose = "task_event"` identity token; empty `conversation_ref`; NO delegation.** Section 4.3 has the full contract and the evidence. | See 4.3: the empty ref is accepted by mint and verify; a distinct purpose stops an unfenced capability accepting the token as an in-turn token. |
| T8 | **Unverified channel keeps the existing D4 rule.** `principal_claims` suppresses `email`/`username`/`groups` iff `channel_verified == Some(false)` (`principal_claims.rs:56-64`) and the token carries `channel_verified`. The notifier must refuse at SUBSCRIBE time on an unverified channel (its subscribe tool runs in-turn with the same claims). Relaxing D4 for self-notification is a follow-up, not built. | Does not weaken a security rule in this cycle; the failure is loud at subscribe time, and distinguishable at event time (`email` declared but absent plus `channel_verified: false` means "withheld", not "no address"). |
| T9 | **`include_result` is opt-in, snapshotted at write time.** Only for rows whose capability has `hook_config.include_result = true` the outbox row stores `result_text` (text blocks joined with `\n`, at most 16,000 characters, `MODEL_RESULT_MAX_CHARS`, `task/mod.rs:51`) and `result_truncated`. The worker sends it only if the manifest STILL has `include_result` at delivery. `result_text` is set NULL when the row is delivered or given up. | `task.result_content` cannot be read reliably at delivery: the follow-up turn nulls it (`store/task.rs:1105`, `UPDATE ... result_content = NULL`) and `load_result_content` returns nothing once delivered (`:1004`), and both workers tick every 5 s, so the online case would lose the result. The 500-character `result_preview` (`PREVIEW_CHARS`, `:19`) is too short. Snapshot is bounded (16,000 characters x declaring capabilities with the flag) and short-lived. Rejected: holding the nulling until outbox delivery (couples two delivery paths). Result content can be sensitive: default off, operator choice at registration (audited as any manifest change), audit flag per delivery. |
| T10 | **Worker defers while the principal is not active.** Before minting, the worker calls `task::principal_is_active` (`store/task.rs:961`) and defers (backoff) while false, until the 24 h give-up. | `mint_workload_identity` checks activity only when claims are declared (`principal_claims.rs:197-206`), so a capability declaring nothing would otherwise be sent a disabled user's task. A user re-enabled within 24 h still gets the event. |
| T11 | **Erasure.** The principal-erase transaction (`store/principal_erase.rs:69-82`, which cancels running tasks and scrubs rows in place, deleting none) also deletes the principal's undelivered `task_event_outbox` rows. The worker gives up `principal_erased` if it meets one (`erased_at` set). | Tasks are scrubbed, not deleted, so an FK cascade would not fire. No event about an erased user. |
| T12 | **Delivery contract: at-least-once per capability, no ordering.** `event_id` is shared by all capability rows of one event; notifiers deduplicate on it. The lifecycle per-(principal, capability) ordering guard (`lifecycle_outbox.rs:72-75`) is NOT reused. | Lifecycle needs it so `enabled` never precedes the `disabled` it follows. Task events of different tasks are independent facts, and the guard would let one stuck row delay every later notification for the same user and capability. |
| T13 | **Retry policy reuses the lifecycle helpers, parameterised.** `backoff` (`lifecycle.rs:80`) and `delivery_outcome` (`:113`) are reused as is; `on_failure` (`:96`, hard-wired to `LIFECYCLE_MAX_AGE` = 7 d at `:69`) gains `on_failure_with(attempts, occurred_at, now, max_age)`; `on_failure` calls it with 7 d (lifecycle unchanged), task events pass `TASK_EVENT_MAX_AGE` = 24 h. Same tick (5 s), batch (8), lease (150 s). | A "done" mail days late is spam; lifecycle keeps 7 d. One implementation of the arithmetic, tested once. |
| T14 | **Missing channel gives up `channel_missing`.** The task's recorded `channel_instance` has no FK (0029 comment: orphans are deliberate); if the row no longer exists, no authorization is attempted against a non-existent ceiling. | Mirrors follow-up delivery's `channel_exists` check (`delivery.rs:214`, `:335`). |
| T15 | **The model can learn the task id already.** `create.rs:84` appends `task {id} started: {description}`; registry-tool Jobs return `background_text::job_started` (`task/mod.rs:76`, used at `background.rs:604,658`). The id is `task.id`, the same value as the payload `task_id`. Nothing to add. | A notifier's own subscribe tool takes `task_id` from the model. |
| T16 | **The task's own capability may receive its own event** if it declares the hook; no special case. Job tasks work: `complete_task` is also the Job path (`task/background.rs:191`, `source = "job"`). | Fewer rules. |

## 3. Data model

### 3.1 Migration `0058_task_event_outbox.sql`

0057 is `0057_quota_kind_attachment_fetch.sql` on `feat/attachment-handles` (confirmed by listing that branch's `crates/store/migrations`; v2 stops at
`0056_registration_policy.sql`), which merges first. This cycle takes 0058. If the order changes, renumber and update the migration-list assertion in `crates/store/tests/migrations.rs`.

```sql
CREATE TABLE task_event_outbox (
    id              BIGSERIAL   PRIMARY KEY,
    event_id        UUID        NOT NULL,                 -- shared by every capability row of one event
    task_id         UUID        NOT NULL REFERENCES task(id) ON DELETE CASCADE,
    principal       UUID        NOT NULL,                 -- denormalised so erase can delete without a join
    capability      TEXT        NOT NULL,
    status          TEXT        NOT NULL CHECK (status IN ('completed','failed','timed_out')),  -- AUDIT ONLY (T6)
    occurred_at     TIMESTAMPTZ NOT NULL,                 -- the task's ended_at
    result_text     TEXT        NULL,                     -- T9; nulled on delivered / gave_up
    result_truncated BOOLEAN    NULL,
    attempts        INTEGER     NOT NULL DEFAULT 0,
    next_attempt_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    leased_until    TIMESTAMPTZ NULL,
    delivered_at    TIMESTAMPTZ NULL,
    gave_up_at      TIMESTAMPTZ NULL,
    last_error      TEXT        NULL,
    UNIQUE (event_id, capability)
);
CREATE INDEX task_event_outbox_pending ON task_event_outbox (next_attempt_at)
    WHERE delivered_at IS NULL AND gave_up_at IS NULL;
CREATE INDEX task_event_outbox_principal ON task_event_outbox (principal)
    WHERE delivered_at IS NULL AND gave_up_at IS NULL;      -- the erase delete
```

Each row has its own `id`; `event_id` is shared across the capability rows of one event; `UNIQUE (event_id, capability)` (as `principal_lifecycle_outbox`, migration 0047). The migration also
widens nothing else: `authz_audit.verb` already allows `admin` (used by the lifecycle audit, `lifecycle.rs:151-154`).

### 3.2 Write sites (new `store/src/task_event_outbox.rs`)

`enqueue_in_tx(conn: &mut PgConnection, task_id) -> anyhow::Result<u64>` runs one statement on the caller's connection:

```sql
INSERT INTO task_event_outbox (event_id, task_id, principal, capability, status, occurred_at, result_text, result_truncated)
SELECT $2, t.id, t.principal, m.name, t.status, t.ended_at,
       CASE WHEN <include_result for m> THEN $3 END, CASE WHEN <include_result for m> THEN $4 END
FROM task t JOIN capability_manifest m ON m.hooks && $5::text[]   -- both spellings of OnTaskComplete
WHERE t.id = $1
```

`<include_result for m>` is `COALESCE((m.hook_config -> 'kubeclaw.on_task_complete' ->> 'include_result')::boolean, false) OR` the same for the slash key. `$2` is one fresh `Uuid::new_v4()`, `$3/$4` come from a new
store helper `result_text_of(content, 16_000)` (next to `preview_of`, `store/task.rs:165`), which takes the text blocks, joins with `\n` and stops after 16,001 characters, so a 16 MiB result is never fully joined.

| Site | Today | Change |
|---|---|---|
| `complete_task` past-deadline path | `store/task.rs:597-605` `UPDATE ... 'timed_out' ... WHERE deadline_at <= now()` inside the `tx` begun at `:576`; audit INSERT `:607-615`; `tx.commit()` at `:616`, early `return Ok(NotRunning)` at `:617` | when `timed_out == 1`, call `enqueue_in_tx(&mut *tx, row.id, None)` after the audit INSERT and BEFORE `:616` |
| `complete_task` normal path | `:620` `UPDATE ... CASE WHEN $2 THEN 'failed' ELSE 'completed' ... RETURNING` inside the same `tx`; `tx.commit()` at `:632` | `enqueue_in_tx(&mut *tx, row.id, Some(result))` after the `fetch_one` and BEFORE `:632`; result text computed from `content` (already NUL-scrubbed, `:560-568`) |
| sweeper `timeout_overdue` | `:807-827` one CTE `due` -> `upd` -> `aud` (audit INSERT arm, `:813-821`), no transaction | add an `ev AS (SELECT id, gen_random_uuid() AS event_id FROM upd)` arm and an `ins` arm `INSERT INTO task_event_outbox ... SELECT ev.event_id, upd.id, ... FROM upd JOIN ev USING (id) JOIN capability_manifest m ON m.hooks && $2::text[]`, with `result_text` NULL (a timeout has no result). Data-modifying CTEs all run; `SELECT id FROM upd` is unchanged |

Both `complete_task` paths are inside one transaction; the timed-out path returns early at `:617`, so the INSERT must precede the commit on BOTH paths or a timeout would silently lose its event. `complete_task` is the single
funnel for the gateway route `POST /v1/tasks/:id/complete` (`gateway/tasks.rs:328`) and registry-tool Jobs (`task/background.rs:191`), so one change covers capability and Job tasks.

These three are the only places a task becomes `completed`, `failed` or `timed_out` (grep of `SET status = '{failed,completed,timed_out}'` in `crates/store/src` and `crates/coordinator/src` finds exactly `task.rs:598`, `:620`, `:813`).
A write failure rolls back the whole transition (it is a real DB error); the capability retries its completion as it already does for any 500.

### 3.3 Other store functions

- `lease_due(pool, batch, lease_secs)`: as `lifecycle_outbox::lease_due` (`:59-85`) minus the `NOT EXISTS` ordering clause (T12); returns `(id, event_id, task_id, principal, capability, occurred_at, attempts, leased_until, result_text, result_truncated)`.
- `mark_delivered`, `mark_retry`, `mark_gave_up`: lease-conditional, as `lifecycle_outbox.rs:89-145`; `mark_delivered` and `mark_gave_up` also set `result_text = NULL, result_truncated = NULL`.
- `delete_undelivered_for_principal(conn, principal)`: called by `principal_erase` in its transaction (T11).
- `HookConfig.include_result: Option<bool>` (`store/hook_config.rs:40`, `deny_unknown_fields`), `include_result_for(config, kind)`; `budget_for` (`:191`) treats `OnTaskComplete` as a budgeted hook.

## 4. Interfaces

### 4.1 Hook names, manifest and validation

- `kubeclaw/on_task_complete`, `kubeclaw.on_task_complete`. Added to `HookKind` (`slash`, `dotted`, `ALL`), the manifest schema enums (`crates/proto/schemas/manifest-capability.schema.json:17,20,30`), `all_names()`, the reserved-prefix filter (already prefix-based, `is_reserved_hook_prefix`), and `docs/ADMIN-API.md`.
  Exhaustive matches on `HookKind` become compile errors until handled (the turn-hook runner treats it like the lifecycle kinds: never run from a turn).
- `hook_config` for this hook: `budget_secs` (integer 1..=30, default 10) and `include_result` (boolean). `hook_config_errors` (`admin/validation.rs:686`) changes: `budget_secs` is allowed on the five turn hooks AND `OnTaskComplete` (not on the lifecycle hooks); new rule `include_result` only on `OnTaskComplete`; every other member
  (`mime`, `include_text`, `on_error`, `include_content`, `include_metadata`) stays refused on it by the existing per-kind rules. Schema (`manifest-capability.schema.json:34-36`) gains `include_result`. Widening `include_result` from off/absent to on is a PUT that the registry audit already records as a manifest change (as `widened_include_text` does for `include_text`, `validation.rs:212`).
- The tool is not offered to the model: `admit_capability_tools` already hides every `kubeclaw/` and `kubeclaw.` name (`lifecycle.rs` test `lifecycle_hooks_are_never_offered_to_the_model`, extended to the new name).

### 4.2 Payload (the `tools/call` `arguments`)

Schema `crates/proto/schemas/hook-on-task-complete-args.schema.json` (`additionalProperties: true` for forward compatibility, required keys listed):

| Field | Type | Notes |
|---|---|---|
| `event` | string | always `"task_completed"` (the name covers all three statuses) |
| `event_id` | string (UUID) | shared by every capability row of the event; deduplicate on it |
| `occurred_at` | string (RFC 3339 UTC, microseconds) | the task's `ended_at` |
| `task_id` | string (UUID) | `task.id`; the id the model saw in `task <id> started` |
| `principal` | string (UUID) | the task's owner; the notifier MUST check it equals the principal recorded at subscribe time |
| `status` | string | `completed` \| `failed` \| `timed_out`, read from the live row (T6) |
| `origin_capability` | string | `task.capability`: the capability name, or the TOOL name when the task is a Job |
| `origin_tool` | string or null | the raw capability tool that started it; null for Jobs and older rows (`TaskRow.origin_tool`) |
| `channel_instance` | string | where the request came from (not `conversation_ref`, which is adapter-native and sensitive; deliberately not sent) |
| `created_at` | string (RFC 3339) | task start |
| `ended_at` | string (RFC 3339) | same instant as `occurred_at` |
| `progress_note` | string or null | the capability's last note (untrusted text, <= 200 characters, `TaskRow.progress_note`) |
| `description` | string | the task description the model gave (untrusted text) |
| `result` | string | ONLY when `include_result` applies (T9): text of the result, at most 16,000 characters. Absent otherwise (never null) |
| `result_truncated` | boolean | present iff `result` is; true when the text was cut at 16,000 characters |

`progress_note`, `description` and `result` are untrusted text from a model or a capability; the guide says to treat them as data. `description` is a model-chosen string: a notifier must not trust it for routing.

### 4.3 Identity token (T7)

**Decision: `sub` = the task's principal UUID; `channel_instance` = the task's channel; `conversation_ref` = `""` (empty); `purpose = "task_event"`; `aud` = the capability name; TTL 60 s (`LIFECYCLE_TOKEN_TTL`, `lifecycle.rs:67`); the capability's declared `identity_claims` apply (email only when the channel is verified); NO `x-kubeclaw-delegation`, no `x-kubeclaw-user-credentials`, no `_meta`.**

Empty `conversation_ref` (the alternative was the task's own `conversation_ref` inside the token):
- `mint_workload_identity` takes `conversation_ref: &str` (`principal_claims.rs:157`) and rejects only an empty CHANNEL (`:183-187`); it passes the ref straight to `mint_identity_with` (`:213-222`). `mint_identity_wire` (`broker/src/token.rs:1035-1060`) stores it verbatim, no non-empty check. (The service-mode path already passes `""`, `principal_claims.rs:182`, `gateway/mcp.rs:311`.)
- Capability-side verification accepts it: `verify_identity` (`broker/src/token.rs:590-646`) checks kid, signature, expiry, `aud` and `typ` only, and copies `conversation_ref` out unvalidated. The reference capability uses the ref only as a map key (`reference/capability-echo/src/main.rs:709,713,1088`).
- There is no conversation to name: the task row's `conversation_ref` is the adapter-native reference and is deliberately dropped from the payload (T6); putting it in the token would hand it to the notifier by the back door (the token is visible to the notifier, which can decode it). Empty leaks nothing and cannot be mistaken for a live turn.

Distinct purpose, not reuse of `lifecycle`, not no purpose:
- Without a purpose the token is, to the capability, indistinguishable from an in-turn identity for the user (`sub` = principal, real `channel_instance`, email claim). The existing fence (`capability-echo` `lifecycle_fence`, `main.rs:74-86`, mirrored by C15/C16, `conformance/capability/src/checks.rs:570-580`) refuses only `probe` and `lifecycle`; for any other purpose it answers `None` (accepted) on every tool (its test iterates `Some("other")`, `main.rs:2428`). A distinct purpose is therefore NOT enough for a capability that built exactly that fence: it would accept a `task_event` token on every normal tool.
- So the fence is generalised, as a docs and conformance change: **a token with ANY `purpose` may call only the hook it is for** (`probe`: no tool call; `lifecycle`: the three lifecycle hooks; `task_event`: `on_task_complete`), and `on_task_complete` itself requires `purpose = "task_event"`. This is the decision: a distinct purpose plus a generalised fence, so a notifier (or anyone who captured the 60 s token) cannot replay it as an in-turn token against the capability's normal tools.
- Replay beyond the capability is already closed: the token is audience-pinned to that capability (`verify_identity` `aud`), and it is an `identity` token, not a gateway delegation.
- Constant `TASK_EVENT_PURPOSE = "task_event"` in `broker/src/token.rs` next to `LIFECYCLE_PURPOSE` (`:36`). `mint_workload_identity` gains `purpose: Option<&str>` on `WorkloadIdentityRequest` (`principal_claims.rs:151`), passed to a new `KeyRing::mint_identity_with_purpose` (the existing `mint_identity_wire` already takes `purpose`, `:1035`); the five existing request sites (`turn/hooks.rs:1336`, `turn/mod.rs:1417`, `turn/mod.rs:1478`, `gateway/mcp.rs:311`, tests `tests/principal_claims.rs:30,647`) pass `None`. `IdentityClaims.purpose` (`token.rs:359`) already carries it to the capability.
- **Conformance / SDK consequence.** The only SDK is `kubeclaw_broker::verify_identity` plus the conformance kit; both accept any purpose. New check **C18** (`--tool` given): a `purpose = "task_event"` token must be refused on `tools/call` of that tool, with the C15/C16 shape (`fence()`, `checks.rs:520-568`; `c15`/`c16` at `:570-580`, init refusal tolerated as for lifecycle). New `keys::task_event_token`. A capability that passed the earlier suite and only fenced `probe`/`lifecycle` now FAILS C18; the CHANGELOG says so (precedent: C10/C15/C16, CHANGELOG line 78). C17 with `--hook kubeclaw.on_task_complete` uses a `task_event` token and the full sample payload.

### 4.4 Worker (new `crates/coordinator/src/task/events.rs`)

`spawn_task_event_worker(deps, every)` started beside the lifecycle worker (`bin/kubeclaw-coordinator.rs:975-983`), same loop shape as `spawn_lifecycle_worker` (first pass at once, panic caught and logged, `MissedTickBehavior::Delay`, `lifecycle.rs:336-356`).
`TaskEventDeps { pool, client: Arc<dyn CapabilityClient>, keyring, policy: Arc<dyn PolicyEngine>, identity_token_max_bytes }`. `PassReport` and `Outcome` (`lifecycle.rs:133-149`) become `pub(crate)` and are reused.
Constants: `TASK_EVENT_TICK` = 5 s, batch 8, lease 150 s (> initialize + initialized + call at 30 s each; the per-call budget below is <= 30 s), `DELIVERY_CONCURRENCY` 8, `TASK_EVENT_MAX_AGE` = 24 h.

`deliver_one(row)`, checks in this order (first match wins). "Defer" = `mark_retry` with the `backoff(attempts)` time and `last_error` = the token; "give up" = terminal, with an audit row.

| # | Check | Outcome |
|---|---|---|
| 1 | `get_task(task_id)` (`store/task.rs:472`) is `None` | give up `task_missing` (cannot happen under the FK; defensive) |
| 2 | task not in `completed`/`failed`/`timed_out` | give up `task_not_terminal` (defensive) |
| 3 | `principal_is_active` false and `erased_at` set (or user row missing) | give up `principal_erased` |
| 4 | `principal_is_active` false (T10) | defer `principal_not_active` |
| 5 | `channel_instance` row missing (T14) | give up `channel_missing` |
| 6 | `load_capability_manifest` errors | `Outcome::Error`; the lease expires and it is retried (a DB blip gives nothing up, as `lifecycle.rs:222-226`) |
| 7 | manifest absent | give up `capability_unregistered` |
| 8 | `declared_spelling(hooks, OnTaskComplete)` is `None` | give up `hook_not_declared` (spelling resolved NOW, as `lifecycle.rs:231-236`) |
| 9 | `authorize_capability_for(task.principal, task.channel_instance, capability)` is deny | give up `not_authorized`; audit outcome `skipped:not_authorized`. The policy engine also writes its own deny row. An authorize error: `Outcome::Error` (retry on lease expiry) |
| 10 | `mint_workload_identity(Channel(task.channel_instance), conversation_ref "", purpose "task_event", decl = manifest.identity_claims)`: `PrincipalUnavailable` | defer `principal_unavailable` |
| 11 | mint `Internal` (channel lookup, attributes, signing) | defer `identity_unavailable` |
| 12 | mint `TooLarge` | defer `identity_too_large` (retries until `max_age`; the last error is shown in the give-up audit row) |
| 13 | `call_tool(endpoint, token, hook_name, payload, None, &CallContext::default())` under `tokio::time::timeout(budget_secs)`; timeout | failure `timeout` |
| 14 | call result: `delivery_outcome` (`lifecycle.rs:113`): `Ok` | delivered |
| 15 | call result: `isError: true` -> `tool_error`; transport/HTTP/JSON-RPC error -> the `classify` code (`capability/mod.rs:102`) | failure |

A failure (13, 15) and a defer (4, 10-12) both go through `on_failure_with(attempts, occurred_at, now, TASK_EVENT_MAX_AGE)`: `Retry { attempts + 1, now + backoff(attempts) }` (5 s, 10 s, 20 s, ... capped at 1 h) or, once `now - occurred_at > 24 h`, **give up `max_age`**. As in lifecycle, the age test runs only after an attempt, so a row that was queued gets at least one. Success is any result without `isError: true` and without a JSON-RPC error.
`budget_secs` = `budget_for(hook_config, OnTaskComplete)` (default 10, clamp 1..=30). The payload `result`/`result_truncated` is attached only when the row has `result_text` AND the manifest still has `include_result` (T9).
The call never has a delegation, `_meta` or user-credential header (like lifecycle, `lifecycle.rs:243-250`), and never affects the task row or chat delivery.

Give-up reasons, complete list: `task_missing`, `task_not_terminal`, `principal_erased`, `channel_missing`, `capability_unregistered`, `hook_not_declared`, `not_authorized`, `max_age`.
Retry/defer tokens in `last_error`: `principal_not_active`, `principal_unavailable`, `identity_unavailable`, `identity_too_large`, `timeout`, `tool_error`, and the `classify` codes. All match `^[a-z0-9_]+$`; never a capability body or a claim value.

Multiple replicas: `FOR UPDATE SKIP LOCKED` in `lease_due`; a lost lease drops the outcome (`Outcome::Dropped`).

### 4.5 Audit

One `authz_audit` row per terminal mark, written in the same transaction as the mark (the lifecycle `finish` shape, `lifecycle.rs:155-189`): `principal` = task principal, `verb` = `admin`, `resource` = `capability:<name>`, `verdict` = `allow`, `via` = `task_event`,
`reason` = `task_event:<status> task=<task_id> event_id=<uuid> outcome=<delivered|gave_up:<reason>|skipped:not_authorized> attempts=<n> result_included=<true|false> [last_error=<token>]`.
`result_included` is true iff a `result` was actually sent. Retries write no row (as lifecycle). The RBAC `authorize` call of check 9 writes its own allow/deny row on every attempt (so a retrying row repeats an `allow` line; accepted, a grant may be revoked between attempts).

### 4.6 RBAC and admin

- Delivery requires the task principal to hold `capability:<name>` under the task channel's ceiling (T5). The per-tool grant `capability:<name>/<tool>` does not satisfy it (same rule as guard and lifecycle hooks, guide 5j).
- No new admin route. Operators see the rows in `authz_audit` (via `task_event`). `kubeclaw-admin task get` is unchanged.
- No new quota kind: the call is coordinator-originated, not a user operation.

## 5. Docs to change

- **`docs/capability-author-guide.md`**: new section `## 5o. Task completion hook (out-of-band notification)` (after 5n-2) and cross-links from 5g (Background tasks), 5b's claim table (`purpose` row, line ~464: add `"task_event"`; `sub` row), 5l's C-table (C18; `--hook` list at ~1491/1494), 5m's fence paragraph (generalise to "any purposed token only on its hook"), 5j.
  Content: the hook names and when it fires (three statuses, never cancel; "no event" means "not finished"); the payload table; the token (4.3) with the fence sketch updated; the delivery contract (at-least-once per capability, deduplicate on `event_id`, no ordering, 24 h give-up, `max_age` audit); `hook_config` `budget_secs`/`include_result`; RBAC (the user needs the `capability:<name>` grant, else `skipped:not_authorized`); not retroactive; **worked "email when done" notifier outline** (external content, not shipped): [Amended 2026-12-29: a cancel is now sent too, with `end_reason` and `actor`; see `docs/specs/2026-12-29-v2-task-cancel-events.md`.]
  1. Manifest: `hooks: ["kubeclaw.on_task_complete"]`, `identity_claims: {"email": true}`, a normal tool `notify_when_done {task_id}` (the model gets `task_id` from `task <id> started`), optional `hook_config: {"kubeclaw.on_task_complete": {"include_result": false}}`. The operator grants users `capability:<name>`.
  2. `notify_when_done` runs in-turn. From the VERIFIED in-turn identity it reads `principal`, `channel_verified`, `email`. **Subscribe-time refusal:** if `channel_verified` is not `true`, or `email` is absent, return an `isError` result ("I can't email you from this channel / I have no verified address for you") and store nothing. This is the required way to avoid a silent failure: the same D4 rule would later withhold the email from the hook token (T8).
  3. It stores `(task_id, principal)`. It does NOT store the address (it re-reads it from the hook token, which is current).
  4. On `on_task_complete`: verify the token (5b), require `purpose == "task_event"`, refuse the hook for any other purpose. Look up the subscription by `task_id`. **Principal-equality check:** require `event.principal == subscription.principal` and also `claims.principal == event.principal`; otherwise drop silently. This stops a model subscribing user A to user B's task id.
  5. Deduplicate on `event_id` (store it with the send), then send the mail using the `email` claim from the hook token. If `email` is absent and `channel_verified == false`, the address was withheld (the channel became unverified after subscribe): log, return success, do not retry. If the mail provider fails, return `isError: true` and KubeClaw retries for 24 h.
  6. Return a result with no `isError`.
- **`docs/capability-server-guide.md`**: hooks table and the fence note; add the new schema to the schema list.
- **`docs/INSTALL.md`**: a subsection `### Task completion notifications` under "Operating background tasks (G5b)" (`## ` heading at line 2407): migration 0058, how to find events in `authz_audit` (`via = 'task_event'`), the retry and 24 h give-up, `not_authorized` skips, `include_result` and its sensitivity, the pending-row query, and that a user must hold `capability:<name>`. Also state that deleting a notifier capability gives its rows up `capability_unregistered`.
- **`docs/ADMIN-API.md`**: the `hooks[]` enum and `hook_config.include_result`.
- **`CHANGELOG.md`**: under `[0.1.0]` (no tag exists yet): the hook, the outbox migration 0058, `include_result`, `budget_secs` on the new hook, and the **breaking-for-conformance note**: C18; capabilities fencing only `probe`/`lifecycle` now fail it.
- **`docs/PROJECT-STATE.md`**: a row for the task completion hook with the spec path and the follow-ups of section 7.
- **Conformance CLI** (`conformance/capability/src/main.rs:35-66`): `--hook` accepts `kubeclaw.on_task_complete` / `kubeclaw/on_task_complete` (`parse_hook` and the usage text, plus a new `is_task_complete_hook` and sample in `hook_sample.rs`); the `tests/cli.rs` accept/reject lists are updated.
- **Docs gate** `e2e/tests/docs_task_complete_hook.rs` (string presence in the shipped docs, the `docs_principal_lifecycle.rs` pattern): names both spellings, every payload key, `task_event`, `event_id`, `include_result`, `budget_secs`, `max_age`, the subscribe-time refusal and principal-equality sentences, C18.

## 6. Testing

CLAUDE.md requires three levels. Unit: no DB. Integration: real Postgres via the pg fixture (`crates/store/tests`, `crates/coordinator/tests`) with a fake `CapabilityClient`. E2E: `e2e/` cluster tests (every test calls `ensure_control_plane()`; Rust gate tiers via `e2e/gate.sh`).

### 6.1 Unit

- `hook_names`: nine kinds, 18 names; `canonical` maps both spellings of `on_task_complete`; `declared_spelling` prefers dotted; `doubly_declared` flags both.
- `hook_config`: `include_result` parses, rejects non-boolean leniently on read; `budget_for(OnTaskComplete)` default 10, clamps 0 and 31; `hook_config_errors`: `budget_secs` allowed on `on_task_complete`, still refused on `on_principal_*`; `include_result` refused on every other hook; `mime`/`include_text`/`on_error`/`include_content`/`include_metadata` refused on it; schema accepts `include_result`.
- `on_failure_with`: 7 d for lifecycle (the existing `on_failure` tests pass unchanged), 24 h for task events: attempt at 23 h 59 retries, at 24 h 1 gives up `max_age`; first attempt of an already-old row still happens; `backoff` sequence unchanged.
- Payload builder: every field and type of 4.2; `result`/`result_truncated` absent unless included; `origin_tool` null for a Job; no `conversation_ref` key; status from the row, not the outbox.
- `result_text_of`: text blocks joined with `\n`, images skipped, exactly 16,000 characters not bytes (multi-byte), `truncated` true at 16,001, a 16 MiB result stops early.
- `authorize_capability_for`: asks `capability:<c>` with the given channel (the Recording engine, `turn/tools.rs:977`); the `&TurnContext` wrappers behave as before (existing tests unchanged).
- Token: `mint_identity_with_purpose` yields `purpose = "task_event"`, `conversation_ref = ""`, verifies with `verify_identity`; ordinary tokens still carry no `purpose` member (`token.rs:3166`); `TASK_EVENT_PURPOSE` differs from the other two.
- Worker decision table, one test per row of 4.4 with fakes (all give-up reasons, every defer mapping, `identity_too_large` retries then `max_age`).
- `lifecycle_hooks_are_never_offered_to_the_model` extended with the new name; `LifecycleEvent` tests untouched (not a `LifecycleEvent`).
- Conformance: C18 passes a fenced stub and fails an unfenced one (`conformance/capability/tests/nonconforming_stub.rs`); `--hook kubeclaw.on_task_complete` parses; others still rejected.

### 6.2 Integration

Store (`crates/store/tests/task_event_outbox.rs`):
- **Each write site**: (a) `complete_task` normal, `is_error = false` -> one row per declaring capability, status `completed`; `is_error = true` -> `failed`. (b) `complete_task` past the deadline (row with `deadline_at` in the past) -> row with status `timed_out`, written although the function returns `NotRunning`. (c) `timeout_overdue` sweeper -> rows, one shared `event_id` per task, `result_text` NULL. (d) A Job-source task (`source = "job"`) via `complete_task`. (e) Transaction atomicity: force the outbox INSERT to fail (revoked column / constraint) and assert the task stays `running` (rolled back).
- **Cancel writes none**: user cancel, operator cancel, `cancel_removed_capabilities`, principal-disabled cancel, erase cancel, conversation-delete trigger (0029:88). [Amended 2026-12-29: a cancel is now sent too, with `end_reason` and `actor`; see `docs/specs/2026-12-29-v2-task-cancel-events.md`.]
- Fan-out: two capabilities declaring (one per spelling) get two rows sharing `event_id`; a non-declaring one gets none; `UNIQUE (event_id, capability)`; a capability registered after the event gets nothing.
- `include_result`: only the flagged capability's row has `result_text`; 20,000-character result -> 16,000 characters, `result_truncated = true`; `mark_delivered`/`mark_gave_up` null the text.
- `lease_due`: leased rows are skipped until expiry; no ordering guard (a stuck earlier row does not hold a later row of the same principal and capability); `SKIP LOCKED` under two concurrent leasers; lease-conditional `mark_*` return false after expiry.
- Erase: `principal_erase` deletes the principal's undelivered rows and leaves delivered rows; a second principal's rows survive.

Coordinator (`crates/coordinator/tests/task_events.rs`):
- Worker delivers, audit row has the 4.5 shape and `result_included=false`; token verifies with `verify_identity`, `purpose == task_event`, `conversation_ref == ""`, `sub` = task principal, declared claims present; call has no delegation/`_meta`.
- **RBAC skip**: principal without `capability:<name>` -> no call, gave up `not_authorized`, audit `skipped:not_authorized`; granted under a channel ceiling that denies -> skipped.
- **Disabled defer**: principal `disabled` -> no mint, no call, row retried with backoff, `last_error = principal_not_active`; re-enable within the window -> delivered on the next due pass. A capability declaring NO `identity_claims` is still deferred (the case the mint alone would miss).
- **Erased delete / give-up**: erase deletes the row; a row planted for an `erased_at` user gives up `principal_erased`.
- **Missing channel**: delete the channel row -> `channel_missing`, no authorize call recorded.
- Manifest removed -> `capability_unregistered`; hook undeclared -> `hook_not_declared`; spelling switch between enqueue and delivery uses the current spelling.
- Failures: `isError`, 500, timeout under a 1 s `budget_secs` all retry; after the row's `occurred_at` is moved back 25 h, the next failure gives up `max_age`; lifecycle rows given 25 h are still retried (7 d unchanged).
- **include_result truncation + audit flag**: 20,000-character result delivered with `result` of 16,000 characters and `result_truncated: true`, audit `result_included=true`; the follow-up turn having already nulled `task.result_content` does not matter (assert the result still arrives); manifest flag turned off after enqueue -> no `result`, audit `result_included=false`.
- **Unverified channel**: channel `unverified`, capability declares `email` -> event delivered, token has `channel_verified = false`, no `email`; verified channel -> `email` present.
- Identity too large: tiny `max_bytes` -> retry `identity_too_large`.
- A failing notifier does not change `task.status` or `delivery_status`, and the follow-up delivery still happens.

### 6.3 End to end

Reference `capability-echo` declares `kubeclaw.on_task_complete` (with `identity_claims: {email: true}`, `include_result` on in one variant), records `{event_id, task_id, principal, status, ...}` plus `purpose`, `channel_verified`, `email` seen, and exposes `task_complete_events`; its fence is generalised (4.3). New `e2e/tests/task_complete_hook.rs`:
- Background Job (`tool-slow`) completes -> echo receives one event: status `completed`, `task_id` equals the id in the model-visible `task <id> started`, `principal` is the e2e user, `origin_capability` = tool name, `purpose = task_event`.
- Capability task (`uses.tasks`) reports `isError` completion -> `failed`; a task left past its deadline -> `timed_out` via the sweeper.
- Cancelled task -> no event after waiting more than one worker tick plus the retry window. [Amended 2026-12-29: a cancel is now sent too, with `end_reason` and `actor`; see `docs/specs/2026-12-29-v2-task-cancel-events.md`.]
- A second capability declaring the hook but with no grant for the user receives nothing; audit shows `skipped:not_authorized`.
- Unverified-channel task (e2e unverified channel instance) -> event arrives, `email` absent, `channel_verified = false`.
- `include_result` variant -> `result` present and truncated at 16,000 characters with the flag; default variant -> no `result`.
- Event arrives with no adapter session attached (the user offline) while the follow-up stays `pending`: the property that motivates the design.
- Principal disabled between completion and delivery, re-enabled -> event delivered once after re-enable.
- Echo killed (unready) at completion, restarted -> event delivered by retry, same `event_id` (dedupe assertion).
- Docs gate `docs_task_complete_hook.rs` (cluster-free). Conformance: C17 against echo with `--hook kubeclaw.on_task_complete`, C18 against echo; the nonconforming stub fails C18.
- Existing e2e needing change: any test asserting the `hooks` enum list or the migration count; `docs_principal_lifecycle.rs` needles for the 5m fence wording (the fence paragraph is reworded, keep the old phrases it asserts or update the gate in the same commit).
- Cluster hygiene as in the project notes: `ensure_control_plane()`, the e2e user fixture rule, and register the notifier through the admin API (not SQL seeding into a running pod).

## 7. Risks and follow-ups

- **Generalised purpose fence is a conformance break (C18).** Capabilities that fenced only `probe`/`lifecycle` fail the new check; accepted (same precedent as C10/C15/C16) and in the CHANGELOG. Without it, T7's distinct purpose would be decorative for any capability that copied the 5m fence.
- **D13: other chat channels.** "Tell me on my other channel" needs principal-to-conversation routing; not built. A notifier for chat would also need a delivery API the gateway lacks. Follow-up.
- **Relaxing D4 for self-notification.** A user mailing themselves from an unverified chat channel is refused at subscribe time (T8). A future rule could allow disclosing the user's own address to the capability they just subscribed with, but that changes a security rule and needs its own spec.
- **Cancel is not notified (T2).** A notifier cannot distinguish "cancelled" from "still running"; documented. Follow-up if a use case appears (a `cancelled` status would be a new enum value and a new write site in six cancel paths). [Amended 2026-12-29: a cancel is now sent too, with `end_reason` and `actor`; see `docs/specs/2026-12-29-v2-task-cancel-events.md`.]
- **Spam and volume.** Every task end fans out to every declaring capability the user is granted; 24 h give-up bounds stale mail; delivered rows are kept for audit with the result text nulled (no pruning job yet; the row is small). Retention is a follow-up shared with the lifecycle outbox.
- **Authorize rows on retry** repeat an `allow` line per attempt (4.5); acceptable.
- **`description`, `progress_note`, `result` are untrusted** (set by a model or a capability): a notifier mailing them is a phishing/injection surface; the guide says so and `include_result` defaults off.
- **Snapshot recipients.** A capability registered between task start and end receives the event (snapshot is at END, T3); one registered after does not. Documented.
- **Token visibility.** The notifier sees the principal UUID, channel instance and declared claims in the token and payload; it already sees them for in-turn calls. The conversation reference is not exposed.
- **CTE write for the sweeper** adds a join per overdue task against `capability_manifest` (small table, GIN-free `hooks &&` scan); if the manifest table grows large, add a GIN index on `hooks` in a later migration. The sweeper batch size bounds it.

## Addendum (2026-10-30): result notices

The result's `_meta["kubeclaw/notice"]` is now honoured (`docs/specs/2026-10-30-v2-hook-notices.md`): a string notice on an ok or an `isError` result is queued for the task's conversation and delivered to the user; the delivery outcome is judged exactly as before. The "ignored" of the result in this spec is superseded for that one key.
