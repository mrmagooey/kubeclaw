# v2 turn resume across restarts

Status: approved r3 (auto-develop; coherent at round 3). Phase 3 scenario 3 ("long-running autonomy across restarts") of the 2026-11-29
architectural-review programme (integration branch `programme/arch-review`). Branch `feat/turn-resume`. Extends
`docs/specs/2026-11-30-v2-durable-turns.md` (cited as "DT"); the agent-run precedent is `docs/specs/2026-11-24-v2-agent-run-transcripts.md`.

## 1. Request

User, verbatim: "Deliver all the architectural fixes using auto-develop, then fix all the docs, then sequentially fix the partial and
absent status scenarios". Scenario: "Long-running autonomy across restarts" (`docs/scenario-gaps.md`, partial): "a running turn,
scheduled firing or follow-up ends `interrupted` and is not re-run ... no checkpointing inside a turn."

Constraints: no outward-facing action; existing patterns (agent-run resume, the `turn` lease, `supervise` loops); content-free rows and
metrics; every operator env var in INSTALL; the store crate owns all SQL; YAGNI. The row must become `present`.

## 2. Scope

In: a `running` turn of all four kinds (inbound, scheduled, task follow-up, task-group follow-up) whose process died is continued from its
durable transcript under the SAME turn id after a restart; the one scheduled firing that crashed before its prompt was stored is re-run;
bounds, refusal gates, metric, docs, tests.

Out: multi-replica HA (the slots, live-turn registry, delegation-token budget counter, scheduler and job reconciler stay per process;
risks 111, 169, 203, 284, 285, 292); a schedule misfire policy (a schedule missed while down still fires once late, occurrences
collapsed); a shutdown drain (SIGTERM keeps today's sequence); re-running tools; resuming a turn found by the periodic 30 s pass.

## 3. Facts the design rests on (verified in the tree)

- `turn` rows (`crates/store/migrations/0091_turn.sql`, `crates/store/src/turn.rs`): `kind` inbound|scheduled|task_result|
  task_group_result; lease 60 s renewed every 20 s (`turn::durable::spawn_lease_loop`); `claim_lapsed` (lapsed, never own);
  `insert_running`; `take_over`; `end`. `turn.payload` is nulled in the transaction of `append_user_row_for_turn`
  (`crates/store/src/conversation.rs`).
- Within a turn the transcript is already durable per step: the assistant row (with its `tool_use` blocks) is committed by
  `persist_assistant_row` BEFORE tools dispatch; one `tool` row per call after it settles (`crates/coordinator/src/turn/body.rs`,
  `run_turn_body`). The user row is stored by `persist_user_row` (`turn/mod.rs`) after `admit_input`, the hooks and `first_turn`; a
  follow-up's synthetic pair is stored by `inject_task_followups` -> `persist_followup` -> `store::task::inject_result` /
  `store::task_group::inject_group_results`.
- Today `recover_pass` (`turn/recovery.rs`) ends every claimed `running` row `interrupted` (End `coordinator_restarted`), resumes only
  `queued` inbound rows through `channel::run_recovered_inbound`; `serve` (`server/serve.rs`) runs it once with a 30 s bounded wait AFTER
  `spawn_background_loops` has already started the scheduler.
- `schedule::run_scheduler` (`schedule/mod.rs`) ticks every 5 s: `scheduler_tick` = `fire_due_schedules` then `task::task_tick`
  (`task/mod.rs`: `agent_pass`, `sweep`, `deliver_pending` (`task/delivery.rs`), Job reconcile and reap, warm and volume sweeps); its
  `wake_notified` arm also runs `agent_pass`. There is no separate delivery loop.
- `prepare_fire` holds the slot, then advances `next_fire_at`, sets `last_turn_id`, `pending_delivery` and `insert_running` in one
  transaction; `run_scheduled_detached` ends the row `failed` on error. `run_followup` ends the row `failed` when it fails before the turn.
- Agent-run resume text: `RESUME_ORPHAN_TEXT` in `turn/agent/run.rs`.
- Tombstoning a retracted message EMPTIES the row in place and sets `message.retracted_at` (`tombstone_row`); it never deletes it.
- The activity stream (`activity/event.rs`) has no resume event kind today; a channel instance has no "enabled" flag (only existence).

## 4. Decision table (effective set)

"Orig" is the id in the approved decision log (r1 rows, replaced by r2 and r3 rows; A24 was dropped in r3).

| # | Orig | Decision |
|---|---|---|
| R1 | A1 | The scenario closes by resuming running turns from their durable transcript, not by multi-replica HA (a separate, larger change recorded as a known limit). |
| R2 | A2, A27 | Resume continues the turn's model loop from the stored history (no re-run from scratch, no tool re-run), driven by the state machine of 10.2 keyed on the rows after `input_last_id`. |
| R3 | A3 | All four turn kinds resume. |
| R4 | A6', A6'' | A `resume` JSONB on the turn row, phase `pre_input` (scheduled only, written in the fire transaction) or `input` (all kinds, written in the transaction that commits the input). No message text, no hook output. Migration `0093`. |
| R5 | A22'' | Resume happens only in the startup pass, which claims EVERY non-own unfinished row regardless of lease. Two phases; the scheduler (and with it `task_tick`) starts only after phase 1. The periodic pass is unchanged: lapsed `running` rows end `interrupted`. |
| R6 | A7', A7'' | Re-admission per kind (section 9): no `admit_input`, no `llm_turn` quota charge; a failing gate ends the row `interrupted`. `enter_recovered` Busy or Duplicate also ends it `interrupted`, outcome `refused`. |
| R7 | A4', A4'' | The resume path closes the turn's own dangling `tool_use`s itself, before the body's `close_orphan_tool_uses`, with the texts of 10.3; the approval-waiting text is chosen from the turn's `approval_request` rows. |
| R8 | A20'' | The in-memory loop state is recomputed or accepted as lost as listed in 10.4. |
| R9 | A21 | A covered (reply-guard) turn is not resumed: it ends `interrupted`. Evaluated at resume time (10.1). |
| R10 | A8' | The same turn id continues: `bind_turn` and `set_start_meta` as `run_recovered_inbound` does, Start re-emitted, a best-effort `turn.resumed` activity event. |
| R11 | A9 | Approvals pending at the crash stay cancelled (`sweep_on_start` / `cancel_pending_for_turn`, resolution `coordinator_restart`); the call is closed, the model may ask again. |
| R12 | A10'' | No drain. A shutdown flag gates exactly three groups of row writes (section 11) so rows stay `running` for the next process. No grace-period change. |
| R13 | A11' | Iteration and tool-call numbering continue from counters derived from the history; the wall-clock turn deadline restarts at each resume. |
| R14 | A12 | The resumed turn registers afresh in the live-turn registry and mints new delegation tokens; old tokens are dead with the old process. |
| R15 | A13 | Resumed model calls are recorded and usage-budget-checked as normal (`source` turn); no extra check at resume beyond the loop's. |
| R16 | A5' | `KUBECLAW_TURN_MAX_RESUMES` default 3 (`0..=10`, `0` = today's behaviour); `KUBECLAW_TURN_RESUME_MAX_AGE_SECS` default 3600 (`60..=86400`), measured from `lease_until`. Each restart that resumes a turn consumes one resume. |
| R17 | A16, A22 | Safety nets (8.3): no `user` row after `input_last_id` (all kinds), `last_turn_id` for scheduled rows, the named tasks and schedule not cancelled or refused, no recorded user cancel. Any failure ends the row `interrupted` with today's End; the reason is in logs and the metric. |
| R18 | A23'' | A shared helper clears a schedule's `pending_delivery` after a resumed scheduled turn's End by the rule of `recovery::send_end` (section 12). |
| R19 | A25 | Erasure and retention are unaffected: `resume` lives on the `turn` row (class `turn`, FK cascades) and holds no content. |
| R20 | A17, A26 | Metric `kubeclaw_turn_resumes_total{kind,outcome}`, outcomes `resumed|too_old|exhausted|refused|not_resumable|advanced|failed`. |
| R21 | A14, A15 | Misfire policy and multi-replica are out of scope and documented as remaining limits. |
| R22 | A18', A19' | Tests at three levels (section 18); docs list (section 17). |

