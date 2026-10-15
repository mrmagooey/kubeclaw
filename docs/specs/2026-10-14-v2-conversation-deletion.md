# KubeClaw v2 — conversation deletion for channel adapters (forgejo #50)

STATUS: APPROVED — decided via auto-develop (decision log D1–D14, revision r2); coherence review round 1 rejected
(column/CHECK facts, the ref-as-PII contradiction, blob-race text, the turn-exclusion loop, a missing admin-gap
statement), round 2 approved with plan-level notes (all folded in below), 2026-10-14.
Base: `v2` @ `a565685a`. Branch `feat/conversation-deletion`.

Binding authority: `docs/channel-adapter-guide.md` §15 (the `History` rpc and its auth), `docs/specs/2026-09-27-v2-attachments.md`
(A7 blob GC, R5), `docs/specs/2026-10-06-v2-background-tasks.md` (R6 conversation-delete trigger, risk 185 rows are permanent),
`docs/specs/2026-10-05-v2-schedule-lifecycle.md` (soft cancel), `docs/specs/2026-10-13-v2-forgejo-issue-triage.md` (#9).

## 1. Goal

Issue #50 (follow-up to #9, which added the read side): *"adapters [should] be able to remove a conversation they own: for
example when a user asks to delete their chat history, or when a platform-side conversation or room is deleted and the adapter
wants the coordinator's copy gone as well."* Today the guide says deletion is unsupported and nothing deletes a `conversation`
row.

This spec adds one unary rpc, `ChannelService.DeleteConversation`, authenticated exactly like `History`, that **erases** a
conversation of the calling instance: the transcript, its attachment references and the bytes nobody else references, the
conversation-derived text on background tasks and schedules, and every surviving copy of the platform's `conversation_ref`.
It is an erasure operation, not CRUD: the design decides what happens to every row that mentions the conversation (§5), to
in-flight and queued turns (§3.4), and to the audit trail (§3.6).

### 1.1 Decisions (binding)

| # | Decision |
|---|---|
| D1 | Adapter-initiated only: a channel rpc scoped to the caller's own instance. The admin route is deferred (§2). |
| D2 | Hard delete of the `conversation` row and everything that cascades from it. No tombstone, no soft-delete flag. A later inbound on the same ref creates a fresh conversation (new uuid). |
| D3 | Blobs: delete, in the same transaction and after the conversation row, the blobs of this instance that no remaining `message_attachment` references. No refcount column, no schema change for it. |
| D4 | Tasks pointing at the conversation keep their row shell (status, timings, quota and uniqueness accounting) and lose their content columns (§5). |
| D5 | Schedules pointing at the ref are cancelled (soft cancel pair) and their prompt text cleared, under the channel-instance advisory lock. |
| D6 | Other plain refs (`service.origin_conversation`, `link_code.pending_conversation_ref`) are set NULL. |
| D7 | In-flight and queued turns of the conversation are cancelled; the erase runs while the erasing request holds the conversation's turn slot. Not obtainable within 10 s: `ABORTED`. |
| D8 | Shape: `rpc DeleteConversation(DeleteConversationRequest{conversation_ref}) returns (DeleteConversationResponse{})`. Additive; no `Features` flag (an older coordinator answers `UNIMPLEMENTED`). |
| D9 | A missing conversation and another instance's conversation are both `NOT_FOUND "no such conversation"` (parity with `History`; no existence oracle). |
| D10 | One `authz_audit` row records the fact of the deletion, with counts, the conversation uuid and the instance id; never the ref and never content. |
| D11 | The conformance harness stubs the rpc (`UNIMPLEMENTED`) and adds no check: deletion is optional and adapter-initiated. |
| D12 | The `channel-http` reference adapter gains a minimal `POST /delete` vehicle route so the e2e suite can reach the rpc through its outermost interface. |
| D13 | The platform ref is treated as potential PII: it is removed from every row that survives the erase (§5). |

### 1.2 Non-goals

- **Operator-initiated erasure (the admin route).** No admin conversation listing/discovery exists, no `admin:conversations`
  grant exists, and an erase route without a way to find the conversation is scope creep. The erase core is a store function
  (`kubeclaw_store::conversation::erase`), so a route is additive later. This is stated as a gap, not hidden: guide §15 and
  PROJECT-STATE say "operator-initiated erasure is not provided; it needs an admin conversation listing first".
- Deleting a single message (the rpc deletes whole conversations; `Redact` stays best-effort and live-only).
- Deleting by user ("erase everything about Alice"): a user may span instances and conversations; out of scope.
- Tombstones, undo, retention policies, TTL-based deletion.
- A conformance check, a `Features` flag, an adapter-facing "conversation deleted" event.
- Purging coordinator memory that cannot be attributed to a conversation (§6, R4).
- Erasing the content of model-visible `message` rows already sent to the LLM provider (upstream retention is the provider's).

## 2. Concepts

- **Conversation key.** `(channel_instance_id, conversation_ref)`, unique (`conversation`, migration 0005). The id is a uuid.
- **Erase.** `kubeclaw_store::conversation::erase(pool, instance, ref) -> anyhow::Result<Option<EraseCounts>>`: one transaction,
  `None` when the conversation does not exist for the instance.
- **Turn slot.** `TurnControl`'s `SlotKey{channel_instance, conversation_ref}` admits one running turn and a FIFO queue of
  messages per key. Holding the running slot (a `SlotGuard` from `try_start`) is the existing "conversation lock" idiom (schedule
  fire, task delivery).
- **Erased ref.** `erased:<conversation uuid>`: the placeholder that overwrites the NOT NULL `conversation_ref` column of surviving
  task and schedule rows. It cannot collide with a live ref being delivered to, because every row it is written to is cancelled or
  terminal and task delivery ends rows whose `conversation_id IS NULL` as `undeliverable "conversation_gone"` before it reads the ref.

## 3. Design

### 3.1 Wire (`crates/proto/proto/kubeclaw/channel/v1/channel.proto`, additive)

```proto
service ChannelService {
  rpc Session(...); rpc History(...);          // unchanged
  // Erases one of this instance's conversations ... (comment states auth, NOT_FOUND parity, ABORTED, idempotency)
  rpc DeleteConversation(DeleteConversationRequest) returns (DeleteConversationResponse);
}
message DeleteConversationRequest { string conversation_ref = 1; }   // new, additive
message DeleteConversationResponse {}                                // new, additive; empty so counts can be added later
```

Metadata is identical to `History`: `x-kubeclaw-channel-credential` and `x-kubeclaw-channel-instance`. No existing field or
number changes. Every hand-written `impl ChannelService` (tonic trait) must gain the method: `conformance/channel/src/lib.rs`
(`FakeCoordinator`), `reference/channel-matrix/tests/conformance.rs` (2), `reference/channel-irc/tests/end_to_end.rs` (3),
`reference/channel-irc/tests/reconnect_and_backoff.rs` (1). Servers built on `ChannelServiceImpl` need no change.

### 3.2 Coordinator handler (`crates/coordinator/src/channel/delete.rs`, new)

Mirrors `history.rs` (`#![allow(clippy::result_large_err)]`), and reuses its `INSTANCE_HEADER`/instance extraction (made
`pub(super)` or moved to a shared helper by the plan). Flow:

1. `auth::require_credential` → `instance_id` → `auth::verify_channel_credential` (identical warn/error logging and statuses as `History`).
2. Empty `conversation_ref` → `INVALID_ARGUMENT`.
3. **Acquire the slot** (`acquire_slot`, §3.4). Timeout → `ABORTED`.
4. Holding the guard: `store::conversation::erase(pool, &instance, &ref)`. `Ok(None)` → `NOT_FOUND`. `Err` → log, `INTERNAL`.
5. Drop the guard after the commit; log one `info!` line (instance, conversation uuid, counts; no ref).
6. `Ok(Response(DeleteConversationResponse {}))`.

`ChannelServiceImpl::delete_conversation` passes `&self.deps` (needs `deps.pool`, `deps.turn_control`) and a
`busy_wait: Duration` field (default 10 s, `with_delete_busy_wait` for tests).

**Why the slot is acquired before the existence check.** A request for another instance's or a missing conversation takes the
same code path up to the store call, so the slot work leaks nothing (the key is namespaced by the *caller's* instance; a slot for a
key nobody uses is created and released immediately).

### 3.3 Store erase transaction (`crates/store/src/conversation.rs`)

```rust
pub struct EraseCounts {
    pub conversation_id: uuid::Uuid,
    pub messages: u64, pub attachments: u64, pub blobs: u64,
    pub tasks_scrubbed: u64, pub schedules_cancelled: u64,
}
pub async fn erase(pool: &PgPool, instance: &str, conversation_ref: &str) -> anyhow::Result<Option<EraseCounts>>
```

Statement order inside ONE transaction (order is load-bearing, each step says why):

1. `SELECT pg_advisory_xact_lock(hashtextextended('channel_instance:<id>', 0))` — the `create_schedule` idiom
   (`store/src/schedule.rs`), shared by instance put/delete/rotate. It serialises against a concurrent `create_schedule` so no live
   schedule can appear mid-erase. The transaction is kept short for the same reason.
2. `SELECT id FROM conversation WHERE channel_instance_id=$1 AND conversation_ref=$2 FOR UPDATE` (the `insert_summary_if_newer`
   idiom: serialises against a summary insert). No row → rollback, `Ok(None)`.
3. Collect: message count; `message_attachment` rows and the distinct `(instance, sha256)` pairs they reference.
4. **Scrub tasks, BEFORE the delete.** `UPDATE task SET description='[erased]', result_preview=CASE WHEN result_preview IS NULL
   THEN NULL ELSE '[erased]' END, result_content=NULL, conversation_ref='erased:'||$id WHERE (channel_instance_id=$1 AND
   conversation_ref=$2) OR conversation_id=$id`. It must NOT touch `status`, `ended_at`, `cancelled_by` (CHECKs
   `task_ended_shape`, `task_cancel_shape`, `task_delivery_shape`), must keep `result_preview` non-NULL exactly when it already is
   (`task_result_shape`: `(status IN ('completed','failed')) = (result_preview IS NOT NULL)`), and it leaves `conversation_id`
   untouched so the BEFORE DELETE trigger in step 7 still matches `conversation_id = OLD.id AND status = 'running'`.
5. **Cancel schedules.** `UPDATE schedule SET payload='', conversation_ref='erased:'||$id, cancelled_at=COALESCE(cancelled_at,
   now()), cancelled_by=COALESCE(cancelled_by,'system:conversation_deleted') WHERE channel_instance_id=$1 AND conversation_ref=$2`.
   Both cancel columns are set together (`schedule_cancel_pair`); `payload` is NOT NULL so it becomes `''`. The count of schedules
   cancelled is the rows that were live (`cancelled_at IS NULL`) before.
6. `UPDATE service SET origin_conversation=NULL WHERE origin_instance=$1 AND origin_conversation=$2` (`service_notice` already
   treats a NULL origin as "no notice target"); `UPDATE link_code SET pending_conversation_ref=NULL WHERE instance_id=$1 AND
   pending_conversation_ref=$2` (a NULLed code simply stops matching, which is the intent; no coupling CHECK).
7. `DELETE FROM conversation WHERE id=$id`. Cascades: `message` (and, through it, `message_attachment`), `conversation_summary`.
   The summary's two `message(id)` FKs have no ON DELETE action and are safe here only because the rows leave in one statement:
   never delete `message` rows alone while summaries exist. The `conversation_cancels_tasks` trigger cancels still-`running` tasks
   (`cancelled_by='system:conversation_deleted'`) and audits each (`authz_audit`, principal NULL, resource `task:<id>`).
   `task.conversation_id` becomes NULL (ON DELETE SET NULL).
8. **Delete unreferenced blobs.** First `SELECT sha256 FROM blob WHERE channel_instance_id=$1 AND sha256 = ANY($2) ORDER BY sha256
   FOR UPDATE` (sorted, the `bind_attachments` lock order, so no deadlock cycle; waits for a concurrent bind to commit), then, as a
   NEW statement with a fresh snapshot, `DELETE FROM blob b WHERE b.channel_instance_id=$1 AND b.sha256 = ANY($2) AND NOT EXISTS
   (SELECT 1 FROM message_attachment ma WHERE ma.channel_instance_id=b.channel_instance_id AND ma.sha256=b.sha256)`. A blob still
   referenced by another conversation of the instance is kept (the RESTRICT FK would refuse it anyway).
9. Insert the audit row (§3.6) in the same transaction, commit, return the counts.

`inbound_seen` (idempotency keys, no conversation column, 7-day prune) and `quota_bucket` (no conversation) hold nothing to erase.

### 3.4 Turn exclusion (`crates/coordinator/src/turn/control.rs`)

New `TurnControl::cancel_key(&self, key: &SlotKey, by: Canceller) -> Vec<String>`: modelled on `cancel_for_owner`, without the
owner filter. It cancels the running turn (`begin_cancel`) and drains the queue, sending each waiter `Denied::Cancelled(by)`;
returns the cancelled turn ids. `Canceller` gains `Channel(String)` (the instance id; never the ref). Because that variant has no
principal, `Canceller::principal()` becomes `Option<PrincipalId>`; `audit_turn_cancel` (`turn/mod.rs`) then writes `principal`
NULL, verb `invoke`, reason `turn cancelled by channel <instance> (conversation deleted)`. The existing cancel path already
produces the wire `OutboundEnd turn_cancelled` and the turn's `end_interrupted` bookkeeping.

`acquire_slot(control, key, busy_wait, poll) -> Option<SlotGuard>` (in `delete.rs`, unit-tested):

```text
deadline = now + busy_wait
loop:
    control.cancel_key(key, Channel(instance))            // new inbound may have enqueued since the last pass
    if let Some(g) = control.try_start(key, fresh Admission{turn_id: new uuid, owner: Owner::new(ANONYMOUS, ""), idempotency_key: None}) { return Some(g) }
    if now >= deadline { return None }
    sleep(poll = 100 ms)
```

Each `try_start` attempt needs a fresh `turn_id` (the admission asserts ids are unique). `try_start` is non-queuing and returns
`None` while a turn runs; the guard is released only when the running turn's task has fully ended (the slot is held through
`run_accepted` and `end_interrupted`), so a held guard means no turn is still writing messages. A queued turn that was cancelled
never reaches `load_or_create_conversation`, so it cannot silently recreate the conversation. A new inbound that arrives while we
hold the guard queues and runs after the drop, creating a fresh conversation (documented). `TurnControl::shutdown` makes
`try_start` return `None`; the loop then ends in `ABORTED` after the wait (acceptable: the process is stopping).

### 3.5 Reference adapter (`reference/channel-http/src/main.rs`)

`POST /delete` with JSON `{"conversation": "<ref>"}` calls the rpc with the adapter's own credential (same code shape as
`get_history`) and answers `204`, or the mapped status (`delete_status`: NOT_FOUND 404, UNAUTHENTICATED 401, ABORTED 409,
UNIMPLEMENTED 501, anything else 502). Doc comment repeats the "UNAUTHENTICATED test vehicle" warning of `/history`. Nothing else
in the adapter changes; the other reference adapters only gain the trait stub.

