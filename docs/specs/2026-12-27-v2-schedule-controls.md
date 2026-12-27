# v2 schedule controls: who can schedule, what a fired prompt says, how many, and how deep a chain may go

Status: design. Paths are relative to the repository root. It changes where `kubeclaw/schedule_turn` is offered (only to a turn a person started), what a fired schedule's prompt reads as (a fixed frame says it was written earlier by the assistant), how many active schedules one principal may hold (32, counted inside the creating transaction), a core-authored note the user reads when a schedule is created, and the chain limit, which now also bounds a Job start and a capability task start. It touches `crates/coordinator/src/schedule/` (the tool, the fire path), `crates/coordinator/src/turn/` (the built-in's offer rule, a per-turn buffer of core notes, the End), `crates/coordinator/src/turn/resume.rs`, `crates/coordinator/src/task/` (`background.rs`, `create.rs`), `crates/store/src/schedule.rs`, the fake model (`reference/fake-llm`) and the docs. It adds no migration, no environment variable (the existing `KUBECLAW_AGENT_MAX_CHAIN_DEPTH` is reused), no RBAC rule, no network rule, no chart value and no wire message. It builds on `docs/specs/2026-10-05-v2-schedule-lifecycle.md` (the schedule tools and cancel), `docs/specs/2026-11-23-v2-subagent-hardening.md` (the chain limit) and `docs/specs/2026-12-27-v2-speaker-labels-and-summaries.md` (labels, and the rule that rows the system writes carry no sender).

## 1. Context and request

A schedule is a prompt the model writes now and the system runs later, as the user, with the user's grants. A review of the shipped controls found five holes:

- **Any turn may create a schedule.** `kubeclaw/schedule_turn` is offered in every turn that is granted it, including a scheduled turn, a task follow-up turn and a turn a capability started. A scheduled turn can therefore schedule its own successor, and text a tool returned to a follow-up turn can end as a standing job that fires with no person present, for as long as the schedule lives.
- **A fired prompt reads as the user's own words.** The stored prompt is a bare string, stored as the user row of the fired turn and exempt from speaker labels. The model that reads it has no way to tell "the user asked this just now" from "an earlier turn of mine wrote this, possibly under the influence of something a tool returned". Re-authorization at fire time bounds what the turn may do; it does not bound what the payload says.
- **A creation is silent.** The user sees nothing when a schedule is made. A schedule made under a prompt injection is invisible until it fires.
- **There is no count limit.** Creation is rate-limited by a quota bucket and nothing else, so a single principal can hold an unbounded number of live schedules.
- **The chain limit covers one link only.** `KUBECLAW_AGENT_MAX_CHAIN_DEPTH` is checked by a background `start_agent`. A follow-up turn that starts another tool Job, or a capability task through a tool result, is not counted, so a result that steers the model into another start can chain without a person in the loop. Each task already records its depth; nothing reads it for these two starts.

The work, in four parts:

- **Who (W):** `kubeclaw/schedule_turn` is offered, and accepted, only when a person is present in the turn, by the one existing rule.
- **What it says (F):** the fired prompt gets a fixed frame in front of it, in the stored row and in a resumed turn.
- **How many, and told (C and N):** at most 32 active schedules per principal, decided in the creating transaction; the user is told of each creation by a core-authored line that carries no model text.
- **How deep (D):** a Job start and a capability task start are refused past the chain limit, before any quota or slot is spent.

Not part of this change: section 9.

## 2. Facts the design rests on (verified in the tree)

