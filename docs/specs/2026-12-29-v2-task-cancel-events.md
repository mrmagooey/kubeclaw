# v2 task cancel events: every capability that declares `on_task_complete` is told when a task is cancelled, with the end reason and the actor

Status: built; the cluster e2e (`e2e/tests/task_complete_hook.rs`) passes. Paths are relative to the repository root. It extends the existing hook `kubeclaw.on_task_complete` (either spelling) instead of adding one: the hook now also fires when a task becomes `cancelled`, with two extra arguments, `end_reason` and `actor`. It adds one migration (`0132`: the outbox `status` CHECK accepts `cancelled`, and the conversation-delete trigger writes the event rows), one store function for the erase paths, an enqueue in every store path that cancels a task, a change to the event worker's precheck and payload, the schema, SDK and reference-capability fields, and the docs that said a cancel sends nothing. It touches `crates/store/src/` (`task.rs`, `task_event_outbox.rs`, and, only by a pinned exclusion, `principal_erase.rs`), `crates/store/migrations/`, `crates/coordinator/src/task/` (`events.rs`, `cap_notice.rs`), `crates/coordinator/src/principal_erase.rs`, `crates/proto/schemas/hook-on-task-complete-args.schema.json`, `crates/capability-sdk/src/hooks.rs`, `reference/capability-echo`, and the docs. It adds no environment variable, no metric, no manifest key, no RBAC rule, no network rule, no chart value, no route and no wire message. It builds on `docs/specs/2026-10-28-v2-task-complete-hook.md` (the hook, its outbox and worker; its decision that the hook is never sent for `cancelled` is reversed here), `docs/specs/2026-12-26-v2-task-state-and-visibility.md` (the closed `end_reason` and `actor` vocabulary of the cancel notice, reused as is) and `docs/specs/2026-12-29-v2-capability-self-cancel.md` (the self-cancel store function and the actor `capability`).

## 1. Context and request

`kubeclaw.on_task_complete` is how a notifier capability (email, push) learns, durably and out of band, that a task ended. It fires for `completed`, `failed` and `timed_out`. A cancelled task sends nothing, and the author guide (5o) tells a notifier that "no event" means "not finished or cancelled": silence is ambiguous, and a notifier that promised "I will tell you when it is done" can neither say "it was cancelled" nor stop waiting. The task's own capability hears of a cancel through `notifications/cancelled`; no other capability does. An engine whose planner can now cancel its own task (the self-cancel change) makes the gap larger: a user's offline notifier would never learn that a task it was asked to watch ended on purpose.

The work, and nothing else:

- **Event:** the same hook call with `status` `cancelled` and two new arguments, `end_reason` and `actor`, from the vocabulary the cancel notice already uses.
- **Writers:** every store path that moves a task to `cancelled` writes the event rows in its own transaction, except the principal-erase paths.
- **Worker:** the delivery worker accepts a cancelled task and builds the new arguments.
- **Docs:** the guide, the hook spec and the state file say a cancel is sent, and the "silence" warning is replaced by "read `status`".

### 1.1 Goals

- Every capability that declares `on_task_complete` receives a `cancelled` event for every cancelled task of a user it may notify, with the end reason and the actor, with the same delivery guarantees as the other three statuses (durable, at-least-once, 24 hours, deduplicated by `event_id`).
- No cancel path is forgotten, and a path added later cannot forget it unseen: a test lists them and fails on an unlisted one.

### 1.2 Non-goals

- A new hook name (`on_task_cancelled`) or a manifest opt-in. Every capability that declares the hook gets cancel events; there is no `hook_config` key and no deployment to protect (decided with the user, 2026-12-29).
- A result, the capability's cancel reason text (the self-cancel `cancel_note`) or `cancelled_by` in the event.
- Events for the child runs of a task (they never had any: the fan-out selects `parent_task_id IS NULL`).
- Replay for a capability registered after a cancel, as for the other statuses.
- Mixed-version or rollout handling: there are no current deployments, and the migration and the code ship together.

### 1.3 Anti-goals (a failure even if it works)