## 5. Data model (migration `0093_turn_resume.sql`)

```sql
ALTER TABLE turn
  ADD COLUMN resume JSONB,
  ADD COLUMN resume_count INT NOT NULL DEFAULT 0 CHECK (resume_count >= 0);
```

No index (rows are read by id or by the existing unfinished-lease index). `resume` is NULL until written; ended rows keep it until
retention deletes the row. `resume_count` counts takeovers for resume.

`resume` (serde type `kubeclaw_store::turn::ResumeRecord`, `v` = 1; unknown `v` or a parse failure = not resumable). Every string is
NUL-scrubbed like the payload.

| Field | Type | Meaning |
|---|---|---|
| `v` | int | schema version, 1 |
| `phase` | `pre_input` \| `input` | `pre_input`: nothing committed yet (scheduled fire tx only); `input`: the turn's input is committed |
| `schedule_id` | uuid, scheduled | the schedule (also in `source_ref`) |
| `task_ids` | uuid[], follow-ups | the injected tasks, in injection order |
| `group_id` | uuid, group follow-up | the task group |
| `input_last_id` | i64, phase `input` | the last `message` row id of the input commit: the user row, or the last injected row of a follow-up |
| `user_message_id` | i64, inbound and scheduled `input` | the user row; absent for follow-ups |
| `direct` | bool | `TurnOrigin.direct` |
| `conversation_kind` | i32, inbound | for `group_refused_now` |
| `native_identity` | string, inbound | for the user row's origin |
| `native_message_id` | string, inbound | storable id or absent; restores the Start correlation |
| `owner_anon_subject` | string, inbound | the `Owner` of the slot admission (the owner principal is the row's `principal_id`) |
| `weak_sender` | string, inbound | for `owner_needs_relink` |
| `started_via` | string | `TurnContext.started_via`, if any |

Not stored: message text, hook output, attachment refs (derived from `message_attachment` of the input row), counters (derived from the
history), `covered` (evaluated at resume time, 10.1; the r3 log listed it as a stored field, but the reply plan is resolved after the
input commit, so a stored value would need a second write for no gain).

## 6. Write points

All three run in the transaction that makes the input durable, through one store function
`turn::merge_resume(conn, turn_id, &ResumePatch) -> bool` (`UPDATE turn SET resume = COALESCE(resume, '{}') || $2 WHERE id = $1 AND state
= 'running'`; no row = nothing, as `null_payload` today). A turn id with no row (tests) changes nothing.

1. Fire tx, scheduled (`schedule/mod.rs` `prepare_fire`): `insert_running` gains `NewTurn.resume` and writes `{v:1, phase:
   "pre_input", schedule_id}` in the same insert (the advance, `last_turn_id`, `pending_delivery` and the row are already one tx).
2. `append_user_row_for_turn(pool, row, turn: Option<TurnLink>)` (inbound and scheduled; `TurnLink { id, kind: Inbound | Scheduled }`
   replaces the bare `Option<Uuid>`): after the insert and before the commit it merges `{phase: "input", input_last_id: id,
   user_message_id: id}` and, for inbound, the origin fields copied in the same tx from the row's own `payload` (`direct`,
   `conversation_kind`, `native_identity`, `native_message_id`, `owner_anon_subject`, `weak_sender`; the payload is read `FOR UPDATE`
   just before it is nulled). A scheduled row keeps its `schedule_id` (merge). `started_via` is merged for kinds that have it.