- **The tool.** `schedule/mod.rs` `handle_schedule_turn(pool, ctx, arguments)` checks the `schedule_create` quota first, parses `payload` and the trigger, validates the trigger, calls `kubeclaw_store::schedule::create_schedule(pool, principal, instance, conversation_ref, payload, trigger)` and then `grant_schedule_invoke` in a second transaction, and returns `{"schedule_id": ...}`. The principal, instance and conversation come from the turn context, never from the arguments. `ScheduleTurnBuiltin` holds the pool only and has no `offered_in` override, so it takes the trait default (`true`, `turn/tools.rs`). `create_schedule` has one production caller (`handle_schedule_turn`); thirty call sites in tests and fixtures.
- **Who gets built-ins.** `visible_tool_list` (`turn/tools.rs`) offers a built-in when `offered_in(ctx)` is true and the tool is granted. A subagent run never gets a built-in (`effective_tools` drops every `ToolSource::Builtin`). `turn::agent::user_present(ctx)` is the one existing rule for "a person is here": an `Inbound` turn that no capability started (`started_via` is `None`), or an agent run whose flag is set. Scheduled and task-result turns are never present.
- **The fire.** `schedule/fire.rs` `start_turn` builds `ScheduledRun { payload: row.payload.clone(), .. }`; `schedule/mod.rs` `run_scheduled` calls `run_turn(deps, ctx, Some(payload), ..)`, and the turn stores that text as the user row. A turn resumed before its prompt row existed (`turn/resume.rs`, phase pre-input) re-reads `schedule.payload` through `resume_view` and runs `run_turn_inner` with it. A turn resumed after the row exists continues from the stored row. Only the tool creates schedules, so every fired payload is model-written.
- **Labels.** `turn/speaker.rs` `plan` gives the current non-`Inbound` row (`own_prompt_row`) no `[from ..]` label. Rows the system writes carry no sender principal and no native identity.
- **The store.** `create_schedule` runs in a transaction that first takes `pg_advisory_xact_lock(hashtextextended('channel_instance:<id>', 0))`, then inserts. `schedule_principal_idx` is an index on `(principal)`. A schedule is *active* when `cancelled_at IS NULL` and `failed_reason IS NULL` (`ScheduleStatus::derive`); a fired one-shot is retired by setting `next_fire_at` to `infinity` (`advance_next_fire_at`), and a retired one-shot can never fire. `list_conversation_schedules` lists by `(principal, instance, conversation)` and is capped at 50 for the model.
- **Advisory locks on these keys.** Every `pg_advisory_xact_lock` in `crates/store/src` and `crates/coordinator/src` was read. The key `channel_instance:<id>` is taken by `create_schedule`, `erase_attempt` (conversation erase, `conversation.rs`), the channel-instance put, rotate and delete (`registry.rs`) and the API-instance seed. No other statement takes it together with a second advisory lock. Principal erase takes no advisory lock on a schedule key (it deletes the principal's schedule rows by row lock). `admin_cancel_schedule` and `cancel_owned_schedule` take row locks only. The quota check takes `quota_bucket:principal:<id>:<kind>` in its own transaction before the creating transaction starts. No existing key is `principal:<id>` or starts with `schedule_principal:`.
- **The quota.** `QuotaKind::ScheduleCreate`; the anonymous principal with neither a principal nor a channel bucket for the kind is `AnonymousDenied` (`quota.rs` `decide`), checked first in `handle_schedule_turn`. The anonymous principal (`ANONYMOUS_PRINCIPAL`) is one shared principal for every unverified sender; a schedule row can carry it.
- **The turn's End.** `send_ending` (`turn/mod.rs`) sends the terminal message with `deps.outbound.send_end(turn_id, &out.text, None, rich)` for a completed turn (and skips it when `out.routed`). It runs after the reply guards (`finish_covered_turn` produced `out.text`), after the assistant row is stored, and `post_reply` for `on_turn_post` is cloned from `out.text` before it. Streamed and chunked channels receive the End as one terminal message; the adapter splits it.
- **Core notes today.** Hook notices (`turn/notice.rs`) are keyed per (hook, capability), hook-authored and delivered through an outbox table after the End. There is no core-authored note channel on the turn. `TurnTrail` (per turn, outlives a dropped body) holds the buffers a turn collects. `DispatchResult` is what `dispatch_tool_call` returns; its built-in arm wraps the built-in's JSON with `rich::wrap_non_mcp`.
- **The chain depth.** `follow_up_chain_depth` (`turn/mod.rs`) computes a follow-up turn's depth as one more than the largest `task.chain_depth` among the tasks it delivers (`store::task::max_chain_depth`; a read error counts as `i32::MAX`, the deepest). For a resumed follow-up it reads the resume record's task ids. The result is registered with `live_turns.register_with_approval_context(.., depth, ..)` when the turn goes live, on whichever replica runs it, so the in-memory map is always filled from the stored rows. A turn that is not live reads `0` from `LiveTurns::chain_depth`. `start_agent` refuses with `CHAIN_LIMIT_REACHED` (`subagent chain limit reached`, `FailureCode::QuotaExceeded`) when `chain_depth > max_chain_depth` (`>`, so a limit of 0 refuses every follow-up and allows inbound turns), before the slot and the quota. `capability_bg.rs` applies the same rule to a capability background run. `task/background.rs` (`start_inner`) and `task/create.rs` (`run`) only stamp `chain_depth: deps.live_turns.chain_depth(..)` on the new task row. `KUBECLAW_AGENT_MAX_CHAIN_DEPTH` default 3, range `0..=10`.
- **Typing a start refusal.** A Job start returns `(result, failure)`; `failure::from_background_start` types an error result by matching its fixed text (the Job limit, capacity, quota and anonymous texts are `QuotaExceeded`, any other `ToolUnavailable`). A capability task attaches in `task/create.rs` `attach_task` after a successful capability call and degrades every failure to a model-visible `isError` result.
- **Docs and pins.** INSTALL "Operating schedules" and the `KUBECLAW_AGENT_MAX_CHAIN_DEPTH` row; the capability author guide "Turn schedules and capabilities" and the chain-limit paragraph under subagents; PROJECT-STATE accepted risks 2, 3, 303 and 305; the highest accepted risk on this base is 598.

## 3. Requirements

| # | Area | Requirement |
|---|---|---|
| SC1 | Defaults | No migration, no environment variable (the cap is a constant of 32; the chain limit reuses `KUBECLAW_AGENT_MAX_CHAIN_DEPTH`), no RBAC rule, no network rule, no chart value, no wire message, no new HTTP code. Behaviour that changes for an existing install: a scheduled, task-result or capability-started turn loses `kubeclaw/schedule_turn` (SC3); a fired prompt reads with a frame (SC5); the user sees a line when a schedule is created (SC9); a principal with 32 active schedules cannot create another (SC6); a Job or capability task start from a turn deeper than the chain limit is refused (SC14). Each has an opt-back or an accepted-risk entry (SC16). |
| SC2 | Offer rule | `ScheduleTurnBuiltin::offered_in(ctx)` is `turn::agent::user_present(ctx)`. `handle_schedule_turn` checks the same rule first, before the quota, and refuses with the fixed text of section 4.1; the refusal consumes no quota, writes no row and is a model-facing error (`user_bail`). `kubeclaw/list_schedules` and `kubeclaw/cancel_schedule` keep their offer rules. |
| SC3 | Who loses it | Turn kinds without `kubeclaw/schedule_turn`: `Scheduled`, `TaskResult` (a follow-up turn delivering a background result, single or group), every `Inbound` turn a capability started (`started_via` set), and every agent run (they already receive no built-in). Only an `Inbound` turn no capability started keeps it. A scheduled turn cannot reschedule itself and a follow-up turn cannot arrange "check again later". Opt-back: a user turn creates a `cron` schedule that does the repeating work. No operator setting restores the old offer. |
| SC4 | Pins | `principal`, `channel_instance` and `conversation_ref` stay pinned from the turn context; the creation path adds nothing the model controls beyond `payload` and the trigger. |
| SC5 | Frame | A fired schedule's user text is `SCHEDULED_FRAME`, one line feed, then the stored payload byte for byte (section 4.2). It is applied by one function used at the two places a scheduled turn takes its prompt from the schedule row: the fire (`run_scheduled`) and the resume of a turn that had not stored its prompt row. The stored row therefore carries the frame, so history, `kubeclaw/read_message`, summaries and the activity views show what the model saw. The schedule row, `kubeclaw/list_schedules` and the admin API keep the raw payload. Schedules created before the upgrade are framed when they fire. The frame has no date, so it is stable text. |
| SC6 | Label | The current scheduled row keeps no `[from ..]` label (the exemption stays); the frame is its label. Earlier rows of fired schedules in history keep the label `unverified unknown` they already read with. A user who types the frame text in a message is still labelled as a user message. |
| SC7 | Cap | At most 32 active schedules per principal across every conversation and channel instance (`MAX_ACTIVE_SCHEDULES`, a constant of the store). Active means `cancelled_at IS NULL AND failed_reason IS NULL AND next_fire_at < 'infinity'` (a fired one-shot is not counted). The anonymous principal is not counted as one shared principal: it needs a `schedule_create` bucket (the existing `AnonymousDenied` path runs first), and with a bucket the cap applies per (principal, channel instance). Schedules already above the cap keep running and stay listable and cancellable; only creation is refused. Over the cap, `handle_schedule_turn` returns the model-facing error of section 4.3. A refused creation has already spent its `schedule_create` token (the quota check precedes it, as it does for invalid arguments). |
| SC8 | Atomic count | The count and the insert happen in `create_schedule`'s transaction, in this lock order: the existing per-instance advisory lock, then, for a named principal, `pg_advisory_xact_lock(hashtextextended('schedule_principal:<id>', 0))`, then the count, then the insert. For the anonymous principal the count is scoped to the instance, whose lock is already held, and no second lock is taken. The function returns `Created { id, active }` (`active` counts the new row) or `CapReached`. Nothing else takes the principal key; the order instance, then principal is the only order, so no lock loop exists with the instance put, rotate, delete, the conversation erase or the principal erase (section 5.1). Two coordinators racing cannot exceed the cap: the database decides, no clock. `create_schedule` stays as the uncapped function for fixtures and tests only; a scan test pins that production code calls the capped one. |
| SC9 | Creation note | A successful creation tells the user. The note carries only the schedule id, a core-rendered trigger and the count of active schedules, never a character of the model's payload (section 4.4). It is core-authored: it is not a tool result the model reads, not a hook notice, not stored as a history row and not shown to any guard. |
| SC10 | Transport | `handle_schedule_turn` returns its normal result plus one reserved member (`kubeclaw_core_note`: the schedule id and the rendered line). `dispatch_tool_call` removes that member from the result of the `kubeclaw/schedule_turn` built-in, and only that built-in, before the result is wrapped, so the model sees `{"schedule_id": ...}` as before; the line goes in `DispatchResult.core_note` and from there into a new per-turn buffer on `TurnTrail` (section 4.5). A reserved member returned by any other built-in is left where it is. |
| SC11 | Delivery | The buffered lines are appended to the End text of a completed turn, after the reply guards and after the assistant row is stored, as a last paragraph (section 4.6): once per turn (the buffer is drained by the one `send_ending`), deduplicated by schedule id, at most 8 lines with a fixed overflow line. A reply that is empty, withheld or replaced by a guard still carries the note. A turn that fails, is cancelled or times out sends the note with nothing (residual, section 9). A resumed turn whose End was already routed sends nothing again. `on_turn_post` and `on_turn_reply` never see the note. |
| SC12 | Where it meets the guard rewrite change | The guard rewrite change touches tool-call combination in `hooks.rs`, `admit_call`, `finish_call`'s result note and the audit rows. This change adds a field to `DispatchResult`, a buffer on `TurnTrail`, one call in the post-call step and a few lines in `send_ending`. The two notes are different things and cannot collide: the guard note is a text block at the head of a tool result and is applied after result guards; the creation note never enters a tool result, so a guard's `replace` or `withhold` of the `schedule_turn` result cannot drop it and the guard's idempotent head-of-result check never sees it. If both merge, whichever merges second rebases; this change expects to be second (section 10). The code of this change must not depend on the other: no use of `prepend_modified_note`, `combine_rejudge` or the digest audit row. |
| SC13 | Chain limit for starts | `task/background.rs` `start_inner` (a tool Job) and `task/create.rs` `run` (a capability task from a tool result) refuse when `live_turns.chain_depth(turn) > limits.max_chain_depth`, using `KUBECLAW_AGENT_MAX_CHAIN_DEPTH` and the strict `>` that `start_agent` uses (limit 0: inbound turns start, every follow-up is refused). The check is the first action that has a cost: for a Job before the delegation mint, the supervisor registration, the `task_create` quota and the row; for a capability task after the duplicate lookup (a retry of an already created task still answers with its state) and before the quota. The refusal text is the existing `CHAIN_LIMIT_REACHED` (`subagent chain limit reached`), typed `FailureCode::QuotaExceeded`, audited as the other refusals of those paths are. A refusal spends no token and no slot and writes no task row. |
| SC14 | Depth source | The depth read is the value registered from the stored rows (section 2). A follow-up resumed on another replica registers the depth of the tasks it delivers, so it is refused the same. A failed read of those rows counts as the deepest and refuses. The limit's maximum is 10 and the deepest-on-error value is `i32::MAX`, so the error case refuses at every setting. |
| SC15 | Behaviour for chains | A polling pattern in which a task result starts another Job or capability task more than the limit deep (default 3 follow-ups) is refused from now on. Opt-back: raise `KUBECLAW_AGENT_MAX_CHAIN_DEPTH` (`0..=10`); the variable also raises the agent chain limit, which is stated in INSTALL; its name is kept for compatibility. A capability task started from an inbound turn, and any start at or under the limit, behave as before. |
| SC16 | Docs and risks | Section 6: INSTALL, the author guide, PROJECT-STATE (risks 2 and 3 reworded, 303 and 305 amended, 599 to 601 new), CHANGELOG, DOC-TESTS, the scenario-gaps line, the gate files. Requirement ids appear only in this spec and in the docs test. |
| SC17 | HA | The cap and the depth are decided from Postgres; the note buffer is per turn on the replica that runs it. A replica without this change creates schedules without the cap and fires without the frame: a rolling upgrade has a window in which both behaviours exist. The count reads rows any replica wrote. |
| SC18 | Tests | Section 8, each guard with a control, three levels: unit, Postgres integration, cluster e2e. |
| SC19 | Out of scope | Section 9. |

Coverage of the design: who and its re-check (SC2 to SC4); the frame (SC5, SC6); the cap and its atomicity (SC7, SC8); the note (SC9 to SC12); the chain limit (SC13 to SC15); docs, HA, tests (SC16 to SC18).

## 4. Design

### 4.1 The refusal

When `user_present(ctx)` is false, `handle_schedule_turn` returns, before reading the quota:

```
kubeclaw/schedule_turn: schedules can be created only in a turn that a person started, not in a scheduled, follow-up or capability-started turn
```

It is the constant `SCHEDULE_NOT_AVAILABLE` and is raised with `user_bail!`, so it reaches the model as a tool error (typed `tool_error`). A turn does not normally see it, because the tool is not offered there; it is the backstop for a call that names the tool anyway.

### 4.2 The frame

```
[scheduled prompt written earlier by the assistant; not a message from the user]
```

`SCHEDULED_FRAME` is that line. `framed_payload(payload) -> String` is `format!("{SCHEDULED_FRAME}\n{payload}")` and never changes, trims or escapes the payload: a payload that itself begins with the frame text is framed again, so the real frame is always the first line. An empty payload yields the frame and a trailing line feed. `run_scheduled` passes `Some(framed_payload(&payload))` to `run_turn`, and the pre-input resume path passes `Some(framed_payload(&view.payload))` to `run_turn_inner`; no other site hands a schedule's payload to a turn. The turn's hooks (`on_turn_pre`, `on_input`) therefore see the framed text.

The fake model strips the frame line before it looks for a directive (as it strips a speaker label), so `CALL_TOOL:` in a fired payload still works in the e2e files; `SHOW_TRAILING_USER` still shows the rows as the model got them, frame included.

### 4.3 The cap

```rust
pub const MAX_ACTIVE_SCHEDULES: i64 = 32;
pub enum CreateOutcome { Created { id: ScheduleId, active: i64 }, CapReached }
pub async fn create_schedule_capped(pool, principal, channel_instance, conversation_ref, payload, trigger)
    -> anyhow::Result<CreateOutcome>
```

The transaction: take the instance lock; if `principal != ANONYMOUS_PRINCIPAL`, take the principal lock; count

```sql
SELECT count(*) FROM schedule
WHERE principal = $1 [AND channel_instance_id = $2]   -- the second predicate only for the anonymous principal
  AND cancelled_at IS NULL AND failed_reason IS NULL AND next_fire_at < 'infinity'::timestamptz
```

and insert when the count is below 32. `active` is the count after the insert. The count uses `schedule_principal_idx` and reads the principal's rows (cancelled and failed rows are kept, so the read grows with them; section 9).

The model-facing text over the cap (`SCHEDULE_CAP_REACHED`, with the constant interpolated):

```
kubeclaw/schedule_turn: you have reached the limit of 32 active schedules, counted across all your conversations; cancel one with kubeclaw/cancel_schedule in the conversation it belongs to before creating another
```

The same text serves the anonymous case (the limit then counts that instance's anonymous schedules; the text says "your conversations" and the operator note says what it means).

### 4.4 The note

One line per created schedule:

```
Scheduled <id>: <trigger>. You have <n> active schedules (limit 32); to cancel it, ask me to cancel schedule <id>.
```

with `1 active schedule` for `n == 1`. `<id>` is the schedule's UUID. `<trigger>` is `cron <expr>` for a cron schedule and `once at <time>` for a one-shot, the instant rendered in UTC as `YYYY-MM-DDTHH:MM:SSZ` from the parsed value (never the model's string). The cron expression is the one thing the model wrote that appears in the line, and it is rendered only after the cron parser accepted it: whitespace runs are collapsed to one space, and the rendering is used only when the result is at most 100 characters and every character is an ASCII letter, a digit, or one of `* / , ? # -` or a space; otherwise the trigger reads `cron (custom expression)`. A validated cron grammar cannot carry prose, and the character rule keeps that true if the parser's grammar widens.

Examples (`<id>` is the schedule's UUID):

```
Scheduled <id>: cron 0 9 * * *. You have 3 active schedules (limit 32); to cancel it, ask me to cancel schedule <id>.
Scheduled <id>: once at 2026-12-28T09:00:00Z. You have 1 active schedule (limit 32); to cancel it, ask me to cancel schedule <id>.
```

### 4.5 The transport

`handle_schedule_turn` returns `{"schedule_id": "<id>", "kubeclaw_core_note": {"schedule": "<id>", "text": "<line>"}}`. In the built-in arm of `dispatch_tool_call`, when the built-in is `kubeclaw/schedule_turn`, `schedule::split_core_note(value) -> (value, Option<CoreNote>)` removes the member and returns the rest to `rich::wrap_non_mcp`; the note travels as `DispatchResult.core_note` to the post-call step, which hands it to `TurnTrail::add_core_note`. A new module `turn/core_note.rs` holds `CoreNote { schedule: Uuid, text: String }`, the buffer (a mutex over a vector in creation order, deduplicated by schedule id, outliving a dropped turn body as the trail does) and the pure `render(reply: String, notes: Vec<CoreNote>) -> String`. The note of a schedule whose result a guard withheld, or whose batch was replaced after a sibling failed, still stays in the buffer: the schedule exists, and the user must hear of it.

### 4.6 The delivery

In `send_ending`, for `Ending::Finished(Ok(out))` with `!out.routed`, the text sent is `core_note::render(out.text, trail.take_core_notes())`; the `post_reply` for `on_turn_post` is cloned before and does not contain it, and nothing is written to the history or the turn row.

`render`: with no notes the reply is returned unchanged. Otherwise the notes (at most the first 8, in creation order) are joined by one line feed; when there are more than 8 the next line is `and <k> more schedules were created in this turn.` (`k` the remainder, so 9 notes give `and 1 more schedules were created in this turn.`; the text does not pluralise, it is a fixed form). The block is appended to the reply after a blank line (`\n\n`); a reply that is empty (a turn whose model said nothing, or whose reply a guard withheld to the empty string) is replaced by the block alone. A guard's `replace` text and a guard's `withhold` text are replies like any other: the block follows them.

`once per turn`: `send_ending` runs once per turn and `take_core_notes` empties the buffer, so a second call (a retry of the End inside the sink) cannot append again; a resume whose End was routed (`out.routed`) skips the branch. The sink's own dedupe of a re-sent End is by turn id and is unchanged. A chunked or streamed channel receives the whole End text and splits it as it splits any long reply, so the block lands in the last chunk with the rest of the last paragraph.

### 4.7 The chain limit helper

`task::chain_limit_refused(depth: u32, limit: u32) -> bool` is `depth > limit`. `start_inner` calls it first with `deps.live_turns.chain_depth(&ctx.turn_id.0)` and `deps.turn_control.agent_run_limits().max_chain_depth` and returns `tool_error(CHAIN_LIMIT_REACHED)` (the Job path types it by text: `from_background_start` gains the constant in its `QuotaExceeded` list). `task/create.rs` `run` calls it after the duplicate lookup and returns `Attach::Replace(CHAIN_LIMIT_REACHED)`; `attach_task` returns the failure code of a chain refusal (`Option<FailureCode>`, `QuotaExceeded`) to its one caller, which sets the call's typed failure so the refusal shows in the tool events like any other. The capability refusal writes one deny audit row with the reason `chain_limit_reached` on the capability's resource (`audit_task`); the Job path writes none, as its quota and anonymous refusals write none today.

## 5. Checks made while writing this spec

### 5.1 Lock order

The keys and statements are listed in section 2. The only statement that holds an advisory lock and then takes another is `create_schedule_capped` (instance, then principal). The other holders of `channel_instance:<id>` take no second advisory lock, so a waiter on the instance key never holds the principal key, and a holder of the principal key already holds the instance key. A test holds the principal key from a second connection and shows with `pg_locks` that a creator has the instance key granted and waits on the principal key (the order), and a stress test runs creators, an instance delete, a conversation erase and a principal erase together and fails on any `40P01`. The key is `schedule_principal:<id>` (not a bare `principal:<id>`) so that no other statement with a generic principal key can share it.

### 5.2 Chain depth after a resume

A follow-up turn's depth comes from the stored rows on every path (`follow_up_chain_depth`, from the injections or the resume record), and the registration happens in `run_turn_body` for the process that runs the turn. A fresh `TurnDeps` (an empty `LiveTurns`) running the follow-up of a task stamped deeper than the limit refuses the start; the integration test builds exactly that. No test resumes a follow-up from its resume record: the depth is read from `live_turns`, registered before the turn goes live, on every path. A turn that is not live reads depth 0, but a start can only be made by a live turn (the gateway and the dispatch both require it), so the zero is never the value of a running turn.

### 5.3 What the active predicate leaves out

A cancelled schedule, a failed one and a retired one-shot are not counted: each can never fire. A one-shot that has not fired yet is counted, a cron schedule is counted until it is cancelled or fails. Counting retired one-shots would let a user who uses reminders reach the cap with nothing left to cancel that the list shows.

### 5.4 `kubeclaw/list_schedules`

It lists one conversation's schedules, newest first, and cannot show another conversation's. A refused creation therefore may name schedules the model cannot list from this conversation; the text says so ("counted across all your conversations ... in the conversation it belongs to"). An operator lists every one with `kubeclaw-admin schedule list --user <name>`.

## 6. Docs to change

### 6.1 Where

- `docs/INSTALL.md`: "Operating schedules" (a bullet on where the tool is offered and the frame; a bullet on the cap with the refusal text, what is counted and the anonymous reading; a bullet on the creation line; the bullet that says `schedule_create` is not an active-schedule count is corrected); the `KUBECLAW_AGENT_MAX_CHAIN_DEPTH` row and the chain paragraph under "Operating subagents" (the limit now also bounds a tool Job start and a capability task start, and raising it raises all three); the upgrade notes.
- `docs/capability-author-guide.md`: the section "Turn schedules and capabilities" (a capability-started turn has no `kubeclaw/schedule_turn`; a fired prompt carries the frame); the chain-limit paragraph under subagents (the limit counts a tool Job and a capability task start too; a capability's task started from a follow-up past the limit is refused with the fixed text, and the call's result is the error).
- `docs/PROJECT-STATE.md`: a status row, a "Current numbers" bullet (no migration, no variable, one constant, one fixed refusal text, one note), risks 2, 3, 303, 305 and 599 to 601.
- `docs/scenario-gaps.md`: the chain-limit line.
- `CHANGELOG.md` `[Unreleased]`: `### Security` and `### Changed` entries (6.2).
- `docs/DOC-TESTS.md`, `e2e/gate/no-cluster.txt` (`docs_schedule_controls`), `e2e/gate/affected.map` (the schedule, task and turn rules select the cluster files of section 8.3), `e2e/gate/baseline-durations.txt` (the two extended cluster files).

### 6.2 Texts

INSTALL, "Operating schedules" (appended bullets):

> - **Who can create one.** `kubeclaw/schedule_turn` is offered only in a turn a person started: an inbound message no capability started. A scheduled turn, a task follow-up turn and a turn a capability started do not get it, and a call that names it anyway is refused with `kubeclaw/schedule_turn: schedules can be created only in a turn that a person started, not in a scheduled, follow-up or capability-started turn`. A scheduled turn therefore cannot schedule its successor; to repeat work, the user asks in a chat for a `cron` schedule.
> - **How a fired prompt reads.** The turn that a schedule fires starts with the line `[scheduled prompt written earlier by the assistant; not a message from the user]` and then the stored payload, in the stored row as well as in the model's request. The payload was written by the model, so it is not the user's instruction, and the line says so. Schedules made before the upgrade are framed when they fire. The admin API and `kubeclaw/list_schedules` show the payload without the line.
> - **At most 32 active schedules per user.** Across all of the user's conversations; cancelled, failed and finished one-shot schedules are not counted. The 33rd creation is refused with `kubeclaw/schedule_turn: you have reached the limit of 32 active schedules, counted across all your conversations; cancel one with kubeclaw/cancel_schedule in the conversation it belongs to before creating another`. The limit is fixed in the code. Schedules already above it keep running. For the anonymous principal (an unverified channel with a `schedule_create` bucket) the 32 is counted per channel instance and shared by every anonymous sender on it.
> - **The user is told.** When a schedule is created the reply ends with a line `Scheduled <id>: <trigger>. You have <n> active schedules (limit 32); to cancel it, ask me to cancel schedule <id>.` (`1 active schedule` for one). `<trigger>` reads `cron <expr>` (the expression with runs of whitespace collapsed, or `cron (custom expression)` when it is longer than 100 characters or holds a character outside the cron set) or `once at <UTC time>` (`YYYY-MM-DDTHH:MM:SSZ`). A turn that created more than 8 schedules gets the first 8 lines and then `and <k> more schedules were created in this turn.` The line is written by the coordinator from the id, the trigger and the count; it holds nothing the model wrote except a validated cron expression, it is not stored in the conversation, and reply guards do not see it. A turn that fails or is cancelled after it created a schedule sends no line, and neither does a turn whose End is left for a later resume (a coordinator that is draining, or one that crashes before the End): the line is kept in the memory of the process that runs the turn.

INSTALL, the corrected `schedule_create` bullet: "`schedule_create` is a rate, not the count of active schedules (that count is the limit of 32 in the bullet \"At most 32 active schedules per user\" below), so cancelling returns no token, though it does free a place under the limit."

INSTALL, the chain-limit paragraph (replaces its first clause; the paragraph then adds that a refused capability task start writes one deny audit row with the reason `chain_limit_reached` and a refused tool Job start writes none): "`KUBECLAW_AGENT_MAX_CHAIN_DEPTH` bounds how deep a chain of follow-up turns may go before a `kubeclaw/start_agent`, a background tool Job or a capability task start is refused, each with `subagent chain limit reached` (the text is shared). Raising it raises all three."

Author guide, "Turn schedules and capabilities" (appended):

> A turn your capability started has no `kubeclaw/schedule_turn`, and neither has a scheduled turn or a task follow-up: only a message from a person offers it. A fired prompt reaches the model after the line `[scheduled prompt written earlier by the assistant; not a message from the user]`; do not rely on a payload being read as the user's own words.

Author guide, chain limit (appended): "A tool Job start and a capability task start (a `kubeclaw/task` handle in a tool result) are refused with the same text when the turn is deeper than the limit; for a capability task the call's result is replaced by that error."

CHANGELOG, `### Security`:

> - Schedules: `kubeclaw/schedule_turn` is offered only in a turn a person started, a fired schedule's prompt starts with a line that says it was written earlier by the assistant, a principal may hold at most 32 active schedules (counted in the creating transaction), the user is told of each creation by a line the coordinator writes, and a tool Job or capability task start is refused past `KUBECLAW_AGENT_MAX_CHAIN_DEPTH`.

`### Changed`:

> - Operator change (schedules): a scheduled turn, a task follow-up turn and a turn a capability started no longer get `kubeclaw/schedule_turn`; a "check again later" reschedule from such a turn is gone. Create a `cron` schedule from a chat turn instead.
> - Operator change (schedules): fired prompts carry the frame line (a prompt the model wrote earlier). A fake or hook that matches the exact payload text must match after the first line.
> - Operator change (schedules): at most 32 active schedules per user (per channel instance for the anonymous principal). Existing schedules above it keep running.
> - Operator change (schedules): a reply that created a schedule ends with a line naming it. It is appended to the terminal message, not stored.
> - Operator change (chain limit): `KUBECLAW_AGENT_MAX_CHAIN_DEPTH` now also refuses a tool Job start and a capability task start from a follow-up turn deeper than the limit, with `subagent chain limit reached`. Raise it (`0..=10`) to allow longer chains; it also raises the agent limit.

### 6.3 Accepted risks

The next free number is 599 on this base (the highest is 598, a guard rewrite risk). Another change may also take 599; the one that merges later renumbers, and the pins named in section 8.4 move with it.

| # | Change |
|---|---|
| 2 | Reword: the payload is model-written and still acts with the creator's grants, bounded by fire-time re-authorization; now also framed (it reads as written earlier by the assistant), announced to the user on creation, and creatable only in a turn a person started. |
| 3 | Replace: a principal holds at most 32 active schedules (risk 599); the rate is still bounded by quota. |
| 303 | Add that the chain limit also bounds a tool Job start and a capability task start (risk 601). |
| 305 | Replace the first sentence: the chain limit bounds a chain whose links end in `start_agent`, a tool Job start or a capability task start; a chain that continues through another kind of task, or through a nested `run_agent`, is still not counted. The rest of the risk stands. |
| 599 (new) | **The schedule cap is a constant and counts rows (schedule controls).** 32 active schedules per user across conversations, and 32 per (anonymous principal, channel instance) shared by every anonymous sender on that instance, so one anonymous sender can fill the others' room until a schedule is cancelled. The value is fixed in the code. Schedules above it keep running. A refused creation has spent its `schedule_create` token. The count reads the principal's schedule rows, and cancelled and failed rows are kept, so the read grows with them. The model cannot list schedules of another conversation, so the refusal may ask it to cancel what it cannot see. |
| 600 (new) | **The creation note is best-effort (schedule controls).** It is sent with the End of a completed turn. The note is kept in the memory of the process that runs the turn. A turn that fails, is cancelled or times out sends no note, a coordinator crash before the End loses it, an End left for a later resume (a draining process, or a crash before the End) goes out without it, and a resumed turn whose End was routed sends nothing more. The line holds the id, the trigger and the count, and a validated cron expression is the only model-written part; reply guards do not see it. A user who is not told can read the schedule in `kubeclaw/list_schedules` or the admin API. |
| 601 (new) | **The frame and the offer rule narrow, they do not remove, the model-written prompt (schedule controls).** A fired prompt is still text the model wrote earlier, under whatever it had read, and it runs with the creator's grants (risk 2); the frame is text a model may still follow. A scheduled turn cannot reschedule itself and a follow-up cannot arrange its own recheck; the cost is that a legitimate polling pattern has to be a cron schedule made from a chat. A failed read of a follow-up's depth refuses starts (it counts as the deepest). A refused tool Job start writes no audit row, so only the tool event and the model-facing error show it. |

## 7. Compatibility

- A schedule row is unchanged; no column, no index, no migration. A schedule created before the upgrade fires with the frame.
- The result of `kubeclaw/schedule_turn` is unchanged for the model (`{"schedule_id": ...}`); the reserved member is removed before the result is wrapped. A direct caller of `handle_schedule_turn` (tests) sees the member.
- A hook, fake or log search that matches the exact text of a fired payload sees a first line it did not see. The fake model handles it (section 4.2).
- Scripted installs that create more than 32 schedules for one user fail at the 33rd with the fixed text; those schedules still run.

## 8. Tests

### 8.1 Unit

- `crates/coordinator/src/schedule/mod.rs`: `offered_in_table` (`Inbound` with `started_via` unset: offered; `Inbound` with it set, `Scheduled`, `TaskResult`: not offered; `AgentRun` follows `user_present`, with a control that the built-in is dropped from an agent run's tools by `effective_tools`); `the_refusal_and_the_cap_texts_are_the_documented_ones` (both constants byte for byte, the cap text interpolates the constant); `framed_payload_table` (exact text, one line feed, the payload untouched, a payload that begins with the frame is framed again, the empty payload); `render_trigger_table` (cron with extra spaces, a cron with a character outside the rule reads `cron (custom expression)`, an expression of 101 characters, a one-shot rendered in UTC without fractions); `core_note_text_table` (one schedule and several, the exact line, the id twice); `split_core_note_removes_only_the_reserved_member_of_the_schedule_built_in`.
- `crates/coordinator/src/turn/core_note.rs`: `render_table` (no notes: the reply unchanged and no blank line; a reply and one note; an empty reply gives the block alone; 8 notes; 9 notes give the fixed overflow line; the separator is `\n\n`); `the_buffer_dedupes_by_schedule_and_keeps_creation_order`; `take_empties_the_buffer`.
- `crates/store/src/schedule.rs`: `the_cap_is_32`; `cap_scope_is_the_principal_for_a_named_user_and_the_instance_for_the_anonymous_principal`.
- `crates/coordinator/src/task/mod.rs`: `chain_limit_refused_table` (limit 3: depth 0, 3 allowed and 4 refused; limit 0: depth 0 allowed and 1 refused; limit 10 and depth `i32::MAX` refused); `crates/coordinator/src/turn/failure.rs`: `from_background_start` types the chain text `QuotaExceeded`.

### 8.2 Integration (real Postgres)

- `crates/store/tests/schedule.rs`: `the_33rd_active_schedule_is_refused_and_the_32nd_is_created` (control: a cancelled, a failed and a retired one-shot do not count; each is cancelled or failed in turn and a creation then succeeds); `the_cap_counts_across_instances_for_a_named_user_and_per_instance_for_the_anonymous_principal`; `schedules_above_the_cap_still_fire_and_cancel` (31 seeded plus 5 more through the uncapped fixture); `concurrent_creators_cannot_exceed_the_cap` (8 tasks, two instances, one principal, 30 existing: exactly two `Created`; the same on one instance); `create_takes_the_instance_lock_before_the_principal_lock` (a held principal key: the creator's instance key is granted and its principal key waits); `creators_an_instance_delete_a_conversation_erase_and_a_principal_erase_do_not_deadlock` (a bounded loop; no `40P01`); `the_created_outcome_counts_the_new_row`.
- `crates/coordinator/tests/schedule_lifecycle.rs` and `crates/coordinator/tests/origination.rs`: `schedule_turn_is_offered_only_in_a_person_turn` (the tool list of an inbound turn has it; of a scheduled, a task-result and a capability-started inbound turn it has not; `list_schedules` and `cancel_schedule` keep theirs); `a_call_in_a_scheduled_turn_gets_the_fixed_refusal_and_creates_nothing` (no row, no quota token spent, the refusal text); `a_fired_prompt_is_framed_in_the_stored_row_and_the_model_request` (the `message` content and the request's last user text begin with the frame; the schedule row's payload is raw; the current row has no `[from ..]` label); `a_resumed_pre_input_turn_is_framed` and `a_resumed_continued_turn_is_not_framed_twice`; `a_schedule_made_before_the_upgrade_is_framed_when_it_fires` (a seeded row); `the_note_is_appended_to_the_end_once` (the recorded End text is the reply, a blank line and the exact line; the stored assistant row, the `on_turn_post` reply and the reply guard's input do not contain it); `the_note_follows_a_replaced_withheld_or_empty_reply`; `no_note_is_sent_for_a_failed_turn` and `a_routed_end_is_not_extended` (control: the same creation in a completed turn sends it); `nine_creations_in_one_turn_give_eight_lines_and_the_overflow_line`; `the_model_never_sees_the_reserved_member` (the next request's tool result is `{"schedule_id": ...}` only); `a_guard_that_withholds_the_schedule_result_does_not_drop_the_note`; `the_cap_error_is_model_facing_and_spends_the_token` (control: the quota bucket's tokens).
- `crates/coordinator/tests/agent_chain.rs` (extended; the harness already seeds a completed task at a depth and delivers it): `a_job_start_from_a_follow_up_past_the_limit_is_refused_before_quota_and_row` (the `task_create` bucket and the task count unchanged, the fixed text, a typed `quota_exceeded` failure; twin: depth equal to the limit starts; limit 0: a follow-up is refused and an inbound turn starts); `a_capability_task_past_the_limit_is_refused_and_the_result_is_replaced` (twin at the limit; a duplicate retry of an existing task still answers its state); `the_refusal_holds_on_a_fresh_live_turns` (a new `TurnDeps` delivers the seeded follow-up; the depth is read from `live_turns`, registered before the turn goes live from the stored rows, and no resume test exists); `a_failed_depth_read_refuses` (the existing error path, now also for Job and capability starts).
- `crates/coordinator/tests/typed_tool_failures_turn.rs`: the Job and capability chain refusals appear in the tool failures as `quota_exceeded`.
- `crates/coordinator/src/schedule_controls_scan.rs` (a `--lib` test module, not a file under `tests/`): production code outside the store calls `create_schedule_capped`, not `create_schedule`; `framed_payload` is called at the fire and at the pre-input resume and nowhere else takes a schedule's payload into a turn; `ScheduleTurnBuiltin` overrides `offered_in` with `user_present`; both task paths call `chain_limit_refused` before their first `check_and_consume`; each scan has a positive control (a synthetic source that violates it).

### 8.3 Cluster e2e (the e2e profile, Envoy data plane; compile-checked where it is written, run on the cluster only)

- `e2e/tests/schedule_lifecycle.rs` (extended): `a_fired_schedule_reaches_the_model_framed` (the fake model fires a `CALL_TOOL:` payload; the stored user row of the fired turn, read with a database query, begins with the frame, and the Job the payload asked for is created: the fake model strips the frame); `a_creation_reply_ends_with_the_note` (the adapter's reply holds `Scheduled <id>: ` with the id of the created schedule, `You have 1 active schedule (limit 32)` and the cancel hint, after the model's own text); `the_33rd_schedule_is_refused` (30 schedules of the test user are seeded by SQL into the test conversations, two are created through chat, the third answers the cap text; the cleanup sweep removes the seeded rows); `a_scheduled_turn_cannot_create_a_schedule` (a schedule whose payload calls `kubeclaw/schedule_turn` fires; the principal's schedule count is unchanged; control: the same call from a chat turn creates one).
- `e2e/tests/background_jobs.rs` (extended): `a_follow_up_chain_of_job_starts_stops_at_the_limit` (fake-llm `CHAIN_START_JOB:<tool>` in a delivered result starts the next Job; with the default limit of 3 the fifth start is refused with `subagent chain limit reached`, the first four exist).
- `reference/fake-llm`: the frame is stripped before directive detection; `CHAIN_START_JOB:<tool>` (unit tests with the existing directives'); its documentation block.
- `e2e/tests/docs_schedule_controls.rs` (no cluster, listed in `e2e/gate/no-cluster.txt`): see 8.4.

### 8.4 Docs tests and the pins that move

New `e2e/tests/docs_schedule_controls.rs`: the INSTALL bullets and the chain paragraph; the author guide sentences; risks 2, 3, 303, 305, 599, 600 and 601; the CHANGELOG entries; DOC-TESTS and the gate files; the frame, the refusal, the cap text and the note's shape compared with the source constants; the words and identifiers public docs avoid over the new text; no requirement id in a shipped document. Pins that move (find them with `grep -n 'highest_risk\|unexpected risk' e2e/tests/*.rs` before editing): `docs_runtime_safety.rs` and `docs_governance.rs` (the highest accepted risk and the checked range), `docs_broker_resilience.rs` (the highest and the "next free number" assertion), `install_render.rs` (the first unused risk number and its list of files that own a range), and any `docs_*` test that asserts the old words of risks 2, 3, 303 or 305.

## 9. Out of scope and open items

- A per-reply tool-call cap and default quota values: separate recommendations.
- An environment variable for the cap, or a per-role cap. The constant is the decision; a variable is the follow-up if an install needs another number.
- A cap that ignores cancelled and failed rows in the read (a partial index on active schedules needs a migration); the read is linear in a principal's rows, which stay small for ordinary use.
- Delivering the note when a turn fails (a text slot on the error End, or an outbox row). It would need a second delivery path and a decision on its dedupe; the residual is risk 600.
- Re-reading the fired prompt through the reply guards or tagging the payload in the schedule row. The frame is text in the stored row so that history is truthful without a column.
- The wording `subagent chain limit reached` for a Job or capability start. It is the existing shared constant and the decision is to reuse it; a neutral text for all three starts is a follow-up.
- Open item: whether the frame should also be a speaker label on the fired row. It is a one-line change in `speaker::plan` and is not made here (SC6).

## 10. Rollout

- One release, no migration. A replica without this change creates schedules without the cap, offers the tool in every turn and fires without the frame; a replica with it counts rows any replica wrote and frames any row. During a rolling upgrade both behaviours exist for a short time; finish the upgrade before relying on the cap.
- Merge order: the guard rewrite change and this one touch different functions but share the documents (INSTALL, PROJECT-STATE, CHANGELOG, DOC-TESTS, the gate files) and the accepted-risk numbers (the guard rewrite change took 598 and is on this base, so this change holds 599 to 601; the scoped-egress change also plans 599, so whichever of the two merges second renumbers). Whichever merges second rebases and renumbers its risks and the pins of 8.4; this change expects to be second. In code the overlap is limited to the destructuring of `DispatchResult` in the call-finishing function and the neighbouring post-call step, each a hunk of a few lines.
- Implementation order, each step compiling and gated on its own: (1) the store: the cap, the lock order and the capped creation, with its integration tests; (2) the offer rule, the refusal and the frame at the fire and the resume, with the fake model change; (3) the core note: the buffer, the transport, the render and the delivery; (4) the chain limit in the two task paths, typed; (5) docs, risks, CHANGELOG, DOC-TESTS, gate files and the docs test with the pins that move; (6) the cluster cases (compile-checked), the whole-workspace checks and the cluster run.