- A cancel caused by a principal erase sending an event (the payload would carry the principal id and description of a user who is being erased), or an event row for an erased principal surviving the erase.
- One cancel producing two events for a capability, or a cancel racing a completion producing an event whose `status` is not the row's final status.
- A cancel path that ends a task without writing the event, and nobody noticing.
- A `cancelled` event reaching a capability whose user holds no `capability:<name>` grant under the task's channel ceiling (the existing authorization gate stays).
- A notifier written against the old contract mistaking a cancel for a completion without any sign in the payload: `status` is `cancelled` and `end_reason` and `actor` are present exactly for that status.

### 1.4 Constraints

- Store SQL lives only in `crates/store` (`cargo test -p kubeclaw-coordinator --lib sql_boundary`). The event rows are written inside the transaction (or the single statement) that moves the task, never afterwards (`task_event_outbox::enqueue_in_tx` for a transaction, a CTE for a batch statement, the trigger for a conversation delete).
- There is one vocabulary: `end_reason` and `actor` come from `task::cap_notice::end_reason_and_actor` over the live row, exactly as the capability's own cancel notice does. No second mapping.
- The self-cancel migration `0131` and its names are a prerequisite (section 2); this change is built on main after it merges.
- There are no current deployments: no mixed-version handling and no INSTALL rollout section.

## 2. Facts verified in the tree

