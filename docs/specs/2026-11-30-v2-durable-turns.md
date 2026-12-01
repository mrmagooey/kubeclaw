# v2 durable turns and restart recovery

Status: approved r3 (auto-develop; coherent at round 3; r1 and r2 concerns applied). Cycle 8 of the 2026-11-29 architectural-review programme (integration branch
`programme/arch-review`).

> **Superseded in part by `docs/specs/2026-12-01-v2-turn-resume.md`.** T7 (a `running` row always ends `interrupted`), T10 ("the firing is
> still not re-run") and T11 ("NEVER re-runs them") are narrowed there: a running row with a valid resume record and within bounds is
> continued under its own turn id after a restart; every other row keeps the behaviour below. Startup recovery now claims every foreign
> row regardless of its lease, and the scheduler waits for it (T9 and T15 otherwise stand). Statements below that running turns are
> "never resumed" or "not re-run" describe the behaviour before that spec.

## 1. Request

User, verbatim: "Deliver all the architectural fixes using auto-develop, then fix all the docs, then sequentially fix the
partial and absent status scenarios". Finding addressed: "coordinator hard-singleton / in-memory turn queue and mid-turn
restart loss with no end frame".

Constraints: existing patterns (the `agent_run` lease and recovery, the `channel_outbound` durable End, `supervise` loops,
`SKIP LOCKED` claims), least privilege, content-free metrics, every operator env var in INSTALL, YAGNI. Multi-replica
coordinators are NOT in scope (section 2 lists every other per-process state); this cycle must not make them harder.

## 2. Facts (base `5bd4041d`)

- Turns start from four call sites of `run_turn_inner`: inbound (`channel/mod.rs` `run_accepted` -> `run_turn`), scheduled
  (`schedule/mod.rs` `run_turn(.., Some(payload))`), task follow-up and grouped task follow-up (`task/delivery.rs`). Agent
  runs and delegation are separate loops (already leased and resumable, migrations 0076/0077).
- `TurnControl` (`turn/control.rs`): one running turn per `(channel_instance, conversation_ref)`, FIFO queue of 8 per key
  and 4 per owner, in memory ("a restart empties it", risk 169).
- Inbound: at admission only `inbound_seen (channel_instance_id, dedupe_key)` is written; the text and attachment refs of a
  queued turn live in the `handle_inbound` task; the user `message` row is written later inside `run_turn_body`. A crash
  loses a queued message while its key stays recorded, so the adapter's replay is answered `duplicate_delivery`.
- A running turn cut by any restart sends NO `OutboundEnd`; the adapter's Start is orphaned. The only healing is lazy:
  the next turn of that conversation closes unanswered `tool_use` rows (`close_orphan_tool_uses`).
- Graceful shutdown: queued waiters get a coded End and `release_seen`; new inbounds are refused; running turns are cut at
  exit with no End (`server/serve.rs` drain comment).
- Scheduler advances `next_fire_at` before the turn: "a crash between this line and run_turn completing loses that one
  firing. Accepted."
- Task follow-ups are durable until `inject_result`; a crash after it leaves the task `delivered` and the model's reply
  to it is lost.
- `channel_outbound` (0049) stores the End of a turn for `acks` instances and resends it on attach; other instances buffer
  the last 256 frames in memory.
- No `turn` table exists; `message` rows carry no turn id.

## 3. Decision log

| # | Question | Options | Chosen | Why | Conf. |
|---|---|---|---|---|---|
| T1 | Scope | (a) durable turn record + restart recovery for all four `run_turn` sources, single replica kept; (b) a DB-driven scheduler replacing `TurnControl` (multi-replica-capable); (c) only an End for interrupted turns | (a) | Closes every loss the finding names (queue, mid-turn, no End) with existing patterns; (b) changes ordering, caps and cancellation semantics for a multi-replica goal the finding does not require and other per-process state still blocks; (c) leaves queued messages lost | high |
| T2 | Record | (a) new table `turn` (migration `0091_turn.sql`); (b) columns on `message`; (c) reuse `channel_outbound` | (a): `id uuid PRIMARY KEY` (= the turn id, reused on recovery), `kind` (`inbound`, `scheduled`, `task_result`, `task_group_result`), `channel_instance_id`, `conversation_ref`, `principal_id` (FK, `ON DELETE CASCADE`), `conversation_id` (nullable, FK cascade, set when known), `source_ref text` (schedule id, task id or group id), `payload jsonb` (inbound only, T3), `state` (`queued`, `running`, `ended`), `end_reason` (null, `completed`, `failed`, `cancelled`, `interrupted`, `expired`, `released`), `end_routed_at` (null until the End of a recovered or drained row has been handed to the End path), `owner_instance uuid`, `lease_until`, `created_at`, `started_at`, `ended_at`. Indexes `turn_unfinished_lease` (partial `WHERE state <> 'ended'`, on `lease_until`) and `turn_unfinished_slot` (partial, on `(channel_instance_id, conversation_ref, created_at)`) | A turn is its own entity; `message` has no turn id and `channel_outbound` holds Ends only | high |
| T3 | Inbound durability | (a) insert the `turn` row in the SAME transaction as the `inbound_seen` record; (b) persist the user `message` row at admission | (a), precisely: one store function `admit_inbound_turn(tx, ..)` does `INSERT INTO inbound_seen .. ON CONFLICT DO NOTHING` and inserts the `turn` row ONLY if the key was newly recorded (or unconditionally when the inbound has no idempotency key, which today skips `record_seen`); it replaces `record_seen` at the two call sites that carry a turn, the immediate (`Running`) and the queued path (the other `record_seen` call sites — controls, retractions and similar non-turn inbounds — are unchanged and write no row), so #171's order (recorded before the queued Start) is unchanged; the row starts `running` on the immediate path and `queued` on the queued path. Payload = every field of `Accepted` that is data (`owner`, `principal`, `idem`, `text`, `attachments`, `weak_sender`, `direct`, `native_identity`, `conversation_kind`, `native_message_id`, `claim`) plus the admitting credential's `verified_hash`; nothing session-bound. EVERY `release_seen` site (credential revoked, relink needed, group refused, shutdown, pre-turn failures) ends the row `released` in the same store call, and every pre-turn failure of `run_accepted` on the immediate path (no key release there) ends the row `failed`, so a released key can never be recovered and run twice. `/secret` messages are intercepted before admission and never reach `payload`. The user `message` row is still written where it is today | Recorded key and durable payload are one fact; hooks and history unchanged | high |
| T4 | Who schedules; row transitions | (a) `TurnControl` stays the in-process scheduler; rows mirror it; (b) the DB is the queue | (a): `queued -> running` written when the slot is granted (`started_at`, owner, lease); `running -> ended` written with an explicit reason at every exit of `run_turn_inner` (completed, failed, cancelled, timed out = `cancelled`, shutdown = `interrupted`). A drop guard covers only exits that set no reason (panic): it SPAWNS a best-effort `failed` write; if the process is exiting the write may be lost and the row stays `running`, which recovery then ends `interrupted` (the correct outcome). The row is never the only record: the existing End path still sends every End it sends today | Ordering, caps, cancellation and the deadline (from start) unchanged; no awaited I/O in `Drop` | high |
| T5 | Lease and self-reclaim | (a) owner + lease renewed by a loop; (b) startup only | (a): `owner_instance` = the existing per-process instance id; lease 60 s, renewed every 20 s by the registered `turn_lease` loop for this process's unfinished rows. Recovery claims lapsed rows with `FOR UPDATE SKIP LOCKED` and ALWAYS excludes `owner_instance = this process`: a live process never reclaims its own rows, even after a database outage longer than the lease (its turns end themselves through T4). One replica is assumed (T14), so lapsed rows of another owner are a dead process's | Recovery works without knowing it is a restart and cannot interrupt a live turn | high |
| T6 | Recovered QUEUED inbound rows (the only `queued` rows: T10 and T11 rows start `running`) | (a) run them through the same gates; (b) end them | (a): if `created_at` is within `KUBECLAW_TURN_RECOVERY_MAX_AGE_SECS` (default 900, `0..=86400`, `0` = never resume): the row is claimed (owner and lease set to this process) and run by a detached task that calls the SAME function as the waiter path after `waiter.wait()`: the dequeue gates (`verified_hash_still_current`, `owner_needs_relink` with the stored `weak_sender`, `group_refused_now` with the stored kind; all database-only) then `run_accepted`, factored out of `handle_inbound_body` into one function both paths call. It uses the process's shared outbound sink (`deps.outbound`, not rebuilt): before running, the recovered turn is bound to its instance with `bind_turn(<original turn id>, instance)` and its Start correlation is restored with `set_start_meta` from the payload's `native_message_id` (and the queued flag cleared), so its normal Start and End carry the original turn id and correlation; there is no session pin (the session died), so frames go to whichever session of the instance is attached, or are buffered (acks: stored) until one attaches. Attachment refs are validated exactly as `admit_input` does today. A failed gate ends the row `released`, releases the key and sends that gate's coded End, as the waiter path does. Admission uses a new `TurnControl::enter_recovered(key, owner)`: the per-key FIFO and its cap of 8 apply, the per-owner cap does not (they were admitted once); excess rows end `expired`. Startup recovery runs before the gRPC listener serves (T15), so recovered rows precede live inbounds of the same key; a row recovered later by the 30 s loop (only possible for a dead other owner) has no ordering guarantee against live inbounds (documented). Older than the max age: ended `expired` with the End of T7, text variant "This message was not started before a coordinator restart; send it again.", key kept | A queued turn has had no effects; the same gates mean recovery cannot bypass a revocation | medium |
| T7 | Recovered RUNNING rows | (a) mark `interrupted`, heal, End; (b) re-run | (a): per row, one transaction: `ended`/`interrupted`; `reconcile_unanswered_tool_uses` for its conversation (eager heal); the turn's `approval_request` rows still `pending` and not `parked` are cancelled with `Resolution::CoordinatorRestart` (at startup `sweep_on_start` has already done this for all rows; the per-turn cancel matters for the 30 s loop). Then the End is sent through a NEW sink method `RegistryOutboundSink::end_recovered(instance, turn_id, conversation_ref, error)` that binds the turn, records its conversation ref from the row and calls the existing `finish`, so the normal End path applies: `acks` instances get the End stored in `channel_outbound` and resent on attach; other instances get it in the in-memory buffer, sent on attach; a turn with no conversation row takes the existing no-conversation best-effort path. The End is `Error { code: "coordinator_restarted", message: "This turn was interrupted by a coordinator restart; it may have partly completed. Send it again if needed." }` (no proto change: the code is a string; the adapter guide's code table gains the row and says adapters render it). `end_routed_at` is set after `end_recovered` returns. Accepted loss window, documented: for a non-acks instance a second restart before an adapter attaches loses that End (non-acks delivery is best-effort by contract). Live-turn tokens, activity-hub buffers and budgets are in memory and gone; a recovered turn emits no activity Start | A turn may have run tools; re-running repeats side effects | high |
| T8 | Replay of a recorded key | (a) unchanged `duplicate_delivery`; (b) re-run | (a), documented in the adapter guide: the key's turn is durable and either runs (recovered, reusing its original turn id) or has ended with an End; an adapter may therefore receive an End (or a Start and End) for a turn id it did not bind in this session and must tolerate it (acks: the strict-binding rule already covers an unsolicited End; non-acks: render or drop it, never fail) | One answer per key | medium |
| T9 | Graceful shutdown | (a) cancel running turns with a shutdown cause and send the End during the drain; (b) leave them to the next process | (b): the drain is unchanged (queued waiters: coded End, key released, rows `released`; running turns are cut at exit as today), plus one step at the very end of `serve`, after the gRPC server has returned: `turn::release_leases(pool, this instance)` sets `lease_until = now()` on this process's unfinished rows, so the next process's startup recovery (T15) ends them `interrupted` and sends the End at once instead of after a lease. This relies on the Recreate strategy and one replica (the next process starts after this one exits). (a) was rejected: today a cancelled turn sends the ordinary `cancelled` End and `TurnControl::shutdown` deliberately leaves running turns alone; a shutdown cause would add a second End path and a race with the 5 s session grace | One End per turn, no new cancel semantics | high |
| T10 | Scheduled turns | | `prepare_fire` holds the conversation slot before the advance, so a scheduled turn is never queued: its `turn` row is inserted `running` (`source_ref` = schedule id). The advance of `next_fire_at`, `set_last_turn_id` (= the row id), `set_pending_delivery` and the `turn` insert are merged into ONE transaction (today separate calls). A crash after it: recovery ends the row `interrupted` with T7's End; the schedule's existing `pending_delivery` / `last_turn_id` redelivery treats that End as the turn's End. The firing is still not re-run, but it is no longer silent | Consistent redelivery state; honest about what is recovered | high |
| T11 | Task follow-ups | | `attempt` holds the slot before `lease_delivery` and runs at once, so follow-up rows are inserted `running` (`source_ref` = task or group id) right after the lease. Recovery only ends them `interrupted` with T7's End and NEVER re-runs them. Redelivery stays the delivery loop's: if the crash happened before `inject_result`, the task is still `pending` and its lease expires after `DELIVERY_LEASE_SECS`, and the loop runs a NEW follow-up turn (new turn id); if after, the task is `delivered` and the result is already history for the next turn. User-visible: an interrupted End for the old turn id, then possibly a new follow-up turn for the same task (documented) | No double run, no duplicate injection | high |
| T12 | Data governance | | `payload` is nulled in the SAME transaction that inserts the user `message` row (`persist_user_row`), or when the row ends, whichever comes first; so a turn that fails before its message row exists keeps no text after it ends and loses nothing while it can still run. Retention class `turn` deletes `ended` rows older than `KUBECLAW_RETENTION_TURN_DAYS` (default 30, `1..=3650`, `0` keeps) in the existing retention loop. Principal erase: FK cascade. Conversation erase and the user self-erasure paths delete that conversation's `turn` rows explicitly inside the existing erase core (`erase_core`), in its current lock order (conversation, then tasks, then turn rows) | Inbound text is never kept twice | high |
| T13 | Visibility | | Counter `kubeclaw_turns_recovered_total{outcome}` (`resumed`, `interrupted`, `expired`, `released`); gauge `kubeclaw_turn_rows_unfinished` sampled by the existing 15 s sampler with a bounded `count(*)` over the partial index; loops `turn_lease` and `turn_recovery` in the loop registry | Content-free, closed labels | high |
| T14 | Multi-replica | | Not supported; risk 169 reworded (the queue now survives restarts but slots are still per process); `replicas: 1` stays; INSTALL "After a restart" rewritten | Honest scope | high |
| T15 | Where recovery runs | | `serve` calls the recovery pass once AFTER the registry's outbound wiring and acks flags are loaded (`wire`, `load_acks_flags`), after the loop registry exists and `set_control`, and BEFORE the gRPC listener serves; thereafter the `turn_recovery` loop runs it every 30 s | Ends can be routed and stored; recovered turns precede new inbounds of the same key | high |
| T16 | Testing | | Unit: transitions, age rule, gate reuse. Store: `admit_inbound_turn` (new key, duplicate key, no key), claims with SKIP LOCKED and the self-owner exclusion, lease renewal, cascade and erase. Integration (cycle-7 W/S harness, two `Wiring`s on one database with distinct instance ids): a turn blocked in the fake LLM whose owner's lease lapses -> the second process ends it `interrupted`, heals the orphan `tool_use`, cancels its pending approval and routes the End (acks instance: stored and resent on attach; non-acks: delivered on attach); a queued inbound row is resumed with its original turn id and runs through the gates (and a revoked credential ends it `released` with the coded End); an old queued row ends `expired`; a scheduled row inserted with the advance survives and runs; a follow-up is not injected twice; every `release_seen` site ends the row `released`; the live process never reclaims its own rows after a simulated lease lapse; payload nulled with the message row; erase removes rows; after a graceful drain the next process ends the previous owner's running rows at startup without waiting a lease (released leases); scheduled and follow-up rows end `interrupted` and are never re-run, and a follow-up whose task is still `pending` is redelivered by the delivery loop with a new turn id; `enter_recovered` ignores the owner cap. e2e new `restart_recovery.rs` (shard 1): with the slow fake LLM, force-delete the coordinator pod (no drain) mid-turn and assert the channel-http fixture (non-acks) and an acks instance receive `coordinator_restarted` after reconnecting, and that a message queued behind it runs after the restart | Three levels | medium |