### 3.6 Audit

One `authz_audit` row per successful erase, written inside the erase transaction (so a rolled-back erase leaves none and a
committed one always has it): `principal` NULL (the column is a UUID and a channel instance is not a principal), `verb` `admin`,
`resource` `conversation:<uuid>`, `verdict` `allow`, `reason` `conversation erased by channel instance <id>: messages=N
attachments=N blobs=N tasks_scrubbed=N schedules_cancelled=N`, `via` `channel:<id>`. The ref and any content are excluded. The
trigger's per-task cancellation rows (resource `task:<id>`) and turn-cancel rows (`turn:<id>`) carry no ref either.

## 4. Error mapping

| Condition | gRPC status | Text |
|---|---|---|
| credential metadata missing or non-UTF8 | `UNAUTHENTICATED` | from `auth::require_credential` |
| `x-kubeclaw-channel-instance` missing/empty | `UNAUTHENTICATED` | `missing x-kubeclaw-channel-instance metadata` |
| credential does not match that instance (or unknown instance) | `UNAUTHENTICATED` | `credential did not match this channel instance` |
| credential verification failed (store error) | `INTERNAL` | `credential verification failed` |
| `conversation_ref` empty | `INVALID_ARGUMENT` | `conversation_ref is required` |
| no such conversation, or it belongs to another instance | `NOT_FOUND` | `no such conversation` (byte-identical for both) |
| the turn slot could not be taken within 10 s | `ABORTED` | `conversation busy, retry` |
| store error (transaction rolled back, nothing erased) | `INTERNAL` | `conversation deletion failed` (detail in logs only) |
| coordinator older than this feature | `UNIMPLEMENTED` | (tonic default); the guide tells adapters to handle it |