- **The outbox.** `task_event_outbox` (migration `0058`) has `status TEXT NOT NULL CHECK (status IN ('completed','failed','timed_out'))`, an inline column check (its generated name is `task_event_outbox_status_check`; the migration verifies it by `pg_constraint`, not by assumption), `UNIQUE (event_id, capability)`, no foreign key to the manifest. `status` is audit only: the worker reads the live task row. `enqueue_in_tx(conn, task_id, result)` (`crates/store/src/task_event_outbox.rs`) inserts one row per `capability_manifest` row with `upstream IS NULL` and `hooks && <both spellings>`, one fresh `event_id`, `occurred_at = task.ended_at`, `status = task.status`, only for a task with `parent_task_id IS NULL`, any `source`; the status CHECK rejects a non-terminal task and rolls the caller back. It has no `source` or status filter of its own.
- **The three writers today.** `complete_task` (two places, `task.rs:1452` and `:1484`) and the sweeper `timeout_overdue` (one statement with `ev` and `ins` CTEs, `task.rs:1790` to `1797`). The CTE form is the precedent for a batch cancel.
- **The cancel writes in `crates/store`** (`grep "status = 'cancelled'"`): `finish_cancel` (`task.rs:1511`, the tail of `cancel_owned_task` (`tool:<user>`), `cancel_task_as` (`admin:`, `self:`, `api:`) and `cancel_task_labelled` (`capability:<name>` on a child, or the agent-runs cancel of a run)); the self-cancel change's `cancel_by_capability` (`capability-self:<name>`); the four sweeps `cancel_removed_capabilities`, `cancel_removed_tools`, `cancel_disabled_principal_jobs` and `cancel_task_system`; the insert of an already cancelled row in `create_task` (`refused`, `cancel_reason` `quota`, `anonymous` or `task_limit`); the principal erase (`principal_erase.rs:167`, `system:principal_erased`); and three database triggers: `cancel_tasks_of_conversation` (BEFORE DELETE on `conversation`; latest body migration `0127`, which also ends the egress rows of Jobs; fired by `conversation::erase_core`, by a channel-instance cascade and by any conversation delete of a conversation with a running task), `task_cancel_children` (migration `0120`, children only) and the same function's earlier definitions. `conversation::delete_orphan` and the retention delete refuse a conversation that has a running task, so they never reach the trigger.
- **The coordinator's principal erase** (`crates/coordinator/src/principal_erase.rs:171` to `:195`) cancels the principal's running tasks one by one through `cancel_task_as(.., actor.via())` (`admin` or `self`) before the store's erase transaction runs; the store erase then cancels any remaining running task as `system:principal_erased`, scrubs the rows, deletes `task_event_outbox` rows of the principal that are neither delivered nor given up (`delete_undelivered_for_principal`) and sets `erased_at` last. The principal must be `disabled` for the erase; the event worker defers (`principal_not_active`) while the principal is not active and gives up (`principal_erased`) once `erased_at` is set.
- **The worker.** `task::events::precheck_task` returns `task_not_terminal` for any status other than `Completed`, `Failed`, `TimedOut`, so a cancelled row is given up at once today; `prepare` then checks the principal, the channel (`channel_exists`), the manifest, the declared hook spelling and `authorize_capability_for` (the task channel's ceiling), mints the `task_event` identity and returns. `build_payload` reads the live row; `status` is `task.status.as_str()`. `queue_notice` (the hook's `_meta["kubeclaw/notice"]`) already skips a child, an `erased:` conversation ref and the system API channel.
- **The vocabulary.** `cap_notice::end_reason_and_actor(status, cancel_reason, cancelled_by)` gives, for a cancelled row: `capability_removed` and `tasks_undeclared` (actor `operator`), `conversation_deleted` (actor `user`), `refused` for `quota`, `anonymous` and `task_limit` (actor `system`), `cancelled` for `cancel_reason = 'cancelled'` with prefix `tool` or `api` (actor `user`), `admin` (actor `operator`), and, after the self-cancel change, `capability-self` and `capability` (actor `capability`); everything else, among them `tool_removed`, `background_undeclared`, `principal_disabled` and `parent_ended`, is `(other, system)`. `deadline` is only for `timed_out` and never occurs on a cancel event. `pair_of(&TaskRow)` is the entry point.
- **Existing pins that say the opposite.** `crates/store/tests/task_event_outbox.rs` (the CHECK refuses `cancelled`; `enqueue_refuses_a_task_that_is_not_terminal_and_a_cancelled_one`), `crates/store/tests/task_event_writes.rs` (`no_cancel_path_writes_an_event_and_a_completion_afterwards_still_does`, seven paths), `crates/coordinator/src/task/events.rs` (`precheck_covers_a_missing_task_and_every_non_terminal_status`), `crates/proto/tests/schemas.rs` (`task_complete_args_accept_and_reject` rejects `status` `cancelled`), `e2e/tests/task_complete_hook.rs` (`a_cancelled_task_sends_nothing_while_a_completed_control_does`), `e2e/tests/docs_task_complete_hook.rs` (the phrases "A cancelled task sends no event", `"no event" means "not finished"`, "never on a cancelled task", "cancel is not notified"), the echo reference capability (it refuses a status outside the three), and the self-cancel change's own tests and text that say a self-cancel writes no outbox row (section 4.7).
- **Docs that say it.** Author guide 5o ("When it fires", the status row of the payload table, the closing paragraph "The hook fires only when a task completed, failed or timed out"), `docs/PROJECT-STATE.md` (the bullet "A cancel is not notified"), the hook spec (the decision that a cancel is never sent, the non-goal, section 8, the doc-content line, the test list), `docs/capability-server-guide.md` and `docs/tool-author-guide.md` where they repeat the three statuses, the echo hook description, the JSON schema description and the SDK doc comment.
- **Accepted risks.** The highest is 608 before the self-cancel change; it takes 609 and 610; this change takes 611 and 612.

## 3. Requirements

Events:

