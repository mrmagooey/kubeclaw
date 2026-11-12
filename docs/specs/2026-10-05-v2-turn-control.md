# KubeClaw v2 — turn ordering, cancellation and deadline (interface gap G5a)

STATUS: APPROVED — auto-develop round 2 (round 1 rejected, round 2 approved,
2026-10-05). Base: `v2` @ `9d3d5d93`. Roadmap:
`docs/plans/2026-10-04-v2-interface-gaps-roadmap.md` (G5, split into G5a = this
spec and G5b = background tasks, not started).

Binding authority: `docs/specs/2026-09-12-v2-architecture-design.md` (trust
tiers, authorization = grants ∩ channel ceiling, "a turn error to the
channel, never silence") and the schedule specs
(`docs/specs/2026-09-12-v2-m2a-coordinator.md` §6, G2
`docs/specs/2026-10-05-v2-schedule-lifecycle.md`: at-most-once fire,
fire-time re-authorization). This spec adds: one running turn per
conversation with a bounded FIFO queue, turn cancellation (channel and
admin), and a wall-clock turn deadline. It does not change `authorize()`, the
unverified-ceiling rule, quota kinds, the workload gateway's authorization,
or the verification schemes.

## 1. Why

The user's aim: *"ensure that the foundational capabilities and interfaces
are designed so that kubeclaw can support a wide range of agentic usage, not
necessarily that rag is built into the product."* The roadmap's G5 row:
*"No long-running work, steering or cancellation. Tool Jobs are await-and-reap
within a turn (jobs/mod.rs:97); no cancel path for a turn or tool; no async
task handle."* G5 is decomposed: **G5a (this cycle)** is turn ordering, turn
cancellation and a turn deadline; **G5b (next cycle)** is background tasks with
a handle whose completion delivers a follow-up turn.

What is wrong at `v2 @ 9d3d5d93`, with evidence:

1. **Two messages in one conversation run concurrently.**
   `channel/mod.rs` `handle_connection_body` (~l.322-335) `tokio::spawn`s
   `handle_inbound` per `Inbound` ("Each Inbound runs its own turn
   concurrently"); nothing orders turns of one conversation. Two rapid
   messages interleave `append_message` rows (user, user, assistant,
   assistant) and can run two tool batches against one history. Two first
   messages of a conversation race `load_or_create_conversation`.
2. **A running turn cannot be stopped.** `turn/mod.rs` `run_turn` (l.1500)
   has no cancellation input; the only "cancel" in the tree is a test that
   drops the future from outside (`rich_results.rs`
   `a_cancelled_turn_stores_nothing`), which sends no `OutboundEnd`, leaves an
   assistant `tool_use` with no `tool_result` (the follow-up #18 wedge class,
   `persist_synthetic_error_results`), and skips `on_turn_post`.
3. **No wall-clock bound.** `MAX_TURN_ITERATIONS = 25` (l.758) bounds LLM
   round trips, not time; a tool Job's own `timeout_seconds` bounds one call,
   not the turn. A stuck capability call (30 s each) or Job chain can hold a
   conversation for as long as 25 iterations allow.
4. **Schedules block the scheduler.** `schedule/mod.rs`
   `fire_due_schedules` awaits `fire_one` inline and sequentially, so one long
   scheduled turn stops every other schedule from firing, and a scheduled fire
   in a conversation that is mid-turn runs concurrently with it.

Steering is partially delivered by this cycle as **cancel + new message**
(§2 D15). True mid-turn message injection is out of scope (§11).

## 2. Decisions

| # | Decision |
|---|----------|
| D1 | Scope: per-conversation turn ordering, turn cancellation (channel + admin), a wall-clock turn deadline. G5b (background tasks with a handle) is the next cycle and is where multi-hour work belongs. |
| D2 | **Ordering.** One running turn per key `(channel_instance_id, conversation_ref)`. The slot is acquired BEFORE conversation load/create, so two first messages cannot create two conversations. Later `Inbound`s queue FIFO in memory, at most `MAX_QUEUED_PER_KEY = 8` per key (a constant, not configurable) and **each owner (R3: the principal; the anonymous principal split by native identity) may hold at most `MAX_QUEUED_PER_OWNER = 4` of those queue slots**, so one group member or one anonymous user cannot fill the queue and lock the others out; overflow of either cap ⇒ immediate `OutboundStart` + `OutboundEnd` error `conversation_busy` (fixed text, §5; for the per-owner cap it is that owner's message only that is refused). Each `Inbound`'s turn id is minted when its task is spawned (before verification, as today) and is the id used for its Start/End, audit and `/admin/turns`. |
| D3 | **Pipeline split.** At ENQUEUE: control parse, identity verification (every scheme), signed verification, in-memory duplicate check. At DEQUEUE (turn start): `mark_inbound_seen`, conversation load/create, then `run_turn`, whose existing first steps re-check the principal's status, consume quota and run `on_attachment`/`on_turn_pre` hooks (§4: these steps are not moved). **Quota is therefore never consumed** for a message that is refused, deduplicated, or cancelled while queued. |
| D4 | **Delivery guarantee (documented, §6).** Before a turn starts, a message exists only in coordinator memory; its dedup key is not yet recorded, so a coordinator restart loses it from memory and the adapter's replay of unacknowledged messages runs it: at-least-once before start. A message whose turn started is recorded seen: a replay is deduplicated, at-most-once after start (a crash mid-turn loses that turn, as today). |
| D5 | The slot is released by a drop guard (`SlotGuard`), so it is released on panic, on cancel and on every early return. |
| D6 | **Schedules never await a turn** and never queue. For each due schedule the scheduler try-acquires the conversation slot without waiting. Busy ⇒ the schedule stays due (`next_fire_at` NOT advanced, not marked fired, no quota consumed), retried next tick, one `info` line per deferral episode, no deferral cap. On acquire: `advance_next_fire_at` / set pending (at-most-once kept), then the turn runs detached (spawned), holding the slot via the guard. A long-deferred cron schedule catches up with a **single** fire (§8). |
| D7 | **Channel cancel.** `Inbound.control` (field 10, verified free) `enum Control { CONTROL_NONE = 0; CONTROL_CANCEL = 1; }`. `text`/`attachments` are ignored on CANCEL. CANCEL reuses identity and signed verification, never queues, and is ordered with the messages around it (§4). An **unknown** enum value fails closed: refused with a fixed error, no turn, no verification attempted. Old adapters never set the field ⇒ behaviour unchanged. |
| D8 | **Signed channels.** CANCEL is honoured only on a channel whose verification scheme *covers* the `control` field. The coverage decision is per scheme (§7): at this base only `none` qualifies (there is nothing signed to replay); `oidc_jwt`, `matrix_event` and `signed_webhook` do not, so CANCEL on those channels is refused with `cancel_not_supported` and the operator's recovery is the admin route (D12). A captured signed message must never be replayable as a cancel with `control` flipped. Amended 2026-10-15 (deferred adapter issues S3): oidc_jwt honours CANCEL; the original rationale (a captured signed message replayed as a cancel) does not hold for a scheme whose ID token already sends arbitrary messages and whose replayed CANCEL can only cancel the same principal's own turn. |
| D9 | **Authority.** A CANCEL is honoured only for the same verified principal as the running/queued turn (for the shared anonymous principal: the same native identity, R3), or through the admin route. Otherwise a fixed `nothing_to_cancel` reply, byte-identical whether or not a turn exists. In group channels a different member cannot cancel (documented). |
| D10 | **Mechanism.** A `CancellationToken` per turn, created when the turn is admitted and held in the turn-control registry (`TurnControl`, reachable as `deps.turn_control`). `run_turn` stays the single end path: it races the turn body against the token and a deadline; on cancel or deadline the body future is DROPPED (Jobs reaped by `JobCleanupGuard`, capability HTTP dropped, the LLM stream closed) and a best-effort MCP `notifications/cancelled` is sent for an in-flight capability call (capabilities are NOT guaranteed to honour it). THEN `run_turn`'s own cleanup, outside the dropped future: persists synthetic "interrupted" `tool_result` rows for every assistant `tool_use` lacking a result (idempotent, tolerant of partially persisted results), skips rich storage, sends exactly one `OutboundEnd` (`turn_cancelled` \| `turn_timed_out`), runs `on_turn_post` under its existing bounded hook budget, writes a cancel audit row naming the canceller, and the live guard drop kills the gateway turn tokens. A cancel racing natural completion resolves under one lock (§4.3): one `OutboundEnd` by construction. |
| D11 | **Queued cancel.** A CANCEL removes every queued `Inbound` of that key owned by the same owner (each gets `OutboundEnd turn_cancelled`, no quota) and cancels the running turn if owned. An admin cancel of a queued turn uses the same code path. |
| D12 | **Admin.** `GET /admin/turns` (running + queued), `DELETE /admin/turns/:turn_id` (cancel running or queued), CLI `kubeclaw-admin turn list` / `turn cancel <turn_id>`, new grant `admin:turns` (covered by the bootstrap admin's `admin:*` like every `admin:<resource>`). |
| D13 | **Deadline.** `KUBECLAW_TURN_MAX_SECONDS`, default 3600, global, measured from turn START (excludes queue wait). It bounds the turn including `on_attachment`/`on_turn_pre` and every LLM/tool round trip; it does NOT bound `on_turn_post` (own budget). Multi-hour work is G5b, not long turns. |
| D14 | **Limits.** In-memory and single coordinator replica (`deploy/base/coordinator.yaml` `replicas: 1`). Scaling the coordinator breaks the ordering guarantee (accepted risk 169). The queue is keyed independently of channel sessions (G8 session promotion is unaffected). A stuck slot is recoverable by admin cancel. |
| D15 | **Steering = cancel + new message.** No mid-turn injection (§11). |

Resolutions of details the approved design left open (binding):

| # | Resolution |
|---|------------|
| R1 | **Arrival order is enforced by a per-session sequencer.** `handle_inbound` stays one spawned task per `Inbound` (verification runs in parallel), but every task must pass a `SeqGate` (§4.1) before it touches the turn-control registry or the wire, so enqueue order equals arrival order even when one message's verification is slower. A CANCEL passes the same gate, so it observes every earlier message as already queued. The gate is per session (cross-session order is not guaranteed; risk 177). |
| R2 | **`OutboundStart` is emitted at accept time, in arrival order**, inside the sequenced section, for every accepted message (running or queued), every refusal (`conversation_busy`, control errors, verification rejects) and every CANCEL reply. This keeps an adapter's FIFO "first message claims the oldest waiter" binding (the reference `channel-http` `TurnBinder`) correct when a queued turn starts long after it was sent, and fixes the existing End-without-Start of the setup-failure rejects. The sink de-duplicates the second `OutboundStart` that `run_turn_body` still sends (`ConnectionRegistry::route` keys on `(turn_id, kind)`), so no adapter sees two. A Start therefore no longer means "the turn is running" (risk 179). |
| R3 | **Owner identity.** `Owner = (principal, anon_subject)`: for every non-anonymous principal the owner is the principal alone; for the shared `ANONYMOUS_PRINCIPAL` (every unlinked identity resolves to it) the owner also carries the channel `native_identity`, so one unlinked user cannot cancel another's turn. |
| R4 | **Every CANCEL gets exactly one reply** on its own fresh turn id, in the sequenced section: success `OutboundEnd{ text: "cancelled", error: none }`; otherwise an error End (`nothing_to_cancel`, `cancel_not_supported`, `unsupported_control`, or a verification reject). The cancelled turns separately receive their own `turn_cancelled` End. This gives an adapter a positive signal for success; inferring success from silence would be a measurement that cannot fail. Adapters may render or suppress the success ack. |
| R5 | **A queued message that is cancelled records its idempotency key as seen** (best-effort, logged on failure), so an adapter replay of a message the user explicitly cancelled does not resurrect it. A message refused as `conversation_busy` is NOT recorded (the identical key may be resent). |
| R6 | **Where `mark_inbound_seen` runs, and what a DB-duplicate looks like.** For a message that gets the slot immediately, D3's `mark_inbound_seen` runs inside the sequenced section BEFORE its `OutboundStart` is emitted, so a DB-duplicate (the key was recorded by an earlier delivery) is dropped silently with no Start, exactly as today. For a queued message the Start has already gone out (R2), so a DB-duplicate found at dequeue cannot be silent without orphaning that Start: the task sends `OutboundEnd duplicate_delivery` (fixed text, §5), releases the slot and the next queued message starts. Adapters should not render `duplicate_delivery`. An in-memory duplicate (D3) is dropped before any Start exists and stays silent. |
| R7 | **Cancel vs completion is decided at one point.** `run_turn` calls `TurnControl::begin_end` immediately after its race resolves; under the registry lock it marks the turn `ending` (after which a CANCEL reports "nothing to cancel") and returns whether a cancel had already been **recorded**. A recorded cancel is always honoured, even if the body finished in the same instant (the canceller was told "cancelled"); a cancel arriving after `begin_end` loses. |
| R8 | **The cancel audit is a `tracing::info!` line plus one `authz_audit` row** (principal = canceller, `resource = turn:<turn_id>`, `verb` = `invoke` for a principal and `admin` for an admin, `verdict = allow`, `reason = turn cancelled by <principal\|admin> <uuid>`, `turn_id`), written best-effort (a failed insert is logged and never blocks the End). No migration. A refused CANCEL writes no row (it must not reveal whether a turn exists). A deadline stop writes a `warn` line only. |
| R9 | **Schedule deferral log** is one `tracing::info!` per deferral episode per schedule, tracked in memory (`TurnControl::note_deferred`); the episode ends when the schedule is fired or no longer due. `run_scheduler` does not log `Deferred` outcomes per tick. There is no database audit row (`authz_audit` records authorization decisions, and a deferral is not one). |
| R10 | **`FireOutcome::Ran` from `fire_due_schedules` means "started"** (the turn is detached). `fire_one` keeps its inline-completion semantics for tests (`prepare_fire` + `run_scheduled`); the scheduler uses `fire_due_inner`, which spawns. A new `FireOutcome::Deferred`. |
| R11 | **Cancel reaches capabilities only as a best-effort MCP `notifications/cancelled`**, sent by `HttpMcpClient::call_tool` from a drop guard that is armed only while the `tools/call` request is in flight and the future is dropped (§4.4). The `CapabilityClient` trait is unchanged. |
| R12 | **`OutboundSink` gains one defaulted method**, `send_end_coded(turn_id, code, message)`, because `send_end`'s `error: Option<String>` always renders the code `turn_error`. `RegistryOutboundSink` overrides it; other sinks inherit the default. |

## 3. Proto

`crates/proto/proto/kubeclaw/channel/v1/channel.proto`: `Inbound` fields 1-9
are used (`conversation_ref`, `native_identity`, `text`, `attachments`,
`reply_to`, `idempotency_key`, `ts`, `signed_payload`, `signed_request`);
**field 10 is free.** Exact diff:

```proto
+// What an Inbound asks of the coordinator besides carrying a message.
+// proto3: an adapter that never sets `control` sends CONTROL_NONE (0), exactly
+// today's behaviour. A coordinator treats any value it does not know as a
+// refusal (fail closed), never as NONE.
+enum Control {
+  CONTROL_NONE = 0;
+  // Cancel the sender's running turn and queued messages in
+  // `conversation_ref`. `text` and `attachments` are ignored (send them empty).
+  // Honoured only for the same verified principal that owns the turn, and only
+  // on channels whose verification scheme covers this field (see the adapter
+  // guide); otherwise the coordinator answers with an error OutboundEnd.
+  CONTROL_CANCEL = 1;
+}
+
 message Inbound {
   ...
   SignedRequest signed_request = 9;   // new, additive (proto3 field addition is wire-compatible)
+  Control control = 10;               // new, additive; 0 = a normal message
 }
```

prost generates `Inbound.control: i32` and
`impl TryFrom<i32> for Control` (error on an unknown value; `Control::from_i32`
is not used). No other message changes. `OutboundEnd.error` already carries
`Error{code, message}`; the new codes are listed in §5.

## 4. The pipeline

### 4.1 Session read loop and the sequencer

`handle_connection_body`'s read loop, for each `ChannelPayload::Inbound`:

1. `let slot = gate.reserve();` (synchronous, in arrival order; `gate` is one
   `SeqGate` per session, created beside the registry attach);
2. `tokio::spawn(handle_inbound(deps, sink, instance_id, inbound, slot))`.

`SeqGate` (new file `crates/coordinator/src/channel/gate.rs`):
`reserve() -> SeqSlot`; `SeqSlot::wait_turn(&self)` resolves when every
lower-numbered slot has been **dropped**; dropping a slot (including on panic
or task abort) marks it finished. The slot is reserved before the spawn, so a
task that dies before it ever runs still releases its successors.

### 4.2 Per-`Inbound` ordered steps

`handle_inbound` mints `turn_id`, then (all inside `catch_unwind` as today):

PREPARE (parallel, no registry or wire effect; outcome is data):

1. `Control::try_from(inbound.control)`. Err ⇒ **Refuse** `unsupported_control`.
2. `channel_verification(pool, instance)`. Err ⇒ **Refuse** `turn_setup_failed`
   (amended: now `identity_unavailable`, see the 2026-10-14 amendment below)
   with today's text `this channel requires verified identity, which is not
   available` (fail closed, never assume `none`).
3. If the control is CANCEL and the scheme does not cover it (§7) ⇒ **Refuse**
   `cancel_not_supported`. Decided from the scheme alone, before any broker call
   and before any lookup of turns, so it is identical for every caller.
   (Amended 2026-10-15, S3: `oidc_jwt` is covered, see D8; it runs the full verifier first.)
4. Identity verification exactly as today (the arms of
   `handle_inbound_body`, moved verbatim into `verify_inbound`; every failure
   keeps its current fixed wire text and code `turn_setup_failed` (amended: failures now carry the typed codes
   `identity_expired` / `identity_invalid` / `identity_unavailable`, see the 2026-10-14 amendment below)). Result:
   principal (+ the verified signed-webhook context). Failure ⇒ **Refuse**.
5. `Owner::new(principal, native_identity)` (R3).
6. `dedupe_key` is computed for CANCEL too (only `none`-scheme channels reach here, so it is
   the adapter's key; empty ⇒ none, §14 C2). CANCEL ⇒ **Cancel{owner, idem}**. A message ⇒ compute `dedupe_key` exactly as
   today (not yet recorded; `matrix_event` keys on the verified event id,
   `signed_webhook` on `sha256(credential ‖ signature)`, others on the adapter
   key, empty ⇒ none); the message text is the verified `text_pointer` value
   for `signed_webhook` and the adapter text otherwise ⇒ **Message**.

SEQUENCED (`slot.wait_turn().await`; every wire effect for this `Inbound`
happens here, in arrival order):

7. **Refuse**: bind the turn id, `OutboundStart`, `OutboundEnd` (coded error).
8. **Cancel**: with a key, `mark_inbound_seen` FIRST: already seen ⇒ reply
   `nothing_to_cancel`, no effect; `Err` ⇒ reply `turn_setup_failed`
   `checking inbound deduplication failed`, no effect (fail closed). Otherwise
   `TurnControl::cancel_for_owner(key, owner, Canceller::Principal)`. Anything
   cancelled ⇒ reply ack (R4); nothing ⇒ `nothing_to_cancel`.
9. **Message**: `TurnControl::enter(key, Admission{turn_id, owner, idem})`:
   - `Duplicate` ⇒ debug log, drop (no Start).
   - `Busy` ⇒ bind, Start, End `conversation_busy`.
   - `Running(guard)` ⇒ `mark_inbound_seen` NOW (R6): `false` ⇒ drop silently (no
     Start; the guard releases the key); `Err` ⇒ bind, Start, End `turn_setup_failed`
     `checking inbound deduplication failed`; `true` ⇒ bind, Start (R2), drop the
     `SeqSlot` (the next `Inbound` may now be sequenced while this turn runs), go to
     step 12.
   - `Queued(waiter)` ⇒ bind, Start (R2), drop the `SeqSlot`, go to step 10.

DEQUEUE (after the sequencer slot is dropped):

10. `Queued` only: `waiter.wait().await`. `Denied::Cancelled(by)` ⇒ record the key
    seen (R5), audit (R8), End `turn_cancelled`, return. `Denied::Shutdown` ⇒
    End `turn_error` (generic). `Ok(guard)` ⇒ re-check that the channel credential that
    admitted the message is still current (`verified_hash_still_current`, as the session
    attach does); revoked, rotated, deleted or not verifiable (query error, fail closed) ⇒
    End `session_revoked` (§14 correction C1), guard drops, nothing else runs (no
    `mark_inbound_seen`, quota or hooks). Otherwise continue.
11. `Queued` only: `mark_inbound_seen(pool, instance, key)` when a key exists: `false`
    ⇒ End `duplicate_delivery` (R6), return (guard drops, next starts); `Err` ⇒ End
    `turn_setup_failed` `checking inbound deduplication failed`, return.
12. `load_or_create_conversation`. `Err` ⇒ release the key (existing
    `release_inbound_seen`), End `turn_setup_failed` `loading conversation
    failed`, return.
13. Build `TurnContext`; `run_turn(deps, ctx, Some(text), attachments)`.
    Inside it, unchanged: `send_start` (de-duplicated, R2), disabled-principal
    check, quota (`LlmTurn`), attachment ownership + `on_attachment`,
    `on_turn_pre`, the LLM/tool loop.
14. The `SlotGuard` is dropped when `run_turn` returns (after `on_turn_post`
    and after the live-turn guard): the next queued turn starts.

Dedupe-key lifetime rules from the existing comment block (cases (a)
pre-turn failure releases the key, (b) a started turn never releases it) are
preserved; (c) the crash window now spans enqueue→dequeue and is the
at-least-once window of D4.

### 4.3 The per-key state machine

```
            enter() on an idle key
  idle ───────────────────────────────────▶ running ◀─────────────┐
   ▲                                          │  │                │
   │ release(), queue empty                   │  │ release(), queue non-empty:
   │                                          │  │ pop front, hand it a SlotGuard
   │            enter() while running,        │  │ (the key never goes idle)
   │            queue.len() < 8               │  ▼                │
   │       ┌──────────────────────────────────┴─ queued ─────────┘
   │       │   (FIFO; owner-matching cancel removes entries)
   └───────┘
   enter() while running and queue.len() == 8 ⇒ Busy (not stored)
   enter() while running and this owner already holds 4 queue slots ⇒ Busy (not stored)
   enter() with an idempotency key equal to the running or any queued key ⇒ Duplicate
```

Running sub-states under the registry lock: `running` → (`cancelled` when a
CANCEL records `cancelled_by` and fires the token) and `ending` (set by
`begin_end`; a CANCEL after it reports nothing). Exact transitions of one turn:

| Event (all under one lock) | Result |
|---|---|
| `cancel_for_owner`, owner matches, not `ending`, not already cancelled | record `cancelled_by`, fire token, `running = true` |
| `cancel_for_owner`, owner differs | nothing |
| `begin_end` after a recorded cancel | `Cancelled(by)`: cancel path, whatever the race arm was |
| `begin_end` otherwise | `Natural`: the race arm decides (finished ⇒ normal End; deadline ⇒ `turn_timed_out`) |
| `cancel_*` after `begin_end` | nothing to cancel |

### 4.4 `run_turn` end path and cleanup ordering

```
run_turn(deps, ctx, msg, atts):
  live = register in live_turns (as today; duplicate id refused as today)
  cancel = turn_control.running_token(turn_id)        // None: no slot ⇒ uncancellable
  step = { body = run_turn_body(..); race body | cancel | sleep(max_turn) }   // body DROPPED at the block end
  decision = turn_control.begin_end(turn_id)          // R7
  cancelled_by = decision Cancelled(by) | (Natural but the cancel arm won ⇒ unrecorded)
  1. cancelled_by or TimedOut:
       a. reconcile_unanswered_tool_uses(ctx)         // DB, from the persisted rows
       b. send_end_coded(turn_id, code, fixed message)   // exactly one End; no rich storage
       c. cancel audit (R8) / deadline warn
     else Finished: the existing success / error End
  2. on_turn_post under the existing hook budget (§4.5)
  3. return; guards drop: LiveTurnGuard (gateway tokens die), then the caller's SlotGuard
```

`reconcile_unanswered_tool_uses`: `load_context`, take the LAST `assistant`
row; the ids of its `tool_use` blocks, in order, minus the ids already answered
by `tool` rows after it; for each missing id append
`[tool_result_block(id, TOOL_CALL_INTERRUPTED_MESSAGE, true)]`. It reads the
database, never the dropped body's in-memory copy, so it is correct however far
the body got (before the assistant row, between rows, after all results) and it
is idempotent (a second call adds nothing). A persist failure is logged and does
not stop the others or the End.

MCP `notifications/cancelled` (`HttpMcpClient::call_tool`, R11): `send` takes
the JSON-RPC request id from its caller; `call_tool` allocates the id, builds a
`CancelNotifier` drop guard (a clone of the `reqwest::Client`, the endpoint,
the bearer token, the session id, the id) **after** `initialize` returns and
disarms it when `send` returns (success or error: the 30 s client timeout is an
error, not a drop). If the future is dropped while armed, the guard
`tokio::spawn`s one POST (2 s timeout, result discarded; skipped when no tokio
runtime is current) of
`{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":<id>,"reason":"turn cancelled"}}`
with the same `Authorization: Bearer` and `Mcp-Session-Id`, and **no**
delegation header. Hook calls share `call_tool`, so a hook phase that times out
also sends it. A capability may ignore it; the connection is dropped either way.

### 4.5 Hooks after an interruption

(`on_turn_post` runs even when a cancel landed before `on_turn_pre` ran: the post hook can fire for a
turn whose pre hook never did. Documented in the capability author guide §5f; capabilities must not
assume the hooks are paired. Final-fix wave.)

`on_turn_post` runs after the cancel/timeout End exactly as after a normal End:
`hooks::run_hooks(.., HookKind::OnTurnPost, ..)`, fail-open, bounded by the
existing `HOOK_PHASE_BUDGET` (10 s, `turn/hooks.rs`) on the capability calls
(the manifest load and token mints before it are bounded by the database pool).
No new timeout is introduced. The slot is held through `on_turn_post`, so a
cancelled turn can delay the next queued turn by up to that budget. `on_turn_pre`
and `on_attachment` are inside the body and are dropped with it.

## 5. Fixed texts and codes

All are `pub const` (tests assert against the constants, not literals).

| Constant | Code | Message / text |
|---|---|---|
| `CONVERSATION_BUSY_*` | `conversation_busy` | `this conversation has too many pending messages; wait for the current turn to finish and try again` |
| `TURN_CANCELLED_*` | `turn_cancelled` | `this turn was cancelled` |
| `TURN_TIMED_OUT_*` | `turn_timed_out` | `this turn exceeded its time limit and was stopped` |
| `NOTHING_TO_CANCEL_*` | `nothing_to_cancel` | `there is nothing to cancel` |
| `UNSUPPORTED_CONTROL_*` | `unsupported_control` | `unsupported control request` |
| `CANCEL_NOT_SUPPORTED_*` | `cancel_not_supported` | `cancel is not available on this channel` |
| `DUPLICATE_DELIVERY_*` | `duplicate_delivery` | `duplicate delivery ignored` |
| `SESSION_REVOKED_*` | `session_revoked` | `the channel credential that sent this message was revoked` |
| `CANCEL_ACK_TEXT` | (none) | `cancelled` |
| `TOOL_CALL_INTERRUPTED_MESSAGE` | (model-visible) | `tool call interrupted before completing (the turn was cancelled or timed out)` |

`nothing_to_cancel` is byte-identical for "no turn", "a turn of someone else" and
"only a turn already ending". Existing codes (`turn_setup_failed`, `turn_error`)
and their texts are unchanged. No text names a turn id, a principal or a
count.

## 6. Delivery guarantees per phase

| Phase | Guarantee |
|---|---|
| Before accept (verification, sequencer) | Adapter redelivery applies: nothing is recorded. Verification failures are answered with Start + End `identity_expired` / `identity_invalid` / `identity_unavailable` (amended 2026-10-14: previously `turn_setup_failed`; see the amendment under C6). |
| Accepted, queued, not started | In memory only. Coordinator restart loses it from memory; the adapter's replay of an unacknowledged message runs it (key not recorded): **at-least-once before start.** An explicit cancel records the key (R5): a cancelled message is not resurrected. |
| Started (`mark_inbound_seen` recorded) | A replay is deduplicated: **at-most-once after start.** A crash mid-turn loses that turn (as today). |
| Cancelled running turn | Key already recorded; no replay. One `OutboundEnd turn_cancelled`. |
| Every accepted message / refusal / control reply | Exactly one `OutboundStart` then exactly one `OutboundEnd` per turn id, by construction: `run_turn` is the single end path; the sink removes a turn's binding on its End, so a second End is unroutable. An End may be buffered for redelivery on reconnect (existing registry behaviour, de-duplicated by `(turn_id, kind)`). |
| Scheduled fire | At-most-once per occurrence (advance before run); a deferred schedule is not lost. |
| Quota | Consumed by `run_turn_body` (step 5) only: never for a refused, deduplicated, or queued-then-cancelled message. |

## 7. Signed-channel coverage rule (D8), per scheme

`fn cancel_covered(verification: Verification) -> bool` in `channel/mod.rs`:
`true` only for a scheme where `control` is bound to what the scheme
authenticates. Derived from the code at this base:

| Scheme | What the scheme authenticates (code) | Covers `control`? | CANCEL |
|---|---|---|---|
| `none` | nothing; identity is the adapter's claim (`channel/mod.rs` `Verification::None` arm resolves `native_identity`); no `signed_payload` is accepted | There is no signed message to capture and replay; the adapter is already the authority for identity and text | **allowed** |
| `oidc_jwt` | `signed_payload` is an OIDC ID token verified only for identity (`verify_and_resolve_oidc_principal`); text, attachments and every other `Inbound` field are not bound to it | No: a captured token plus `control = CANCEL` would verify | **refused** (`cancel_not_supported`) -- *Amended 2026-10-15 (deferred adapter issues S3): honoured, owner-scoped, after full verification.* |
| `matrix_event` | `signed_payload` is an event id; the coordinator fetches the event and checks `room_id`, `sender` and `body` against the adapter's claim (`MatrixClaim`) | No: `control` is not part of the event | **refused** |
| `signed_webhook` | HMAC over the basestring built from the timestamp header and `signed_request.body` (`build_basestring`); principal and text come from that body | No: `control` is a protocol field outside `signed_request` | **refused** |

Amended 2026-10-15 (deferred adapter issues S3): oidc_jwt honours CANCEL; the original rationale (a captured signed message replayed as a cancel) does not hold for a scheme whose ID token already sends arbitrary messages and whose replayed CANCEL can only cancel the same principal's own turn.

Consequences (as originally decided; `oidc_jwt` is amended above and now runs the
full verifier for a CANCEL): on `matrix_event` and `signed_webhook` the only cancel path is the admin route
(D12), and the adapter guide says so. A future per-scheme binding (e.g. a
`cancel_pointer` guard in the signed-webhook config, or a Matrix command event)
flips the corresponding arm of `cancel_covered` together with its binding and
its own tests; it is out of scope (§11). The decision is made before
verification, so a refusal costs no broker round trip and cannot be used to
probe turns.

## 8. Schedule deferral algorithm

`fire_one` is split into `prepare_fire` (everything up to and including the
state writes) and `run_scheduled` (the turn and the pending-delivery clear).

`prepare_fire(deps, row, now)`, in this order:

1. `row.pending_delivery` ⇒ `Suppressed` (as today, first).
2. **Try-acquire** `TurnControl::try_start(SlotKey(row.channel_instance,
   row.conversation_ref), Admission{ turn_id: new uuid, owner: row.principal,
   idempotency_key: None })` (never waits, never queues). `None` ⇒
   `note_deferred(row.id)`; if first for the episode, one `info` line
   `schedule fire deferred: conversation busy` (id, channel instance, conversation
   ref); return `Deferred`. Nothing else has happened: no quota consumed, no
   `advance_next_fire_at`, not marked fired, so the schedule is still due.
   `Some(guard)` ⇒ `clear_deferred(row.id)`.
3. The existing steps unchanged: `ScheduleFire` quota, conversation load,
   principal status, channel exists, fresh `authorize()`, the G2 cancelled-wins
   handling. Any early return drops the guard.
4. `advance_next_fire_at(row.id, trigger, now)` (cancel predicate unchanged),
   `bind_turn`, `set_last_turn_id`, `set_pending_delivery(true)` — in the G2 R7
   order.
5. Return `Prepared::Run(ScheduledRun{ ctx, payload, schedule, slot: guard })`.

`fire_due_inner` spawns `run_scheduled_detached` for each `Run` (with
`catch_unwind`, logging an error or a panic) and records `Ran`; the scheduler
does not await it. `run_scheduler` keeps one task per tick and never blocks on a
turn: other due schedules in the same tick are processed regardless.

**Catch-up semantics (verified).** `next_cron_occurrence(expr, after)` returns
the next occurrence **strictly after** `after`
(`crates/store/src/schedule.rs` l.85), and `advance_next_fire_at` passes the
tick's `now` (l.386-417; `run_scheduler` passes `chrono::Utc::now()` per tick).
A cron schedule deferred across N missed occurrences therefore fires **once**
when the slot frees (`next_fire_at` is stale and due), and the advance sets the
next `next_fire_at` to the first occurrence after that `now`: never a burst. A
one-shot is retired to `infinity` by the same advance and fires once. A
schedule cancelled while deferred is filtered by `due_schedules`
(`cancelled_at IS NULL`) and its deferral marker is dropped by
`TurnControl::retain_deferred`.

A scheduled fire does not queue behind messages and messages queue behind a
running scheduled turn (it holds the slot). Starvation of a schedule by a
continuously refilled queue is accepted (risk 173).

## 9. Admin API shapes

Grant `admin:turns` (constant `GRANT` in `admin/turn_routes.rs`; no seed code,
`admin:*` covers it). Order in both routes, as `schedule_routes.rs`:
`authenticated_principal`, `require_admin_grant`, input validation, work. No
escalation guard (a cancel grants nothing).

`GET /admin/turns` → 200
```json
{ "turns": [
  { "turn_id": "<uuid>", "channel_instance": "http-local", "conversation_ref": "c1",
    "principal": "<uuid>", "username": "alice",
    "state": "running",              // "running" | "queued"
    "enqueued_at": "<rfc3339>", "started_at": "<rfc3339>|null",
    "cancelling": false } ] }
```
Ordered by `enqueued_at` ascending (running first within a key). `username` is
looked up from `"user"`; an unknown id renders `null`. Empty list when idle.
401 without a token, 403 without the grant.

`DELETE /admin/turns/:turn_id` → 200 `{ "turn_id", "was": "running"|"queued",
"already_cancelling": bool }`; 400 `turn id must be a UUID`; 404 (empty body)
for an unknown or already-ending turn. Cancelling a running turn fires its token
(`Canceller::Admin(operator)`); a queued turn is removed and its task sends
`turn_cancelled`. One `info` line `admin turn cancel` (admin, turn id, outcome)
as the existing admin mutations, plus the `authz_audit` row of §2 R8.

CLI (`kubeclaw-admin`, `Command::Turn`): `turn list --token T`, `turn cancel
<turn_id: uuid> --token T`; both print the JSON body like `schedule`.

## 10. Configuration

| Variable | Default | Validation |
|---|---|---|
| `KUBECLAW_TURN_MAX_SECONDS` | `3600` | positive integer, `1..=604800`; unset ⇒ default; anything else is a startup error naming the variable (fail closed, like `KUBECLAW_IDENTITY_TOKEN_MAX_BYTES`) |

Constants (not configurable): `MAX_QUEUED_PER_KEY = 8`, `MAX_QUEUED_PER_OWNER = 4`. `CoordinatorConfig`
gains `turn_max: Duration`; `bin/kubeclaw-coordinator.rs` builds
`Arc::new(TurnControl::new(config.turn_max))` into `TurnDeps.turn_control`
and `AdminState`. `deploy/base/coordinator.yaml` keeps `replicas: 1` and gains a
comment that ordering is in-memory. No e2e overlay change is needed (the e2e
tests use the default).

## 11. Out of scope

- **Mid-turn message injection** (true steering): cancel + new message only.
- **Multi-replica ordering**: a distributed lock or queue (risk 169).
- **G5b background tasks** (async work with a handle whose completion delivers a
  follow-up turn; multi-hour work).
- Per-tool or per-capability cancel and per-tool deadlines; a per-tenant or
  per-channel deadline; persistent or priority queues; a configurable queue cap.
- Cancel on verified schemes (a per-scheme signed binding of `control`).
- Cancellation of a turn from inside the model (no tool for it).
- Any change to `authorize()`, quota kinds, the unverified ceiling, the gateway.

## 12. Tests

Three levels (the user's rule); a level that cannot apply is named.

### 12.1 Unit

`turn/control.rs` (no database; `#[tokio::test]`; ordering is driven by drops
and barriers, never sleeps):
- FIFO: running + 3 queued, each guard's drop hands the slot to the next in
  arrival order; positive control: each waiter resolves `Ok`.
- Overflow: 8 queued (two owners, four each), the 9th (a third owner) is `Busy` (positive control: the 8th
  queued); the cap counts only queued entries.
- Fairness: one owner queues 4 and its 5th is `Busy` while a second owner still queues (positive control);
  the running turn does not count against its owner's 4; an owner's slot frees when its entry is cancelled.
- Duplicate: the key of the running and of a queued entry is `Duplicate`
  (positive control: a distinct key is accepted); a released key is accepted
  again.
- Slot guard released on panic (`catch_unwind` around a scope holding it): a
  new `enter` is `Running`.
- `cancel_for_owner`: running + queued of owner A and queued of B: A's cancel
  reports `running = true, queued = 1`, A's waiter gets `Denied::Cancelled`, B's
  entry survives and gets the slot after release; a different owner's cancel is
  a no-op on both (token not fired).
- Anonymous owner: two native identities on the anonymous principal are
  different owners; two linked principals' owners ignore `native_identity`.
- `begin_end`: cancel-then-`begin_end` ⇒ `Cancelled(by)`;
  `begin_end`-then-cancel ⇒ the cancel reports nothing and the decision stays
  `Natural`.
- Admin `cancel_turn`: running ⇒ `Running`; again ⇒ `AlreadyCancelling`;
  queued ⇒ `Queued`; unknown ⇒ `NotFound`; an `ending` turn ⇒ `NotFound`.
- A dropped `Waiter` removes its entry (queue length shrinks; a later release
  does not hand the slot to a dead receiver).
- `try_start`: busy ⇒ `None` and the queue stays empty (never queues).
- `snapshot` lists running then queued with the right states; deferral markers:
  first `note_deferred` true, second false, after `clear_deferred` true;
  `retain_deferred` drops stale ids; `wait_idle` returns after the last release.

`channel/gate.rs`: slots 0..3 reserved; `wait_turn` of 1 and 2 is pending
(`futures::poll!`) until 0 is dropped, then 1 completes and 2 stays pending
until 1 is dropped; a slot dropped without ever waiting still releases its
successors (the task-died case); positive control: in-order drops complete in
order.

`channel/mod.rs`: `cancel_covered` is `true` only for `Verification::None`
(every other variant `false`, written as an exhaustive match so a new scheme is a
compile error); `Control::try_from` of 0, 1 and an unknown value (e.g. 7).

`turn/mod.rs`: the fixed-text constants; `resolve_end` (every `Step` x `EndDecision` combination:
a recorded cancel wins whatever arm won, otherwise the arm decides; the cancel arm with nothing
recorded is `Cancelled(None)`, never invented).

`capability/mcp.rs`: `CancelNotifier` body shape (the JSON above) and that a
disarmed guard sends nothing (pure body-builder test; the wire behaviour is an
integration test).

`config.rs`: `KUBECLAW_TURN_MAX_SECONDS` unset ⇒ 3600 s; `1`, `604800` accepted;
`0`, `604801`, `abc`, `-5`, empty ⇒ error naming the variable.

`kubeclaw-admin.rs`: clap parse of `turn list`, `turn cancel <uuid>`, a non-UUID
refused, a missing id refused.

### 12.2 Integration (real Postgres via `fresh_db()`; in-process services; `crates/coordinator/tests/`)

New `turn_control.rs`; extended `channel_service.rs`, `schedule_lifecycle.rs`,
`capability_mcp.rs`, `rich_results.rs`, `admin_turns.rs` (new),
`admin_cli.rs`. Every "X did not happen" assertion has an in-test positive
control; concurrency is driven by `Notify`/barriers.

Ordering and queue:
- Two messages in one conversation: the second turn's LLM is not called before
  the first turn ends (an LLM that blocks on a `Notify` until released);
  both End in order; positive control: two messages in two conversations of one
  channel DO run concurrently (both reach their blocked LLM before either is
  released).
- Two FIRST messages of a new conversation create exactly one conversation row
  (race driven through the real service) and both turns run, in order.
- Six rapid messages in one conversation end in send order (their Ends, and their `message` rows, follow
  the order sent); the sequencer's own ordering under a slow earlier verification is proven by its unit
  tests (`channel/gate.rs`), where the order can be forced without a clock.
- Overflow: 1 running + 8 queued (alice 1 running + 4 queued, bob 4 queued), carol's message gets
  `conversation_busy` with Start + End and no turn id of a real turn, and its key is NOT recorded as seen
  (positive control: the running turn's key is); after one completes carol's message queues.
- Fairness: alice's 5th queued message is refused `conversation_busy` while bob's still queues (positive
  control); the refusal consumed nothing and stored nothing.
- In-memory dedup: a duplicate key of a queued message is dropped silently (no
  Start); a DB-duplicate (key pre-inserted into `inbound_seen`) of a message that
  gets the slot immediately is dropped silently with no Start (R6; positive control:
  a distinct key runs), while a DB-duplicate of a QUEUED message gets Start (at
  accept) then End `duplicate_delivery`, releases the slot and the next message runs.
- Dedup recorded at dequeue, not at enqueue: a message queued behind a running
  turn has no `inbound_seen` row; a simulated restart (drop the service, new
  service + empty `TurnControl` on the same database) then re-sent runs;
  positive control: a message whose turn started IS recorded and its replay is
  deduplicated.
- Quota: with an `llm_turn` bucket of known tokens, a queued message that is
  cancelled leaves the bucket untouched; each message that ran consumed exactly
  one token (positive control, same test).

Cancellation:
- Cancel mid-tool: a turn blocked inside a `JobRunner` (fake that records its
  future being dropped) is cancelled by the channel CANCEL: the job future is
  dropped, a turn delegation token (`live_turns.is_live`) is dead after the End,
  exactly one `OutboundEnd turn_cancelled` is recorded for the turn id, the
  assistant `tool_use` has a synthetic `tool_result`, `on_turn_post` ran once,
  and the audit row names the canceller. Positive control: the same turn
  uncancelled completes with a normal End and no synthetic rows.
- Cancel mid-LLM (stalled stream): End `turn_cancelled`; nothing persisted for
  the interrupted call; the next message in the conversation runs.
- Cancel vs completion (deterministic, spec R7): the pure `resolve_end` unit test covers the arm x decision
  table (a cancel recorded before `begin_end` is honoured even when the body finished); the registry-level
  `begin_end` unit test covers both lock orders; the `run_turn` integration tests cover the two reachable
  orders: a cancel before the end ⇒ one `turn_cancelled` End, and a cancel after the turn ended ⇒ the cancel
  reports nothing and the recording sink still holds exactly one End.
- Cleanup ordering (`reconcile_unanswered_tool_uses` over seeded histories): synthetic rows when the body died (a) before the assistant
  row (none), (b) after the assistant row with 3 `tool_use`, no results (3
  rows, in order), (c) after 1 of 3 results persisted (2 rows, no duplicate for
  the first); a second reconcile adds nothing; `load_context` of the result
  pairs every `tool_use` with a `tool_result`.
- `a_cancelled_turn_stores_nothing` (existing) stays and passes unchanged (an
  external drop never reaches cleanup); a new sibling proves the token path:
  cancelled turn stores no blob/link, End is `turn_cancelled` with no
  attachments.
- Deadline: `TurnControl::new(300 ms)` with a stalled LLM: End
  `turn_timed_out` (hang guard 30 s inside the test, never a sleep); a turn that
  finishes before the deadline is not timed out (positive control, same
  `TurnControl`). That queue wait is excluded is structural (the timer is created
  inside `run_turn`, `max_turn` is read nowhere else) and is checked by a grep
  step in the plan, not by a time-based test.
- Authority: a different linked principal's CANCEL and an unlinked
  (anonymous) user's CANCEL both get `nothing_to_cancel` byte-identical to
  "nothing running" (positive control: the owner's cancels); admin cancel of the
  same turn through `cancel_turn` works; two anonymous native identities cannot
  cancel each other.
- Queued cancel: A running (owner X), X queues two, Y queues one: X's CANCEL
  ends A and X's two queued with `turn_cancelled` (each its own Start+End and
  own id, no quota), Y's survives and runs; X's cancelled key is recorded seen
  (a replay is dropped) while a `conversation_busy` key is not.
- Unknown control value (7) ⇒ `unsupported_control`, no turn, no verification
  call (a verifier that records calls), positive control: control 0 and 1 on
  the same channel are handled.
- (Amended 2026-10-15, S3: `oidc_jwt` now honours CANCEL, see D8; the following describes the original decision.)
- Signed channel: a `signed_webhook` channel (and an `oidc_jwt` and a
  `matrix_event` channel) refuses CANCEL with `cancel_not_supported` and the
  running turn survives; positive control: the same signed delivery as a normal
  message runs, and a `none` channel's CANCEL cancels. A CANCEL replayed from a
  captured signed message (same `signed_request`, `control` flipped) is refused.
- Slot guard on panic: a panicking LLM releases the slot and the next queued
  message runs.
- MCP: a wiremock capability that holds `tools/call` open receives
  `notifications/cancelled` with the `requestId` of the held request when the turn
  is cancelled (positive control: a call that completes sends none).

Schedules (`schedule_lifecycle.rs` / `origination.rs`):
- A due schedule in a busy conversation is `Deferred`: `next_fire_at`
  unchanged, `last_turn_id` NULL, `schedule_fire` quota untouched, one `info` line
  across three ticks; a second due schedule in an idle conversation fires in the
  same tick (positive control, proving the scheduler did not block); when the
  slot frees the deferred schedule fires exactly once.
- Catch-up: a cron schedule whose `next_fire_at` is 10 occurrences in the past
  fires once, and `next_fire_at` then lies after `now` (not a burst).
- The scheduler tick returns while a scheduled turn is still running (turn
  blocked on a `Notify`).
- A scheduled turn holds the slot: an inbound message arriving during it
  queues, and runs after.

Admin (`admin_turns.rs`, `admin_cli.rs`): 401 without a token, 403 with a grant
other than `admin:turns` (positive control: 200 with it and with `admin:*`);
list shape with running + queued rows, `username`, ordering; DELETE of a
running turn (token fired, End `turn_cancelled`, `cancelled_by` audit row
`admin`), of a queued turn, again ⇒ `already_cancelling`/404, malformed id 400,
unknown 404; CLI `turn list`/`turn cancel` against the in-process server.

Proto: `channel_roundtrip.rs` gains `Inbound.control` round trip and an unknown
value decoded as the raw integer.

### 12.3 End to end (minikube, existing harness; `e2e/tests/turn_control.rs`)

Through the real `reference/channel-http` and the mock LLM's `CALL_TOOL:`
directive. Preconditions fail fast with the diagnostic if the cluster lacks the
fixture (no new overlay config is needed).
1. **Cancel a long tool turn.** `CALL_TOOL:http_get:{"path":"/delay/10"}` in a
   conversation; wait until a tool Job exists (baseline-relative `job_names()`);
   `POST /cancel` ⇒ `cancelled` ack; the message's SSE ends with `turn_cancelled`;
   the Job is reaped within a bounded poll; a follow-up message in the same
   conversation completes normally (history is not wedged). Positive control:
   the identical long tool turn without a cancel completes with the tool result.
2. **Two rapid messages run in order.** Message A (`CALL_TOOL:http_get:/delay/3`)
   then B (plain) posted back to back in one conversation: B's reply arrives
   after A's; `message` rows are user, assistant(+tool), user, assistant in that
   order; positive control: a message in a second conversation completes while A
   is still running.
3. **Cancel by another conversation's user is refused** (`nothing_to_cancel`)
   and the running turn survives; then the owner cancels.
4. **Operator verbs:** `kubeclaw-admin turn list` shows the running turn,
   `turn cancel <id>` ends it with `turn_cancelled`.

Not run by implementers (compile-only); the controller runs them at the gate.
Unit and integration cover everything else.

### 12.4 Mutation checks

Atomic mutate/test/restore (mktemp backup, green baseline, sha-changed check,
`cp` restore, `touch`, one test filter per cargo invocation); every one is a
PAIR (green unmutated, red mutated), recorded in the task report. The required
set:

1. **Two turns in one conversation run concurrently**: `enter` skips the busy
   check (always `Running`) ⇒ the ordering unit test and the integration
   ordering test fail.
2. **Cancel by a different principal honoured**: drop the owner equality in
   `cancel_for_owner` (running arm) ⇒ the authority tests fail.
3. Same, queued arm: drop the owner equality in the queue drain ⇒ the queued
   cancel test (Y's survival) fails.
4. **`OutboundEnd` sent twice on a cancel/complete race**: the interrupted path
   also falls through to the normal End ⇒ the counting-sink race test fails.
5. **Synthetic results skipped on cancel**: remove the `reconcile` call ⇒ the
   mid-tool cancel test and the cleanup-ordering test fail.
6. **Scheduler awaits a busy slot**: `try_start` replaced by a waiting `enter`
   ⇒ the deferral test (the second schedule must still fire; a 10 s hang guard
   inside the test) fails.
7. **Quota charged for a cancelled queued message**: insert an `llm_turn`
   `check_and_consume` at the `Queued` arm ⇒ the quota test fails (the bucket
   moved).
8. **Dedup recorded at enqueue**: insert `mark_inbound_seen` at the `Queued`
   arm ⇒ the simulated-restart replay test fails (the replay is dropped).
9. **Cancelled queued key not recorded** (R5): remove the record in the
   `Denied::Cancelled` arm ⇒ the replay-after-cancel assertion fails.
10. **Unknown control treated as NONE** ⇒ the unknown-control test fails.
11. **`cancel_covered` true for every scheme** ⇒ the signed-channel tests fail.
12. **Sequencer disabled** (`wait_turn` returns immediately) ⇒ the gate unit test
    fails.
13. **Deadline ignored** (`max_turn` replaced by a huge value) ⇒ the deadline test
    fails within its 30 s hang guard.
14. **Slot released only on the success path** (guard `Drop` made a no-op) ⇒
    the panic and cancel tests fail.
15. **`begin_end` does not honour a recorded cancel** (always `Natural`) ⇒ the
    race test fails.
16. **Anonymous owner ignores `native_identity`** ⇒ the anonymous isolation
    tests fail.
17. **MCP cancel guard never armed** ⇒ the wiremock `notifications/cancelled`
    test fails.
18. **Schedule advanced before the busy check** (advance runs, then `try_start`)
    ⇒ the deferral test fails (`next_fire_at` moved).
19. **Queue cap off by one** (`>=` → `>`) ⇒ the overflow tests fail.
20. **In-memory duplicate check removed** ⇒ the dedup-while-queued test fails.
21. **`admin:turns` constant wrong** ⇒ the admin grant tests fail.
22. **Start not emitted at accept** (R2) ⇒ the integration test asserting
    Start-before-End in arrival order for a queued message fails.
23. **Per-owner queue cap removed** ⇒ the fairness unit and integration tests fail.

## 13. Accepted risks (continue PROJECT-STATE §4 numbering; highest today is 168)

169. **Ordering and the queue are in memory and single-replica.** Two
     coordinator replicas would each hold their own slots, so two turns of one
     conversation could run at once and a CANCEL or admin cancel only reaches the
     replica that holds the turn. `deploy/base/coordinator.yaml` stays at
     `replicas: 1` and INSTALL says scaling the coordinator breaks the guarantee.
170. **CANCEL is refused on every verified channel scheme.** `oidc_jwt`,
     `matrix_event` and `signed_webhook` authenticate identity (and for two of them
     the text) but not `control`; honouring it would let a captured signed message
     be replayed as a cancel. On those channels only the admin route cancels, until
     a per-scheme binding exists.
171. **Cancellation is cooperative toward the outside world.** Dropping a tool
     future deletes the Job and drops capability HTTP, and a best-effort MCP
     `notifications/cancelled` is sent, but a capability or tool may ignore it, and
     a side effect already in flight (an upload, a purchase) may still complete. The
     model sees only the synthetic "interrupted" result. Tools with side effects
     must be idempotent or compensating; the capability author guide says so.
172. **A dropped in-flight INSERT can commit after cleanup reads.** The body is
     dropped mid-query; sqlx finishes the already-sent statement server-side. If
     the interrupted statement is the assistant row or a tool row and it commits
     after `reconcile` has read, an unanswered `tool_use` could remain (the
     follow-up #18 wedge). The window is the cleanup's first read after the drop;
     no mitigation beyond idempotent reconcile. Conversely a dropped in-flight tool
     row that commits after the synthetic row's `INSERT .. WHERE NOT EXISTS`
     snapshot yields a second `tool_result` for one id (the API rejects it); that
     window is one statement wide. Reconcile closes only the assistant rows THIS turn
     persisted (tracked in `run_turn`), so a slot-less scheduled turn timing out never
     writes results for a concurrent user turn's `tool_use`s.
     Scoping by the trail narrows one thing: an assistant INSERT dropped in flight that
     commits server-side is recorded in NO trail (the id is only known when the INSERT
     returns), so neither cleanup closes it; the next turn's start closes it (§14 C4,
     `close_orphan_tool_uses`), so the wedge lasts at most until that next turn begins.
     A panic path closes the turn's own rows too (§14 C3).
173. **A schedule can be starved by a continuously busy conversation.** A
     deferred schedule is retried every 5 s with no cap, and a freed slot goes to
     the next queued message first. A conversation that is always busy never lets
     its schedule fire; the operator sees the single deferral line and can cancel
     the turn or the schedule.
174. **Queued messages are lost from memory on restart.** They run again only
     if the adapter replays unacknowledged messages (D4). An adapter without
     replay loses them silently; this is the same loss as a crash before the turn
     starts today, now for up to 8 more messages per conversation.
175. **A cancelled turn's gateway tokens live a little longer.** The live-turn
     guard drops after cleanup and `on_turn_post` (bounded by the 10 s hook
     budget), so a cancelled turn's delegation token can still be used by a
     straggling workload until then; the Job deletion has already been issued, so
     the window is the Job's termination grace.
176. **The deadline is one global value.** No per-conversation, per-channel or
     per-tool deadline, and `on_turn_post` keeps its own 10 s budget and holds the
     slot for it. A turn that needs more than the deadline is the G5b use case.
177. **Arrival order is guaranteed per session only.** The sequencer orders one
     session's `Inbound`s; an adapter that reconnects mid-burst can interleave the
     old and new session's tasks. A slow verification (a broker verify call, up to
     10 s) delays later messages of the same session from being accepted
     (head-of-line); verification still runs in parallel. PREPARE is bounded at
     30 s (§14 C6): a stuck verifier or database call delays the session by at
     most that, then the message is refused `turn_setup_failed`.
178. **Cancelling a running scheduled turn does not stop the schedule.** A
     scheduled turn's owner is the schedule's principal, so that principal's CANCEL
     in the conversation (or an admin cancel) stops the running turn, but the
     schedule's next occurrence still fires. A schedule fire does not queue, so
     there is no queued fire to cancel. To stop the schedule itself use G2's
     `cancel_schedule`.
179. **`OutboundStart` no longer means "the turn is running".** It is emitted at
     accept time (R2); a queued message's Start can precede its first token by the
     whole queue wait. Adapters that start a typing indicator at Start should
     expect that.

180. **The per-owner queue cap is only as strong as the owner's identity.** One owner holds at most 4 of a
     conversation's 8 queue slots, so one member cannot lock the others out of a busy conversation. On a
     `none` channel the adapter's claimed identity decides who the owner is, and an adapter (or a user the
     adapter lets mint many native identities, all anonymous) that presents many identities can still fill all
     8; a group of linked principals can too. The cap bounds accidents and a single abusive member, not a
     hostile adapter.

181. **A queued message dies with the credential that admitted it, but a plain
     disconnect does not.** Revoking, rotating or deleting a channel credential only
     ends the read loop; messages already queued are re-checked at dequeue and end
     `session_revoked` (no quota, no hooks, key not recorded). A plain disconnect (a
     network blip) leaves the credential current, so queued messages still run and their
     replies buffer for redelivery. The re-check precedes `run_turn` only: a credential
     revoked after it lets that one turn finish (bounded by the deadline), as a revoke
     during any running turn always has.

## 14. Plan-time corrections

(Final-fix wave, from the whole-branch review; each supersedes any earlier section it contradicts.)

C1. **Queued messages vs a revoked credential (risk 181).** Dequeue (§4.2 step 10) re-checks
    the admitting session's credential hash; failure ⇒ `OutboundEnd` `session_revoked` with the
    fixed text `the channel credential that sent this message was revoked`.
C2. **CANCEL deduplication (ruling).** A CANCEL with a NON-EMPTY `idempotency_key` is deduplicated
    like any `Inbound`: the key is recorded when the cancel is applied, and a replay has no effect
    and gets exactly one reply, `nothing_to_cancel` (chosen over repeating the original ack: the
    coordinator does not remember the original outcome, and "this delivery cancelled nothing" is
    true and byte-identical to every other no-op cancel, so it is no oracle). An EMPTY key is not
    deduplicated (today's behaviour). Reason: an adapter's at-least-once replay of a delivered cancel
    must not cancel the owner's NEXT turn. `reference/channel-http` `POST /cancel` sends a fresh key
    per cancel. This supersedes D7/R4 wherever they say a CANCEL is "never deduplicated".
C3. **A body panic reconciles the turn's own rows.** `run_turn` wraps the body race in
    `catch_unwind`; on a panic it runs `reconcile_unanswered_tool_uses` for the rows in its
    `TurnTrail` (the panic-path twin of §4.4 step 1), then `resume_unwind`s, so the channel's
    recovery handler still logs and sends its generic End. An orphan `tool_use` can therefore no
    longer wedge the conversation after a panic. `on_turn_post` does not run after a panic
    (unchanged).
C4. **Orphan `tool_use` heal at turn start (risk 172 defence).** `load_context` did NOT pair an
    unanswered `tool_use` (and cannot synthesise rows: render and compaction are index/id aligned
    with stored rows). A dropped assistant INSERT that commits after the cleanup read is in no
    `TurnTrail`, so neither cleanup path closes it. `run_turn_body` therefore calls
    `close_orphan_tool_uses` BEFORE appending the turn's user message: any assistant row in the
    loaded history with an unanswered `tool_use` belongs to a dead turn (the slot guarantees no
    other turn runs on the conversation), so it is closed with the persisted synthetic
    `tool_result` (idempotent `reconcile_unanswered_tool_uses`, `warn` log). Best-effort: a failure
    is logged and the turn proceeds as before. This is persisted (visible in history), not a
    load-time synthetic: the brief's "not persisted" was dropped for the alignment reason above.
C5. **Cancelled scheduled turns and `pending_delivery` (risk 178 finding).** Traced: a cancelled,
    timed-out or errored detached scheduled turn ends through `run_turn`'s one coded End, whose
    `RouteOutcome` `run_scheduled` already maps like any other End: `Delivered` clears
    `pending_delivery` on the spot, and a `Buffered` End clears it when the redelivery hook sees it
    reach the channel (`clear_pending_delivery_by_last_turn_id`). So the schedule is NOT left
    suppressed by a cancel; no code change, and `origination.rs` now pins it (owner and admin
    cancel, a non-owner is refused, the schedule fires again). The one residual: a PANIC in a
    detached scheduled turn sends no End at all, so `pending_delivery` stays set (the result is
    genuinely undelivered); that is the pre-G5a behaviour and is left as is.
C6. **PREPARE is bounded (risk 177 head-of-line).** `handle_inbound_body` wraps `prepare` in
    `tokio::time::timeout(TurnControl::prepare_timeout())`, default `DEFAULT_PREPARE_TIMEOUT` = 30 s (above
    the broker verify call's own 10 s client timeout plus the database round trips around it). On expiry the
    message is refused `turn_setup_failed` with the fixed text `setting up this turn took too long`, releases
    its ordering slot, and the session's later messages proceed. Not configurable in production (tests use
    `TurnControl::with_prepare_timeout`). The cancelled future drops any in-flight verifier call.

**Amendment (2026-10-14, forgejo issue #25): typed identity refusal codes.** Steps 2 and 4 above no longer answer every
verification failure `turn_setup_failed`. `verify_inbound` returns a typed `VerifyError`, mapped per scheme to three codes:
`identity_expired` (OIDC token past `exp`+leeway), `identity_invalid` (bad signature/issuer/audience/claims, unknown `kid` after a
refetch, rejected signed webhook or Matrix event, unknown/unlinked or DISABLED user, a `signed_payload` on a `none` channel, an
invalid attested fingerprint; disabled is folded in on purpose so the wire never reveals account status) and `identity_unavailable`
(operator side: no verifier configured, JWKS / broker-verify failure or timeout, identity lookup failure, scheme lookup failure,
dedupe-store failure; fixed text `identity verification is temporarily unavailable; try again later`). `turn_setup_failed` remains
for conversation-store failures and the C6 PREPARE timeout. The cause is still logged at `error` for operators; wire texts stay
short, generic and never contain token contents. Codes are listed for adapters in `docs/channel-adapter-guide.md`.