Adapters retry `ABORTED` and `INTERNAL`; `NOT_FOUND` on a retry means "already gone". A second call is `NOT_FOUND`, never an error
that blocks the adapter's own cleanup.

## 5. Erasure inventory

| Table.column | What happens | Mechanism |
|---|---|---|
| `conversation` (row, incl. `conversation_ref`) | deleted | step 7 |
| `message` (all columns: `content`, `native_identity`, `prompt_tokens`) | deleted | FK cascade |
| `message_attachment` | deleted | cascade from `message` |
| `conversation_summary` (`content`, `retained_message_ids`, both message FKs) | deleted | FK cascade from `conversation` |
| `blob` (`bytes`, `mime`) of this instance referenced only by this conversation | deleted | step 8 |
| `blob` referenced by another conversation of the instance | kept | `NOT EXISTS` / RESTRICT FK |
| `task.description` | `'[erased]'` (CHECK 1..200, no control chars) | step 4 |
| `task.result_preview` | `'[erased]'` if non-NULL, else NULL (`task_result_shape`) | step 4 |
| `task.result_content` | NULL | step 4 |
| `task.conversation_ref` | `erased:<uuid>` (NOT NULL) | step 4 |
| `task.conversation_id` | NULL | ON DELETE SET NULL |
| `task.status`, `ended_at`, `cancelled_by`, timings, delivery columns, quota accounting, `(source,capability,external_key)` | kept (rows are permanent); `running` rows become `cancelled`/`system:conversation_deleted` | trigger `conversation_cancels_tasks` |
| `task.cancel_reason`, `delivery_reason` | kept (system/tool text, see R2) | not touched |
| `schedule.payload` | `''` | step 5 |
| `schedule.conversation_ref` | `erased:<uuid>` | step 5 |
| `schedule.cancelled_at` / `cancelled_by` | set together (`system:conversation_deleted`) if live; kept if already cancelled | step 5 |
| `service.origin_conversation` | NULL (`origin_instance` kept) | step 6 |
| `link_code.pending_conversation_ref` | NULL | step 6 |
| `inbound_seen` | nothing (no conversation column; pruned at 7 days) | n/a |
| `quota_bucket` | nothing (keyed by principal/instance) | n/a |
| `authz_audit` | one new row (counts, uuid); existing rows carry no ref or content | step 9 |
| Memory: `TurnControl` slots/queue | cancelled and drained for the key | §3.4 |
| Memory: `ConnectionRegistry` pending Ends | not purged (R4) | n/a |