3. `store::task::inject_result(.., turn: Option<TurnLink>)` and `store::task_group::inject_group_results(.., turn)` merge `{phase:
   "input", input_last_id: <last inserted id>, task_ids, group_id}` after the message inserts and the flips, before the commit. An
   `AlreadyHandled` outcome returns before the merge (nothing written). `persist_followup` passes the turn id.

A crash before the commit leaves no `input` record: inbound and follow-up rows then behave as today (`interrupted`; a still-`pending`
follow-up task is redelivered by the delivery loop as a new turn). A crash after it leaves a complete record.

## 7. Startup recovery and loop gating

New store function `claim_all_foreign_unfinished(conn, self_owner, limit)`: as `claim_lapsed` without the lease predicate (`state <>
'ended' AND owner_instance <> $1`, `ORDER BY created_at, id`, `FOR UPDATE SKIP LOCKED`). Single replica plus Recreate means any other
owner is dead at startup. The startup limit is 1000 rows (a row beyond it is settled by the periodic pass, `interrupted`).
`recover_pass(rec)` keeps its lapsed-only behaviour (the periodic loop and the two-`Wiring` tests); a new `recover_startup(rec, signal)`
uses the claim-all variant and the resume decisions. `CoordinatorConfig` gets a `#[doc(hidden)] startup_claim_all: bool` (default true,
no env var; tests that run two `Wiring`s on one database set it false so `serve` keeps the lapsed-only claim).

Exact order in `server::serve` (`server/serve.rs`):

1. Create the gate `Phase1Gate` (a cloneable `tokio::sync::watch<bool>` pair: `fire()`, `wait()`).
2. `spawn_background_loops(&wiring, &shutdown, gate.clone())`: `turn_lease` and every loop unrelated to turns start as now. The
   scheduler is split: `run_scheduler(deps, gate)` still registers its `supervise::guarded("scheduler")` loop when CALLED, and inside
   its closure awaits `select!{ gate.wait(), shutdown }` before the first tick. Because `scheduler_tick` runs `task::task_tick`
   (`agent_pass`, `sweep`, `deliver_pending`, reconcile, reap, warm and volume sweeps) and the `wake_notified` arm runs `agent_pass`,
   gating `run_scheduler` gates all of them; there is no separate delivery loop. `agent_pass` and the sweeps are delayed by at most
   the phase 1 time (cap 30 s).
3. Build `Recovery`; spawn the phase 1 task: `recover_startup(&rec, Phase1Signal)`. `Phase1Signal` is a clone of the gate whose `Drop`
   fires the gate, and the function also fires it explicitly at the end of phase 1, so the gate fires on EVERY exit of phase 1: success, an
   error return, or a panic (unwinding drops the signal).