- **CE1.** Every task that becomes `cancelled` through a path of section 4.2 (all of them except the principal erase) writes one `task_event_outbox` row per capability that declares `on_task_complete` in either spelling (`upstream IS NULL`), in the same transaction or statement as the status change, all rows sharing one `event_id`, with `status` `cancelled`, `occurred_at` equal to the task's `ended_at`, and no result snapshot. The selection is the one `enqueue_in_tx` uses: tasks with `parent_task_id IS NULL`, of any `source` (`capability`, `job`, `agent`); a child task writes no row. A task that is already ended, or that no statement moved, writes none.
- **CE2.** The call and its arguments are those of section 5o plus two members present exactly when `status` is `cancelled`: `end_reason` (`cancelled`, `capability_removed`, `tasks_undeclared`, `conversation_deleted`, `refused` or `other`) and `actor` (`user`, `operator`, `capability` or `system`). Both are computed at delivery from the live row by `cap_notice::pair_of`, so the event and the capability's own cancel notice and read always agree; `deadline` never appears. `event` stays `task_completed`. `result` and `result_truncated` are never sent for a cancel, whatever `include_result` says. `description` and `progress_note` are sent as for the other statuses. Neither the self-cancel reason (`cancel_note`) nor `cancelled_by` is in the payload.
- **CE3.** Exactly one event per capability per cancelled task: each writer's guard (`status = 'running'` under the row lock or in the statement) is the one that decides, so a task moved by two racing paths, or by a completion and a cancel, has one terminal write and therefore one set of rows; the row's `status` column and the live row's status agree.
- **CE4.** The cancel paths of section 4.2 are listed in one table and pinned by a test that scans `crates/store/src` and `crates/store/migrations` for writes that set a task to `cancelled`; a write that is neither listed as sending the event nor listed as excluded fails the test, and a listed sending write whose function or trigger body does not reach the enqueue fails it too.
- **CE5.** Erase. A cancel caused by a principal erase writes no event: the coordinator's erase path cancels through `cancel_task_for_erase` (no event), and the store's erase update writes none. Rows already written for the principal (a cancel the sweeps made earlier) are deleted undelivered by the erase as today; the worker defers while the principal is disabled and gives up `principal_erased` after the erase, so a row that slipped through is never delivered. A conversation erase, a conversation delete and a channel-instance cascade are not principal erases: their running tasks are cancelled by the trigger with `end_reason` `conversation_deleted` and `actor` `user`, and write the event. For a channel-instance cascade the row is then given up `channel_missing` (the channel is gone, as for a completion after the channel is deleted), so a notifier never hears of it and an operator sees a burst of give-ups on a channel delete.
- **CE6.** A self-cancel (the self-cancel change) writes the event in its own transaction, with `actor` `capability`. The capability that cancelled, if it declares the hook, is among the recipients like any other (no special case, as for the other statuses). The self-cancel's closed capability notice is unchanged.

Storage and worker:

- **CE7.** Migration `0132` replaces the outbox `status` CHECK with `completed, failed, timed_out, cancelled`, and replaces `cancel_tasks_of_conversation` with the `0127` body plus the event rows (CE1) for the tasks it cancels. The two spellings in the trigger are pinned to `task_event_outbox::hook_names()` by a test. No row is rewritten.
- **CE8.** `precheck_task` accepts `Cancelled`. Every other check of `prepare` is unchanged and applies to a cancel event: principal active (deferred while not, given up when erased), channel exists, manifest present, hook declared, the user's `capability:<name>` grant under the task channel's ceiling, the identity token, the 24-hour retry window, the audit rows.
- **CE9.** The hook's optional notice (`_meta["kubeclaw/notice"]`) is read and queued for a cancel as for the other statuses, except for a task cancelled with `cancel_reason` `conversation_deleted`: its conversation no longer exists, so no notice is queued (the event itself is delivered).
- **CE10.** The task-event outbox gauges, give-up counters and audit rows (`task_event:cancelled task=... outcome=...`) are the existing ones; nothing new is counted.

Contract surfaces:

- **CE11.** `crates/proto/schemas/hook-on-task-complete-args.schema.json`: `status` accepts `cancelled`; `end_reason` and `actor` are optional enums; a `cancelled` status requires both and any other status refuses both (`if`/`then`/`else`); unknown keys stay allowed. `OnTaskCompleteArgs` in the SDK gains `end_reason: Option<String>` and `actor: Option<String>` and `TaskStatus` gains `Cancelled`. The echo reference capability accepts `cancelled`, records `end_reason` and `actor`, and its hook description no longer says "never cancelled". The conformance sample payload (a completion) is unchanged and still validates.
- **CE12.** No manifest key, `hook_config` member, environment variable, metric, route or RBAC rule is added.

Docs and tests:

- **CE13.** The docs of section 5 say a cancel is sent and what the two arguments are, and no document keeps a sentence that a cancel sends no event.
- **CE14.** The tests of section 6 exist at the three levels, each guard has a control, and the pins that moved are updated in the same commit as the change that moves them.
- **CE15.** Two accepted risks (611 and 612) are recorded.

## 4. Design

### 4.1 The writers, by form

Three forms, one rule (the enqueue is part of the transition):

- **A transaction already open** (`finish_cancel`, `cancel_by_capability`, the refused insert of `create_task`): call `task_event_outbox::enqueue_in_tx(&mut *tx, id, None)` after the update and before the commit. It is unchanged; its status CHECK now accepts the cancelled row. For `finish_cancel` the call sits after the `UPDATE ... WHERE status = 'running'`, which the row lock taken by every caller guarantees moved the row. `finish_cancel` gains a parameter `events: CancelEvents` (`Send` or `Skip`) so one tail serves the erase function too.
- **A batch statement** (the four sweeps): each statement's `upd` CTE also returns `principal`, `ended_at` and `parent_task_id`, and gains the same `ev` and `ins` CTEs `timeout_overdue` has, produced by one helper (`fn cancel_event_ctes(hooks_param: u8) -> String`) so the fan-out text is written once for the four. `timeout_overdue` is not touched.
- **The trigger** `cancel_tasks_of_conversation` (migration `0132`): the `0127` body, with `upd` returning `principal`, `ended_at` and `parent_task_id`, and `ev` and `ins` CTEs inserting the rows, the hook names written as the two literals. A conversation's tasks are cancelled in one statement, so one `event_id` per task, as in the sweeps.

### 4.2 The cancel paths

| Path | Where | Event |
|---|---|---|
| The model's `kubeclaw/cancel_task` (user) | `cancel_owned_task` via `finish_cancel` | sent (`cancelled`, `user`) |
| Admin cancel, agent-runs API cancel | `cancel_task_as` via `finish_cancel` (`admin:`, `api:`) | sent (`cancelled`, `operator` / `user`) |
| A capability cancels a run through the agent-runs route | `cancel_task_labelled` via `finish_cancel` | sent for a task with no parent (a child writes none) |
| A capability cancels its own task | `cancel_by_capability` | sent (`cancelled`, `capability`) |
| A removed capability, or `uses.tasks` withdrawn | `cancel_removed_capabilities` | sent (`capability_removed` / `tasks_undeclared`, `operator`) |
| A removed tool, or `background` withdrawn (Jobs) | `cancel_removed_tools` | sent (`other`, `system`) |
| A disabled principal's Jobs and agent runs | `cancel_disabled_principal_jobs` | sent (`other`, `system`) |
| An unstarted agent run undone | `cancel_task_system` | sent (`other`, `system`) |
| A start refused at creation (`quota`, `anonymous`, `task_limit`) | `create_task` insert | sent (`refused`, `system`) |
| A conversation erase or delete | trigger `cancel_tasks_of_conversation` | sent (`conversation_deleted`, `user`) |
| A channel-instance delete (cascade) | trigger `cancel_tasks_of_conversation` | row written, then given up `channel_missing` (audit row, give-up counter): a notifier is never told |
| Children of an ended task | trigger `task_cancel_children` | none: a child has no row selected (`parent_task_id IS NOT NULL`) |
| A principal erase, operator or self | `cancel_task_for_erase`, and the store erase update | none (CE5) |

`cancel_task_system` and the refused insert cancel a task that never ran; a notifier that subscribed to its id cannot have, but a notifier that watches every task of a user (the common shape) hears of it like of any other, and the table says so.

### 4.3 The erase function

```rust
pub async fn cancel_task_for_erase(pool: &PgPool, id: TaskId, actor: PrincipalId, via: &str) -> anyhow::Result<CancelTaskOutcome>;
```

It is `cancel_task_as` with `CancelEvents::Skip`; `crates/coordinator/src/principal_erase.rs` calls it instead of `cancel_task_as`. `cancel_task_as` itself (the admin and API cancel) sends. A test pins that the coordinator's erase path does not call `cancel_task_as` (source scan beside the path table).

### 4.4 Migration `0132`