## 4. Design summary

A `turn` row mirrors every turn from admission to end. Admission writes it with the dedupe key (inbound) or with the
schedule advance (scheduled), so nothing accepted is held only in memory. `TurnControl` keeps scheduling. A lease loop keeps
the live process's rows fresh; a recovery pass at startup (before serving) and every 30 s claims lapsed rows: queued ones
are run, running ones are ended with an eager orphan heal and a `coordinator_restarted` End through the normal End path.
Graceful shutdown releases the process's leases so the next process sends that End at startup. Recovered queued turns pass the same gates as a dequeued waiter. No change to ordering, caps (except the owner-cap exemption for recovered rows), deadlines or turn internals.

## 5. Implementation notes

Carried from the round-3 review (binding):
- After `end_recovered` returns `Delivered` for a scheduled row, recovery calls `clear_pending_delivery_by_last_turn_id`
  itself (the redelivery hook fires only for buffered or stored Ends). When a scheduled row is ended `interrupted` and its End
  goes to a non-acks instance, `pending_delivery` is cleared too, so a lost in-memory End cannot wedge the schedule.
- `release_leases` runs after the `turn_lease` loop has stopped (or under a released flag), so no renewal re-extends a
  released lease; if `serve` returns early on a gRPC error the leases lapse after one lease (comment at the site).