## 6. Residuals and accepted risks

- **R1 (blob race, same instance only).** `insert_blob` (autocommit, refreshes `created_at`) and `bind_attachments` are separate
  steps. A deduplicated upload of the same bytes by the SAME instance racing the erase succeeds, then loses its blob in step 8; the
  later bind fails with the existing `BlobGone` error in that other turn and the adapter re-uploads. It needs identical bytes in a
  sub-second window and surfaces as an existing, handled error. True erasure is preferred over the 1-hour grace. Documented in guide §15.
- **R2 (free text on task rows).** `task.cancel_reason` and `delivery_reason` are system- or tool-supplied text and are kept; they
  are not the user's message. Documented.
- **R3 (task shells).** Task rows remain (status, timings, capability name, external key) by design: rows are permanent and the
  unique key must never be reused.
- **R4 (undelivered Ends).** `ConnectionRegistry` buffers undelivered `OutboundEnd` text by turn id (bounded by
  `MAX_PENDING_PER_INSTANCE`, lost on coordinator restart). An End carries no conversation ref, so buffered Ends of earlier,
  completed turns cannot be attributed and are not purged; the Ends of the turns the erase cancels are fixed-text
  (`turn_cancelled`) and carry no conversation content. Documented.
- **R5 (live adapter copies).** The adapter's own cache and the platform's copy are the adapter's to delete; a message already
  delivered over the wire cannot be recalled (`Redact` stays best-effort).