`crates/store/migrations/0132_task_cancel_events.sql`:

```sql
ALTER TABLE task_event_outbox DROP CONSTRAINT task_event_outbox_status_check;
ALTER TABLE task_event_outbox ADD CONSTRAINT task_event_outbox_status_check
    CHECK (status IN ('completed', 'failed', 'timed_out', 'cancelled'));
CREATE OR REPLACE FUNCTION cancel_tasks_of_conversation() RETURNS trigger AS $$ ... $$ LANGUAGE plpgsql;  -- 0127 body + ev/ins
```

The plan's first step proves the constraint name in a database before the DROP is written. The trigger body keeps the `0127` lock order (running tasks locked first, parents before children, then the one `UPDATE`) and its audit and egress CTEs; the new CTEs add rows to `task_event_outbox`, which has no lock-order interaction with `task`. The migration test pins the new CHECK (accepts `cancelled`, refuses `running` and an unknown value) and compares the trigger's rows to `enqueue_in_tx`'s for the same task (columns, shared `event_id`, `occurred_at`, parent exclusion, manifest selection).

### 4.5 The worker

`precheck_task` returns `None` for `Cancelled` as for the other three terminal statuses. `build_payload` adds, only when `task.status == TaskStatus::Cancelled`:

```rust
let (reason, actor) = cap_notice::pair_of(task);
p["end_reason"] = reason.as_str().into();
p["actor"] = actor.as_str().into();
```

`result` is absent because a cancel row has `result_text NULL`. `queue_notice` returns early for a task whose `cancel_reason` is `conversation_deleted`. `audit_reason` is unchanged (its `task_event:<status>` shows `cancelled`).

### 4.6 Schema, SDK, reference capability