- `enter_recovered` may return `Running` for an idle key; the recovered path handles both outcomes.
- The adapter guide states that a second Start for a turn id is possible (a recovered queued turn re-emits its Start).
- A turn with no conversation row takes the existing no-conversation path, which drops the End when no session is live.
- The drop-guard `failed` write is best-effort; recovery covers its loss.

(Filled during implementation: deviations, measured numbers.)

Implementation notes, plan task T2 (lifecycle):
- Payload: `turn::durable::InboundTurnPayload` (serde, plain fields; `Owner` is stored as `owner_principal` + `owner_anon_subject`, an
  `AttachmentRef` as `AttachmentPayload` because the proto type is not serde). `Accepted::to_payload(verified_hash)` and
  `Accepted::from_payload` live in `channel/mod.rs` (next to the private struct); a unit test round-trips every field.
- Admission: `admit_turn` (channel/mod.rs) wraps `admit_inbound_turn` in a transaction at the two turn-carrying sites. A turn id that is
  not a uuid (impossible in production; the id is `Uuid::new_v4()`) falls back to plain `record_seen`. An inbound with no key whose row
  insert fails still runs (it only loses durability; before the table it wrote nothing at all); with a key a failure fails closed as before.
- `queued -> running` is written just before `run_accepted` on the queued path, after the dequeue gates, not where the guard is
  granted: a gate that ends the message then ends a still-`queued` row `released` (T6 wording), and a crash during the gates leaves a row
  recovery can still run.