4. `serve` waits `tokio::time::timeout(30 s, gate.wait())`. On the cap it logs WARN ("startup turn recovery phase 1 still running
   after 30 s; starting the scheduler and serving") and fires the gate itself; the phase 1 task is never cancelled and continues.
5. Spawn the `turn_recovery` loop, then the admin and blob listeners and the channel gRPC listener, as today (they stay after phase 1,
   so a resumed or recovered row precedes live inbounds of its key). The metrics and workload-gateway listeners are already up before
   recovery today and carry no turn admission; unchanged.

Phase 1 (database only, fast): claim all foreign rows in one transaction; per row, in a savepoint (a failing row is rolled back alone,
logged by id, left for the periodic pass): decide (section 8); `running` + resume: `take_over_for_resume(conn, id, me, LEASE, max)` sets
owner, lease and `resume_count + 1`; any other outcome ends the row (`interrupted`, or `expired` for old queued rows as today) and
cancels its pending approvals; `queued` inbound rows as today. After the commit, admit every taken-over row to `TurnControl` in
claim order through `enter_recovered(key, Admission{ turn_id: row id, owner, idempotency_key: None })`, so each reserves its
slot (`Running`) before the gate fires; a queued inbound row keeps its `Waiting::Queued` behind. Then the gate fires.

Phase 2 (background, as today): the eager heal of interrupted rows (holding the slot via `try_start`; a key already reserved by a
resumed row skips the heal, which the resumed body's own close replaces), the coded End sends, `set_end_routed`, scheduled
`pending_delivery` clearing, and the detached resumed bodies (`spawn_resume_run`, panic caught, row `failed` unless shutting down).

## 8. Decision procedure

### 8.1 Inputs

`decide(row, resume: Option<ResumeRecord>, facts, cfg, now) -> Resume | Interrupt(outcome)` is a pure function over facts gathered by
phase 1 (a short sequence of single-statement reads; a read error is `failed`, the row ends `interrupted`). Only startup-pass `running`
rows are decided; a periodic-pass `running` row ends `interrupted` without a metric label.

### 8.2 Order of checks (first failing check decides)

| # | Check | Outcome label |
|---|---|---|
| 1 | `KUBECLAW_TURN_MAX_RESUMES = 0`: skip every resume step; the pass is today's | `exhausted` |
| 2 | `resume` NULL, unparsable, or unknown `v` (inbound crash before input commit; follow-up before injection) | `not_resumable` |
| 3 | `now - lease_until > KUBECLAW_TURN_RESUME_MAX_AGE_SECS` | `too_old` |
| 4 | `resume_count >= KUBECLAW_TURN_MAX_RESUMES` | `exhausted` |
| 5 | the conversation is unknown (`turn.conversation_id`, else by `(instance, ref)`) | `refused` |
| 6 | a user cancel of this turn is recorded (`audit::turn_was_cancelled`) | `refused` |
| 7 | the per-kind gates of section 9 | `refused` |
| 8 | the safety nets of 8.3 | `advanced` or `refused` |
| 9 | input phase: the input row is absent or retracted (`retracted_at` set), or the rows after `input_last_id` do not form the sequence of 10.2 | `not_resumable` |
| 10 | all passed: take over, admit | `resumed` |

`resumed` counts the takeover. A later body-entry refusal (covered turn, a mandatory hook refusing now, an attachment gone) ends the turn
`interrupted` and counts again under `refused`, `not_resumable` or `failed`, as `released` counts after `resumed` today.

### 8.3 Safety nets

All kinds, phase `input`: no `role = 'user'` row with an id above `input_last_id` in the conversation (`advanced`). Scheduled, both
phases: `schedule.last_turn_id` still equals this turn id (a later fire means the occurrence is stale;
`refused`). Follow-ups: every id in `task_ids` still exists with `delivery_status = 'delivered'` (not `refused` or `undeliverable`) and,
for a group, the group is `delivered`; the schedule row for scheduled turns exists with no `cancelled_at` and no `failed_reason`. The
check "task delivery state points at this turn" of the r2 draft is dropped (it cannot be verified: the injection flips the task to
`delivered` without naming a turn).

### 8.4 Matrix: kind x phase

| Kind | `pre_input` | `input` |
|---|---|---|
| inbound | (no record) `not_resumable`: payload still present, today's `interrupted` | gates 9.1, nets, then resume |
| scheduled | gates 9.2 and `last_turn_id` net, then resume FROM SCRATCH (10.5) | gates 9.2, nets, then resume |
| task_result / task_group_result | (no record) `not_resumable`: the task is still `pending`, the delivery loop redelivers it as a new turn | gates 9.3, nets, then resume |

## 9. Per-kind re-admission (no `admit_input`, no quota charge)

The usage-budget check runs as the loop's normal check before each model call (R15).

1. Inbound: principal active (`rbac::user_is_active`); `device::owner_needs_relink(pool, instance, weak_sender)` is false (the existing
   identity-link check; no new lookup); `group_refused_now(pool, instance, conversation_kind)` is false (`channel/mod.rs`); the channel
   instance exists (`registry::channel_instance_exists`). The verified-credential hash is NOT re-checked for a running turn: a rotation
   must not kill mid-flight work (decided; `verified_hash_still_current` is not called).
2. Scheduled: the schedule row exists, not cancelled, no `failed_reason`; principal active; channel instance exists; the fresh
   `authorize(Invoke, "schedule:<id>")` of `prepare_fire` allows it. `prepare_fire`'s quota consume, slot, advance and
   `mark_schedule_failed` are NOT done: a deny refuses the resume only; the next due fire marks the schedule failed as today.
3. Follow-up: principal active; channel instance exists; the tasks (and group) of 8.3; the delivery authorization of
   `task::delivery_resources` for the first task still allows it.

A failed gate ends the row `interrupted` with the End of section 13; `RouteOutcome` handling is as for any recovered End.

## 10. Resume body entry

### 10.1 Entry

`turn::run_resumed_turn(deps, ctx, plan)` calls `run_turn_inner` with a `Resume` entry instead of the fresh inputs; the lifecycle around
the body (live registration, `TurnRowGuard`, activity, cancel race, End, row end, `on_turn_post`) is unchanged, and the deadline is
`now + max_turn`. `ctx` is rebuilt from the row and the record (principal, instance, ref, conversation, `TurnKind`, `origin.direct`,
`native_identity`, `native_message_id`, `started_via`). `run_turn_body` takes the resume branch:

1. `send_start` again (Start re-emitted), the activity entry opens and a `turn.resumed` event (new `EventBody::TurnResumed`, payload
   `{resume_count}`, same visibility rules as `turn.started`) is emitted best effort.
2. A load-only `admit_input_resumed`: the principal-active check, the blobs bound to the input row through `message_attachment`
   (no ownership claim, no quota, no `llm_turn` consume), `owned_blobs`, `names` (from the row's `kubeclaw_attachment` blocks) and
   `resolved` (inline bytes), and the pending-attachment registration.
3. The presence indicator; the resume close of 10.3 in place of `close_orphan_tool_uses`; `inject_task_followups` is SKIPPED (already
   committed), `guard_authz` is a fresh default memo, `seeded_rich` is empty.
4. The visible tool list, `on_attachment` hooks and `on_turn_pre` hooks are RE-RUN against the stored input (A20''); `reply_hooks_in_scope`
   is evaluated: a covered turn ends `interrupted` (R9, `not_resumable`).
5. NOT repeated: `persist_user_row`. `current_message_id` = `user_message_id`; `hook_mark` = `input_last_id`; `load_context` as usual.
6. The loop starts at `iteration = A`, `calls_so_far = C` (10.2) and runs unchanged.

### 10.2 State machine (keyed on the raw rows after `input_last_id`)

A new store query `conversation::messages_after(pool, conversation, after_id)` returns the raw `message` rows with `id > after_id` in id
order (not `load_context`: a compaction summary could hide them). The rows must form `(assistant, tool*)*` where every `tool` row
answers a `tool_use` of the assistant row before it; anything else (a `tool` row first, two assistant rows with an unanswered
`tool_use` between, an unknown role, a `tool` row for an unknown id) is inconsistent: `not_resumable`.

| State | Rows after the input | Action |
|---|---|---|
| (1) | none | first iteration (`A = 0`, `C = 0`) |
| (2) | the last row is an assistant row WITHOUT `tool_use` (the reply was stored, the End may not have been sent) | no LLM call: finish through the resumed body's normal finishing path (`finish_turn`, then `run_turn_inner`'s `send_end`, not `sink.end_recovered`, which carries only a `WireError`). The text is the row's text; in summary reply mode `message.delivered_summary` when set, else the row text. |
| (3) | the last assistant row has `tool_use` and some or all `tool` rows are missing | close the missing ones (10.3), then the next model call |
| (4) | the last batch is fully answered | the next model call |

Counters: `A` = number of assistant rows after the input (the next batch is `A + 1`); `C` = the total number of `tool_use` blocks in them.
If `A >= MAX_TURN_ITERATIONS` the loop's own bail ("exceeded the maximum") ends the turn as today. Accepted risks of state 2: a duplicate
End if the crash fell between the End and `store::end` (the adapter dedupes by `turn_id`); `on_turn_post` runs after the resent End (a second
time if it had already run), and not at all when the row had already ended `completed` (as today).

### 10.3 Dangling calls (closed by the resume path itself, in `tool_use` order, one `INSERT .. WHERE NOT EXISTS` each)

- Default, verbatim: `The coordinator restarted while this tool call was in progress; it may or may not have completed. Check before repeating it.`
- A call whose `tool_use` id has an `approval_request` row of this turn (`turn_id`) cancelled with resolution `coordinator_restart`
  (swept at start or by `cancel_pending_for_turn`), verbatim: `This tool call was waiting for approval when the coordinator restarted; it did not run.`

Both are erroring `tool_result` blocks (`tool_result_block(id, text, true)`). Documented caveats: in a parallel batch a call that completed
but whose row had not settled is reported "may or may not have completed"; a background tool's start may have happened.

### 10.4 Recompute and loss (A20'')

Recomputed: `user_message` (text extracted from the stored user row, attachment reference blocks handled; none for follow-ups), `first_turn`
(no message row before the input), attachments (load-only), `on_attachment` and `on_turn_pre` hook output (re-run; any `retain` text is
DISCARDED, never written; duplicate `authz_audit` rows from a re-run guard denial accepted), `owned_blobs`/`resolved`/`names`, tool policy
and profile (re-evaluated now), reply plan. Lost: `turn_rich` produced by tools before the restart (links and images are not re-attached to
the final reply), a task follow-up's seeded result attachments, `final_text` and interim texts before the restart (a narrated End holds only
post-resume text), `TurnTrail` failures and notices, the approval refusal memory (the model may re-ask a refused approval). Costs: paid
attachment hooks (transcription, OCR) run again per resume; retrieval output may differ; a mandatory hook failing now ends the turn
`interrupted` after tools already ran.

### 10.5 Scheduled `pre_input`

The row exists, the prompt was not stored. Resume re-reads the prompt from the schedule row: a schedule edited during downtime resumes with
the NEW prompt (a cancelled or failed one is refused by 9.2). It runs the body FROM SCRATCH (`user_message = payload`, no attachments) with
the quota consume of `admit_input` skipped (the fire already charged `schedule_fire`, and nothing was committed); the usual `persist_user_row`
then writes the input (phase `input`). This closes the one-shot loss window (a one-shot's occurrence is already consumed).

### 10.6 Resume of an interrupted resume

A resumed turn that crashes again resumes again from its newer rows (each restart consumes one resume; `resume_count` is the bound).

## 11. Shutdown flag

`TurnControl::shutdown()` (called at the signal by the task in `serve`) already records `shut_down`; a new `TurnControl::is_shut_down()`
exposes it. While it is true exactly these row writes are skipped, so the rows stay `running` with their leases released by
`release_leases` and the next process resumes them:

1. `TurnRowGuard::drop`'s spawned `failed` write (the guard takes the `TurnControl` handle).
2. The `Ending::Finished(Err)` row write in `run_turn_inner` (`row_guard.end(Failed)`).
3. The `end_row(.., Failed)` calls in `run_scheduled_detached` and `run_followup`.

A turn that completes normally during the drain window ends `completed` as today; cancel and timeout row writes are not gated. The End
frames of a failing turn are still sent as today (a turn that errors during the drain can show an error End before a later resume).

## 12. Scheduled pending_delivery helper

`recovery::settle_scheduled_pending(deps, sink, turn_id, instance, outcome)` is the condition now inline in `recovery::send_end` extracted
as a function: clear `pending_delivery` (`schedule::clear_pending_delivery_by_last_turn_id`) when the End was `Delivered` OR the instance
is not `acks` (acks instances: the existing `last_turn_id` redelivery hook clears it). `send_end` and the resumed scheduled runner both call
it; `run_scheduled`'s own rule is untouched.

## 13. End texts

Unchanged: a turn not resumed or refused gets `coordinator_restarted` with `INTERRUPTED_MESSAGE` ("This turn was interrupted by a
coordinator restart; it may have partly completed. Send it again if needed."); a queued row too old keeps `EXPIRED_MESSAGE`. The reason
(`too_old`, `exhausted`, `refused`, ...) is in the log and the metric only. A resumed turn that ends normally sends its ordinary End. A
resumed body refusal is a typed `ResumeRefused { outcome }` error mapped to the same coded End and the row reason `interrupted`.

## 14. Configuration

| Variable | Default | Range | Meaning |
|---|---|---|---|
| `KUBECLAW_TURN_MAX_RESUMES` | 3 | `0..=10` | resumes per turn; `0` = today's behaviour (every running row ends `interrupted`) |
| `KUBECLAW_TURN_RESUME_MAX_AGE_SECS` | 3600 | `60..=86400` | a `running` row whose `lease_until` is older than this at startup ends `interrupted` (after a graceful exit `lease_until` is the shutdown time, after a crash the last renewal) |

Digits only; anything else aborts startup (the `parse_bounded_seconds` family in `config.rs`). Both go in the known-variable list and
INSTALL's env reference (the `docs_env_reference` test).

## 15. Metric

`kubeclaw_turn_resumes_total{kind,outcome}` (counter, registered with zero series): `kind` the four `TurnKind` strings, `outcome`
`resumed|too_old|exhausted|refused|not_resumable|advanced|failed`. `failed` is a database error while deciding or taking over, or a body
entry error before any model call. `kubeclaw_turns_recovered_total` keeps its meaning (`resumed` = a queued inbound turn was run again;
`interrupted` counts every `running` row ended by recovery, whatever the resume label). No principal, text or ids as labels.

## 16. Adapter-visible behaviour (`docs/channel-adapter-guide.md`)

- A resumed turn re-emits its Start for the same `turn_id` (the guide already allows a second Start for a recovered queued turn): a second
  Start for a `turn_id` that already rendered chunks resets that turn's render. The End then carries the text of the post-resume part
  (narration before the crash is not repeated). Its Start carries the original `native_message_id` and an empty `idempotency_key`
  (inbound only); scheduled and follow-up turns carry no meta.
- Push-style channels (a chat room, Signal) show the reply with no resend by the user. Request/response adapters whose client request ended
  with the old process receive the End unsolicited (as for any recovered turn): "no need to send it again" holds only for push-style channels.
- `coordinator_restarted` now means: the turn was not resumed (too old, resumes exhausted, a gate refused it, covered turn, resume
  disabled) or a resumed turn was refused at entry. The code table row and the "After a coordinator restart" list are updated.
- The "Deadline" paragraph: the deadline restarts at each resume, so a turn runs at most `KUBECLAW_TURN_MAX_RESUMES + 1` times, each up to
  `KUBECLAW_TURN_MAX_SECONDS`; a resumed turn's End is `turn_timed_out` against its current run.
- The activity stream gains `turn.resumed` (`docs/ADMIN-API.md` event table, `docs/specs/2026-11-27-v2-activity.md` reference); consumers
  must ignore unknown kinds (the viewer in the out-of-tree UI is not re-verified here).

## 17. Docs to update (T4)

- `docs/INSTALL.md`: "High availability and restarts" (what survives: running turns now resume under their own id; what does not: tools in
  flight, pre-restart narration and tool attachments), "Operating turn control" ("Durable turns", "After a restart"), the env reference rows
  for the two variables, the Metrics table row, the Upgrading note for migration `0093`, the guidance to set `KUBECLAW_TURN_MAX_RESUMES=0`
  when tools are not idempotent (as for `KUBECLAW_AGENT_RUN_MAX_RESUMES`).
- `docs/channel-adapter-guide.md`: section 3 "Delivery guarantees" and section 10 as in 16; the `coordinator_restarted` row.
- `docs/scenario-gaps.md`: the "Long-running autonomy across restarts" row to `present` (limits: one replica, tools not re-run, a repeated
  side effect is possible, no misfire policy); the restart sentence of scenario row 3.
- `docs/PROJECT-STATE.md`: a "Turn resume" entry and risks 411 onwards (section 19); `CHANGELOG.md` (migration `0093`, two variables, the metric,
  the behaviour change with a release note, `turn.resumed`); `docs/DOC-TESTS.md` entries for the new tests; `docs/specs/2026-11-30-v2-durable-turns.md`
  gets a one-line pointer where T7, T9, T10 and T11 are superseded.

## 18. Tests

Unit: `decide` (every row of 8.2 and 8.4), the state machine over row sequences (states 1 to 4, inconsistent sequences), dangling-text choice,
`ResumeRecord` serde and NUL scrub, config bounds, the gate (fires on success, error, panic and the cap).

Store (`crates/store/tests`): migration columns and default; `merge_resume` (merge, no row, ended row); `claim_all_foreign_unfinished` (ignores
the lease, excludes own, `SKIP LOCKED`, order); `take_over_for_resume` increments; `append_user_row_for_turn`, `inject_result` and
`inject_group_results` write the record in their transaction (and write nothing on `AlreadyHandled` or rollback); `messages_after`;
cascade and erase.

Coordinator integration (`crates/coordinator/tests/turn_resume.rs`, two `Wiring`s with `startup_claim_all`): the crash-phase matrix: before the
input commit (`interrupted`); right after it; after an assistant row before tools; with a dangling tool (the text, the tool not re-run); a
fully answered batch; a pending approval (the approval text); mid parallel batch; state 2 (no LLM call, End resent, summary mode uses
`delivered_summary`); follow-up before and after injection (the task not injected twice, the model replies); scheduled `pre_input` (edited
prompt used, cancelled and failed refused, one-shot not lost, no quota double charge); scheduled `input`; `pending_delivery` cleared after a
resumed End (acks and non-acks); conversation advanced; `last_turn_id` mismatch; repeated crashes hitting `MAX_RESUMES`; `MAX_RESUMES=0` equals
today; too old; revocation, relink, group refusal and cancel during downtime; recorded user cancel; covered turn not resumed; input retracted;
attachment turn (hooks re-run, retained text discarded, no quota); `enter_recovered` Busy ends `interrupted`/`refused`; the periodic pass never
resumes; the shutdown flag leaves rows `running` at each of its three gates and a normal completion still ends `completed`; the scheduler does
not tick before phase 1 and starts after a phase 1 error, panic and the 30 s cap (test hook delaying phase 1); metrics.

e2e (`e2e/tests/restart_recovery.rs`, a real cluster, fake LLM, capability-echo `sleep`): (1) SIGKILL of the coordinator container during a
multi-step turn (the model calls `echo__sleep`, the kill lands mid-tool) -> after the restart the reply arrives on the SAME turn id and its
text carries the "may or may not have completed" result; the queued message behind it still runs after it; (2) `kubectl rollout restart
deployment/coordinator` (SIGTERM) during such a turn -> resumed on the new pod. The existing killed-turn assertion (`coordinator_restarted`
for the running turn) is replaced by (1): the fake LLM's `DELAY_MS` hold cannot be reused (the resumed request repeats it); no fake-llm change
is needed because the held step is the tool. Full e2e tier (a migration changed).

## 19. Residual risks

1. A resumed model may repeat a side effect it chooses to repeat, and a dangling call may or may not have run (parallel batch and background
   start caveats). Set `KUBECLAW_TURN_MAX_RESUMES=0` when tools are not idempotent. Every deploy that stops a running turn uses one resume.
2. Lost on resume: tool attachments and links produced before the restart, narration before the restart, a follow-up's seeded result
   attachments, the approval refusal memory (a refused approval may be re-asked).
3. Re-run hooks: paid `on_attachment` hooks run again per resume, retrieval output may differ, a mandatory hook failing now ends the turn
   `interrupted` after tools ran, duplicate guard-denial audit rows.
4. A covered (reply-guard) turn is never resumed. A turn covered at start whose guard was removed during downtime resumes uncovered (its held
   text was never stored or sent).
5. State 2: a duplicate End when the crash fell between the End and `store::end`; `on_turn_post` repeated or skipped as in 10.2.
6. The 30 s cap: if phase 1 has not reserved every resumable key when the cap fires, the scheduler starts and a new fire or inbound can take a
   slot first; that row's resume is then refused by the nets (`advanced`, `refused`) or `enter_recovered` Busy and ends `interrupted` (safe).
7. Stale owner: a VM freeze or database gap longer than one lease with the process alive can leave a stale owner writing while the periodic
   pass ends its rows `interrupted` (store `end` stays unfenced; fencing was dropped, single replica plus Recreate). Residual double-write window.
8. A turn that errors during the SIGTERM drain keeps its row `running` and may show an error End before a later resumed reply.
9. A schedule edited during downtime resumes a `pre_input` turn with the new prompt.
10. One coordinator replica remains (risks 111, 169); no misfire policy; a crash loop consumes resumes then ends `interrupted`.

## 20. Supersedes (DT)

DT T7 (running rows always end `interrupted`), T10 ("the firing is still not re-run") and T11 ("NEVER re-runs them") are narrowed: a row
with a valid resume record and within bounds resumes; everything else keeps DT behaviour. DT T9 and T15 (release leases, recovery before the
listener) stand; startup recovery now claims every foreign row (R5) and gates the scheduler.

## Amendment (coordinator, before implementation)

- **No `turn.resumed` activity event.** R10's best-effort event, the `EventBody::TurnResumed` variant (section 10.1 step 1) and the
  ADMIN-API / activity-spec event-table change (section 17) are dropped: a new event kind widens a documented table consumed by the
  separate approval UI for a best-effort signal. A resumed turn is visible through the re-emitted Start, an INFO log line
  `turn resumed after a coordinator restart` (turn id, kind, resume_count) and `kubeclaw_turn_resumes_total{outcome="resumed"}`.

## Errata (review fixes)

- **Runs start before the heal and the End sends (sections 7 to 9).** Phase 2 of `recover_startup` (and the periodic pass) calls
  `start_runs` right after the gate fires, BEFORE `heal_interrupted` and `send_settled`. An admitted run already holds its slot and its row is
  taken over; a panic or error in the heal or an End send used to drop the spawns and leave those rows `running` for the process's life
  (`renew_leases` renews every unfinished row of the process, and the claims skip own rows). `heal_interrupted` skips a busy key, so a
  conversation with a run to start is healed lazily by that run's body.
- **Claims are batched.** The startup claim (limit 1000) and the periodic claim (limit 100) run in batches of 50 rows, one transaction per
  batch, so `FOR UPDATE` is not held across the decisions of up to 1000 rows. Each batch commits and its runs are admitted
  (`enter_recovered`) at once, in `created_at` order across batches; a row whose savepoint failed is left out of the later batches of the same
  pass. The gate fires once, after the last batch is admitted (or at the 30 s cap, unchanged).
- **Release on failure.** When the over-cap `end`, `settle_refused_row` (admission refusal) or `end_resume_refused` (body-entry refusal) fails
  after the takeover committed, the row is parked best-effort under the nil owner with `lease_until = now()` (`store::release_for_reclaim`), so
  the next periodic pass claims it (`claim_lapsed`) and ends it `interrupted` with the coded End.
- **Orphan sweep.** Each periodic pass lists the `running` rows this process owns that started more than one lease ago and that
  `TurnControl` does not know (`is_live`); a row seen so at two consecutive passes (and still not live right before the write) ends
  `interrupted`. This is the backstop for every path that leaves an owned row without a turn (a lost end write, a failed release). The
  coded End is sent only for a row recovery took over (`resume_count > 0`: a takeover whose run never started); any other orphan is a normal
  turn whose reply and End already went out live, so it is ended and healed and gets NO End (a second one would be spurious, and on an
  `acks` instance a second `channel_outbound` row for the same turn). The listing leaves the live turns out in SQL (`id <> ALL(live)`), before
  its limit of 100. It is skipped while the process drains (rows then stay `running` on purpose).
- **The periodic pass waits for the startup pass.** When the 30 s cap fires the gate while phase 1 still batches, `serve` starts the loop;
  until `recover_startup` has returned (success, error or panic) a periodic pass returns at once, so it cannot claim a foreign `running` row the
  startup pass has not reached and end it `interrupted` instead of resuming it.
- **State 2 does not resend a routed End (section 10.2).** `resend_reply` first checks `turn.end_routed_at` and the existence of a
  `channel_outbound` row for the turn (any state); when either holds the body sends nothing and ends the row `completed` (the resend worker owns
  a stored End). `run_turn` records `end_routed_at` (best effort, logged on error) right after the End of a completed turn was Delivered or
  Buffered by the sink, before the row's end write, so a crash between the two is skipped on resume. Remaining duplicate window, documented
  in risk 5: a crash between the sink's send and that one-statement write, and an `acks` End that was acked (its row deleted) while the
  `end_routed_at` write itself failed, cannot be told from a missing End and are sent once more. (`end_routed_at` is otherwise read only by
  this check and by tests; recovery sets it with `set_end_routed`, which never overwrites.)
- **Approval rows match by time (section 10.3).** A cancelled approval row matches a dangling call only when its `created_at` is not before the
  dangling assistant row's `created_at`; a row cancelled by an earlier restart of the same turn no longer makes a later identical call "did not
  run".
- **Inbound record without `conversation_kind` is not resumable.** `InboundTurnPayload.conversation_kind` is not optional, so a stored inbound
  record always carries it; one without is damaged and ends `interrupted` with outcome `not_resumable` instead of being read as a direct chat by
  the group gate. A user-row write that finds no `running` row to record the resume state on logs a warning (the turn then has no resume record).
- **R14 corrected: an old token is NOT dead (scenario review S3-1, cycle SR5).** The row above claimed "old tokens are dead with the old process". That held
  only while a cut turn's id never became live again. A resumed turn registers under the SAME id, the signing key ring is loaded from a file (it survives a
  restart) and a Job or capability pod outlives the coordinator, so a turn-mode delegation token minted before the restart passed the gateway's liveness
  check again and its calls landed in a turn that no longer waited for them. Fix: every re-execution of a turn row under the same id (a resume takeover, a
  scheduled `pre_input` re-run, a young queued re-run) bumps `turn.execution` (migration 0098; `take_over` and `take_over_for_resume`), recovery announces
  that epoch to `LiveTurns` (`expect_epoch`) before the run starts, the registration stores it, every turn-mode token minted afterwards carries it as the
  claim `epoch` (omitted when 0; the shape rule now lets a turn-mode token carry an `epoch`, which is the execution epoch there and not a service
  principal's `token_epoch`), and the gateway's liveness check (`LiveTurns::is_live_at`) refuses a token whose epoch differs from the live one
  (`turn_ended`, 401). `resume_count` could not serve: it moves only on a takeover for resume and is bounded by `KUBECLAW_TURN_MAX_RESUMES`. Child tokens a
  capability derives from a parent token inherit its epoch. New residual (risk 478): the per-turn nested-call counter and the agent-slot counter live in
  `LiveTurns` and start from zero at each re-execution, so one turn can spend up to `KUBECLAW_TURN_MAX_RESUMES + 1` times the cap.
- **Startup claim retried (S3-2).** The startup claim is retried up to 3 times (waits of 1 s, 2 s and 4 s) when a claim transaction fails or a row was left by
  a failed per-row step, before `startup_done` is released; a failed fact read in `decide` leaves the row as it is (it is not ended `interrupted`) for the retry.
  The periodic pass never resumes, so a row the startup pass leaves ends `interrupted` there.
- **Panic of a resumed turn (S3-3).** The panic arm of `spawn_resume_run` ends the row `failed` (unless draining), sends the generic error End
  (`turn_error`, "internal error", as `handle_inbound` does) and settles a scheduled row's pending delivery.
- **A routed End is respected by the settle path (S3-4).** `settle_row` ends a `running` row whose `end_routed_at` is set, or that has a
  `channel_outbound` row, as `completed` and sends no coded End.
- **Drain refusals (S3-6).** During the drain only a non-refusal failure leaves the row `running`; a refusal (`is_refusal` and the guard-withhold errors)
  ends it `failed` as outside the drain.
- **Inbound pre-input window (S3-5, documented, not changed).** An inbound turn cut while its attachment hooks, speech-to-text or `on_turn_pre` run (before
  its user row is stored) has no resume record and is not resumed; the user must send the message again. Re-running it from the payload would repeat the
  paid transcription and hook spend.