The schema gains `end_reason` and `actor` enums and the conditional (CE11). The SDK keeps unknown values tolerant: `TaskStatus::Unknown` stays for a newer coordinator, `end_reason` and `actor` are strings (the vocabulary is the coordinator's, documented, additive). The echo capability's task log entry gains `end_reason` and `actor`; it accepts `cancelled`. The conformance suite is unchanged.

### 4.7 The self-cancel change's statements this supersedes

The self-cancel change says a self-cancel writes no hook event (its SC7 sentence "The hook event outbox gets no row" and its non-goal "Events for cancels to other capabilities"), pins that in `cancel_by_capability_writes_every_column_audit_and_closes_the_notice` and `a_self_cancel_ends_the_childrens_runs_and_sends_the_asker_no_notice` (an outbox-empty assertion), and may repeat it in its guide text and `e2e/tests/docs_self_cancel.rs`. This change replaces those assertions with the opposite (one row per declaring capability, `actor` `capability`), keeping every other half of those tests (the closed capability notice, no counter movement). The self-cancel docs test also pins "highest risk 610, no 611"; this change changes that pin to "609 and 610 exist" and the new docs test owns the highest-risk pin.

### 4.8 What does not change

- The delivery contract, the retry window, the audit rows, the token and the authorization of the hook.
- `completed`, `failed` and `timed_out` events and their payload.
- The capability's own `notifications/cancelled` and the read.
- The follow-up turn and every other consumer of `task.status`.

## 5. Docs to change

### 5.1 Where

- `docs/capability-author-guide.md` 5o: "When it fires" (now `completed`, `failed`, `timed_out` or `cancelled`; a cancel by anyone is sent, except when the user is erased; the warning "silence is not success" is replaced by "check `status`: it may be `cancelled`, and then `end_reason` and `actor` say why and who"); the payload table (`status` row; two new rows for `end_reason` and `actor` with their values, "present only for `cancelled`"; `result` "never for a cancel"); the worked outline (step 4 and 5: require `status` `completed` before sending "your task is done", send a different message, or none, for `cancelled`); the closing paragraph that says a cancel sends nothing (replaced); the give-up list is unchanged. 5g's cancellation section gains one sentence pointing to 5o for notifiers.
- `docs/specs/2026-10-28-v2-task-complete-hook.md`: a dated note under the status line, and `[Amended 2026-12-29: ...]` marks on that decision, the non-goal bullet, the doc-content line and section 8's last bullet, each pointing to this spec; the history stays readable.
- `docs/capability-server-guide.md`, `docs/tool-author-guide.md`, `docs/scenario-gaps.md` and `reference/capability-echo` text: wherever they list the three statuses or say never cancelled (found by `grep -rn "timed_out" docs reference | grep -i "on_task_complete\|task completion"` in the plan).
- `docs/PROJECT-STATE.md`: a status row; a "Current numbers" bullet (one migration `0132`; no route, variable, metric, RBAC rule, network rule or chart value; one trigger body; two payload members; risks 611 and 612); the bullet "A cancel is not notified" is replaced; the two risks.
- `docs/INSTALL.md`: one sentence that migration `0132` widens the outbox status check and replaces the conversation-delete trigger (no rollout note); the sentence in the task-events section that names the three statuses.
- `CHANGELOG.md` `[Unreleased]`: `### Changed` ("a notifier now receives `cancelled` events with `end_reason` and `actor`"; **Behaviour change** wording: a notifier that treated every event as a completion must read `status`) and an operator-change line for the migration. `docs/DOC-TESTS.md`: the new docs test's line.
- `e2e/tests/docs_cancel_events.rs` (new), `e2e/tests/docs_task_complete_hook.rs` (the pins of section 2 that move), `e2e/tests/docs_self_cancel.rs` (the risk pin of 4.7), `e2e/gate/no-cluster.txt` and `e2e/gate/baseline-durations.txt`.

### 5.2 Accepted risks

- **611. Every cancel is now an event, so a notifier sees more traffic and the volume is not opt-out (task cancel events).** A capability that declares `on_task_complete` receives an event for every cancelled task of every user that holds its grant: user and operator cancels, the sweeps, a conversation delete, and starts refused at creation (a user at its running-task limit, or an anonymous sender in a public channel, produces one per refused start; the start routes are rate limited as before). Each is an outbox row per declaring capability, held until delivered or given up after 24 hours. The bounds are the grant, the existing task limits and rate limits, the 8-row batch per tick and the 24-hour give-up; an operator removes the hook declaration or the grant.
- **612. A notifier that reads only that an event arrived can announce a cancelled task as done (task cancel events).** The payload says `status` `cancelled` and carries `end_reason` and `actor`, and the guide's outline checks `status`, but a notifier written against the three-status contract, or copied from an older outline, treats every event as a completion. The reference capability records the new members and the conformance sample is a completion, so neither catches it. A cancel is also news about what a user or an operator did (`actor`, `end_reason` `conversation_deleted`), sent to every authorized notifier.

## 6. Tests

### 6.1 Unit

- `precheck_task`: `Cancelled` is accepted, `Running` is `task_not_terminal`, `None` is `task_missing`.
- `build_payload`: a cancelled row has `end_reason` and `actor` (one case per row of the vocabulary: `tool:`, `api:`, `admin:`, `capability-self:`, `capability_removed`, `tasks_undeclared`, `conversation_deleted`, `quota`, `tool_removed` is `other`); a completed, failed and timed-out row has neither key; a cancelled row has no `result` even with a snapshot and `include_result`; `deadline` never appears; the payload has no `cancel_note` and no `cancelled_by`.
- `queue_notice`: not queued for `conversation_deleted`, queued for other cancels, still skipped for a child and an `erased:` ref.
- `cancel_event_ctes` produces the text the sweeps embed and nothing else (a snapshot of its shape).
- The event vocabulary equals the notice vocabulary (a table over every `cancel_reason` the store writes).

### 6.2 Integration (real Postgres)

Store (`crates/store/tests/task_cancel_events.rs`, `migrations_task_cancel_events.rs`, `task_cancel_paths_scan.rs`): the migration is `0132` and applied; the outbox CHECK accepts `cancelled` and refuses `running` and `bogus`; every path of the table in 4.2 writes one row per declaring capability with one shared `event_id` and the right `status` and `occurred_at` and no result text (a notifier and a second declaring capability, a capability without the hook gets none, an upstream manifest gets none); the principal erase (the coordinator-side function and the store update) writes none and the earlier rows are deleted undelivered; a cancel racing a completion, a timeout sweep and another cancel leaves one terminal write and one set of rows with the winner's status (many iterations); a child cancel writes none; the refused insert writes one; the conversation erase and a channel-instance cascade write one per running task (and a second conversation delete writes none); the trigger's rows equal `enqueue_in_tx`'s for the same task; `cancel_by_capability` writes the row in its transaction; a failure after the update (an enqueue error) rolls the cancel back for `finish_cancel`; the scan lists every write and fails on an unlisted one (a synthetic file in a temp copy, and the table's rows each reach the enqueue); the coordinator erase path does not call `cancel_task_as`.