- `run_accepted`'s two pre-turn failure exits DO release the key on both paths (the spec text says the immediate path releases none).
  They use `release_inbound_turn` (row `released` + key freed in one transaction) when the message has a key, and end the row `failed`
  when it has none. A queued message cancelled while waiting ends its row `cancelled` (key stays recorded: R5). A panic in
  `handle_inbound_body` ends the row `failed` (this process would otherwise renew the lease of a row nobody runs).
- `run_turn_inner`: `TurnRowGuard` is created after the live-turn registration (a refused duplicate turn id must not end the live
  turn's row). The reason is written AFTER the End was sent (a crash in between is settled by recovery as `interrupted` rather than
  leaving a lost End behind a `completed` row): completed (normal), failed (error, refusal), cancelled (cancel and deadline). The guard's
  `Drop` spawns a best-effort `failed` write (panic, dropped future). The detached runners of scheduled turns and follow-ups end the row
  `failed` when they fail before the turn started it (no-op once ended).
- T12: `persist_user_row` already runs one transaction (`append_user_row`), so `append_user_row_for_turn` nulls the payload inside it
  (new store fn; `append_user_row` is unchanged). `conversation_id` is set right after `claim_or_load` (inbound) and at insertion
  (scheduled, follow-ups).
- T10: store gained `advance_next_fire_at_tx`, `set_last_turn_id_tx`, `set_pending_delivery_tx` (the pool versions delegate or stay);
  `prepare_fire` runs them plus `insert_running` in one transaction, `bind_turn` after the commit.