- **R6 (upstream).** The LLM provider's retention of prompts already sent is out of scope.
- **R7 (no operator path).** Operator-initiated erasure is not provided (§1.2).
- **R8 (lock contention).** The erase transaction holds the `channel_instance:<id>` advisory lock; instance put/delete/rotate and
  schedule creation wait for it. The transaction is a handful of indexed statements; migration 0044 adds the two indexes that keep
  the task and schedule matches off a sequential scan of tables that never shrink.

## 7. Migration

`0044_conversation_erase_indexes.sql`: `CREATE INDEX task_instance_ref_idx ON task (channel_instance_id, conversation_ref)` and
`CREATE INDEX schedule_instance_ref_idx ON schedule (channel_instance_id, conversation_ref)`. The existing
`task_conversation_idx`/`schedule_conversation_idx` lead with `principal`, which the erase does not know. No column, constraint or
trigger changes.

## 8. Testing (all three levels)

- **Unit.** `TurnControl::cancel_key` (running + queued cancelled, fresh `Denied::Cancelled(Channel)`, other keys untouched, empty
  key returns nothing, ids returned); `acquire_slot` (idle key returns at once; a running turn that ends on cancel is acquired within
  the poll; a guard that never drops yields `None` at the deadline; a message that enqueues between passes is cancelled by the next
  pass); `Canceller::Channel` audit text; `delete_status` mapping in `channel-http`; proto roundtrip of the two new messages
  (default decode, unknown fields tolerated).