Coordinator (`crates/coordinator/tests/task_events.rs` and `task_cancel_events_delivery.rs`): a user cancel, an operator cancel and a self-cancel are delivered to a declaring capability with the exact `end_reason` and `actor`; a cancel event is refused without the user's grant (`not_authorized`, audited) and deferred for a disabled principal; a conversation-deleted cancel is delivered and queues no notice; a notice from a cancel event for another cancel is queued; retries and the 24-hour give-up work as for a completion (one case); an erased principal's cancel is never delivered.

Contract (`crates/proto/tests/schemas.rs`, SDK tests, echo tests): the schema accepts a cancelled payload with both members, refuses it without either, refuses `end_reason` on a completed payload, refuses an unknown `end_reason` and `actor`; the SDK parses a cancelled event and an unknown status; echo records and accepts it.

### 6.3 Cluster e2e (the e2e profile; compile-checked where written, run on the cluster only)

In `e2e/tests/task_complete_hook.rs`:

- `a_cancelled_task_is_told_to_a_notifier_with_the_end_reason_and_the_actor` (replaces the test that says nothing is sent): an operator cancel through `kubeclaw-admin task cancel`; echo is told once with `status` `cancelled`, `end_reason` `cancelled`, `actor` `operator`, no `result`, `end_reason` and `actor` in `payload_keys`; the outbox row is delivered; a completed control task has neither key.
- `a_self_cancel_and_a_conversation_delete_are_told_to_a_notifier`: a self-cancel with echo's service token gives `actor` `capability`; a conversation erase with a running task gives `end_reason` `conversation_deleted`, `actor` `user`, and no notice is queued for it; a control cancel by a user the notifier has no grant for is skipped and audited `skipped:not_authorized`.

### 6.4 Docs tests and the pins that move

`e2e/tests/docs_cancel_events.rs` (listed in `e2e/gate/no-cluster.txt` and `baseline-durations.txt`) pins the guide's 5o sentences and table rows, the replaced sentences (the old phrases are absent), the hook spec's amendment marks, the PROJECT-STATE row, bullet and risks 611 and 612 by their exact headings (highest 612, no 613), the INSTALL and CHANGELOG lines, the DOC-TESTS line, the words the shipped docs avoid, and that the requirement ids `CE1` to `CE15` appear only in the spec and in this file. Pins that move in the same commits: `docs_task_complete_hook.rs` (the four phrases of section 2), `docs_self_cancel.rs` (4.7), the store and proto pins of section 2 (with the code they pin), and any guide sentence another docs test quotes (found by running the docs binaries).

## 7. Compatibility

There are no current deployments: the migration, the writers, the worker and the schema ship together. A notifier sees a new `status` value and two new members; the schema allows unknown keys, so a tolerant notifier keeps working and a strict one needs the new enum values (risk 612). `kubeclaw-capability-sdk` adds a `TaskStatus` variant to a `#[non_exhaustive]` enum and two optional fields to a `#[non_exhaustive]` struct (additive). The outbox CHECK is widened by one value.

## 8. What is not built

- A per-capability opt-out of cancel events, a filter by `end_reason`, or a separate hook.
- The self-cancel reason, `cancelled_by` or any user-chosen text in the event.
- Events for child runs, for an erased principal's tasks, or for tasks that ended before a capability registered.
- A metric split by status (the outbox counters are not by status today).