- T11: the follow-up row is inserted best-effort (a failure is logged, the follow-up still runs) right after `lease_delivery` /
  `lease_group`.
- `turn_lease`: `turn::durable::spawn_lease_loop` ends on the shutdown signal between renewals; `spawn_background_loops` now also
  returns its `JoinHandle`, which `serve` keeps (`_turn_lease_loop`) so T3 can await it before `release_leases`. First pass runs at once.
- Retention: class `turn` (after `agent_run`, before `blob`), `KUBECLAW_RETENTION_TURN_DAYS` default 30.
- Erase wiring was already done in T1 (`conversation.rs` calls `turn::delete_for_conversation` inside the erase transaction).
- Not done here (T3): recovery, `end_recovered`, `enter_recovered`, `release_leases` at shutdown, metrics.

Implementation notes, plan task T3 (recovery):
- Where: `server::serve` calls `turn::recovery::recover_pass` ONCE right after `spawn_background_loops` (so the loop registry exists; `build_wiring`
  already ran `wire`, `load_acks_flags` and `set_control`) and BEFORE the gRPC listener is built and bound, then starts the `turn_recovery` loop
  (`spawn_recovery_loop`, every 30 s, first pass one period after start). A failed startup pass is logged, not fatal (the loop retries).
- Shared function: `channel::run_dequeued(deps, sink, instance, turn_id, conversation_ref, Accepted, verified_hash, Grant) -> Dequeued`
  (the three gates, the failure Ends with `release_inbound_turn`, `mark_running`, `run_accepted`, and the cancelled/shutdown arms of the waiter
  path). The waiter path is `run_dequeued(.., waiter.wait().await)`; recovery goes through `channel::run_recovered_inbound`, which binds the turn,
  sets the Start meta and calls it. Recovery's `Running` admission passes `Ok(guard)`, a queued one waits on its `Waiter` first.