- **Store integration** (`crates/store/tests/conversation_erase.rs`, `kubeclaw_test_support::fresh_db_with`): cascade of
  message/attachment/summary; a blob unique to the conversation is deleted and one shared with another conversation survives; task
  scrub for queued-`running`, `completed` and `failed` rows (CHECKs hold, `status`/`ended_at` untouched, running row cancelled by
  the trigger and audited, `conversation_id` NULL, ref overwritten); schedule cancel pair + empty payload + ref overwritten, an
  already-cancelled schedule keeps its original `cancelled_by`; `service.origin_conversation` and `link_code.pending_conversation_ref`
  NULL; the audit row exists, names the uuid and counts, and no `authz_audit` row contains the ref; unknown ref and other instance's
  ref return `None` and change nothing; the erase blocks while another transaction holds the `channel_instance:<id>` advisory lock and completes once it is released; a second erase returns `None`.
- **Coordinator integration** (`crates/coordinator/tests/channel_service.rs`, `spawn_server`): auth failures (missing/wrong
  credential, missing instance header, unknown instance); NOT_FOUND byte-identity for missing vs other-instance with a positive
  control; the conversation is gone afterwards (`History` NOT_FOUND); a held running slot is cancelled and the delete succeeds once it
  is released; a queued message is cancelled with `turn_cancelled` and does NOT recreate the conversation; a slot that never frees
  gives `ABORTED` (short busy wait via a service builder); a new `Inbound` on the same ref after the delete creates a fresh
  conversation with an empty history.
- **End to end** (`e2e/tests/turn.rs`, via the new `channel-http` `/delete` route, `--test-threads=1`, calls
  `support::ensure_control_plane()`): message with an attachment → `/history` shows it → blob GET (blob listener, instance +
  bearer credential) 200 → `POST /delete` 204 → `/history` 404 → blob GET 404 → second `/delete` 404 → new message on the same
  ref → `/history` shows only the new exchange.
- **Docs gates.** Guide §15 describes the rpc; PROJECT-STATE and the attachments spec no longer claim no deletion path exists.