- Deviations: (1) `end_recovered` takes the proto `Error` (`WireError`) and returns `RouteOutcome`. (2) A never-attached non-acks instance had
  no registry entry, so `route` answered `UnknownInstance` and the End was lost at startup: `ConnectionRegistry::ensure_instance` (called by
  `end_recovered`) creates the empty entry so the End is buffered for the first attach. (3) The restored Start meta carries the payload's
  `native_message_id` but an EMPTY idempotency key (only the scoped hash is stored, never the raw key). (4) The eager heal and the per-turn
  approval cancel run in the claim transaction's window but the heal uses pool connections (`heal_orphan_tool_uses`, idempotent) and is skipped
  when a live turn of this process holds the conversation's slot (`TurnControl::key_busy`), because that turn's own `tool_use` may be unanswered;
  the next turn's lazy heal covers it. New store fn `approval_request::cancel_pending_for_turn`. (5) `RecoveryCounts` has `resumed`,
  `interrupted`, `expired`; `released` (a gate refused a resumed row) is decided later by the detached task and only reaches the metric.
  `Busy`/`Duplicate` from `enter_recovered` end the row `expired`; `Shutdown` leaves it. (6) `end_routed_at` stays null only when the End found
  no instance (`UnknownInstance`, which `ensure_instance` makes unreachable); a no-conversation `Dropped` End still counts as routed.
  (7) The sampler `sample_once` also counts unfinished turn rows (failure name `turn_rows`).
- T9: `serve` ends with `shutdown_agents`, then awaits the `turn_lease` handle (3 s cap), then `release_leases`. An early return (a gRPC error)
  skips it and the rows lapse after one lease.
- Tests: `tests/turn_recovery.rs` (a-h, j) and `tests/turn_recovery_serve.rs` (i, T15: a dead owner's row is ended before the listener serves).

Review-fix notes (after the first code and spec reviews):
- e2e coverage: `e2e/tests/restart_recovery.rs` covers the acks path only (channel-http is the only driven adapter and always declares
  acks); there is no non-acks fixture, so the non-acks buffer-and-send path is covered by the integration tests (`turn_recovery.rs`).
  The e2e simulates a real crash: the coordinator CONTAINER is SIGKILLed in place (`docker kill` on the node, via `minikube ssh`); a
  `kubectl delete pod --force` is not a crash (kubelet SIGTERMs the container and the coordinator drains).
- NUL scrubbing: every string of the payload is scrubbed (jsonb cannot hold U+0000), and so are the `conversation_ref` and `source_ref`
  columns of a row (`durable::scrub_str`), consistently with the payload.
- Recovery batching: each claimed row is settled in its own savepoint of the claim transaction; a row whose writes fail is rolled back
  alone, logged by id (content-free) and retried by the next pass, so one poison row never rolls back or blocks the batch. The startup
  pass is bounded by a 30 s timeout (a timeout logs a warning; the loop retries).
- Heal after commit: the eager `tool_use` heal runs AFTER the claim transaction commits (no row locks held across it) and HOLDS the
  conversation's slot (`TurnControl::try_start`, a synthetic turn id): a live turn that started meanwhile makes the heal skip (the next
  turn's lazy heal covers it), so it can never be handed a synthetic result for its own in-flight `tool_use`. Supersedes deviation (4)
  of the T3 notes (`key_busy` check inside the transaction).
- Admission: a failing turn-row INSERT (with or without a key) runs in a savepoint of the admission transaction (`AdmitOutcome::KeyOnly`):
  the key stays recorded, the turn runs without a durable record and the log says "turn row insert failed; running without a durable
  record". A failure of the dedupe step itself still fails closed.
- Scheduled firing fails closed on a row-insert error: the advance, `last_turn_id`, `pending_delivery` and the row are one transaction,
  so nothing advances and the next tick retries it (no LLM cost, because the turn never started).
- Recovered detached runs are neither tracked nor drained at shutdown: in-flight turns (recovered or not) are cut at exit (T9) and
  their rows are settled by the next process.
- `turn_unfinished_slot` was dropped from migration `0091` (no query used it); `turn_ended_retention` is on `(ended_at, id)`.
- A duplicate-turn-id refusal in `run_turn_inner` deliberately does NOT end the row: the row of that id belongs to the live turn.
- End of cycle: full e2e gate 171/171 files, 937 passed (including `restart_recovery`, a real container kill). Late fix e9856e64: the 30 s startup timeout no longer cancels `recover_pass` (spawned task, bounded wait). e2e runs on a cluster that applied an earlier draft of 0091 need that migration reset (the table and its `_sqlx_migrations` row), because 0091 was edited before release.
