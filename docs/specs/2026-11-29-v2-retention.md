# v2 retention

Status: approved r2 (auto-develop; coherent at round 2, r2 notes applied). Cycle 3 of the 2026-11-29 architectural-review
programme (integration branch `programme/arch-review`).

## 1. Request

User, verbatim: "Deliver all the architectural fixes using auto-develop, then fix all the docs, then sequentially fix the
partial and absent status scenarios". Findings addressed: "Nothing is pruned. `authz_audit`, messages, task results (up to
16 MiB each) and agent runs grow without bound; INSTALL says to size for unbounded growth."; blob "garbage collection is
opportunistic (unreferenced blobs are swept only when another upload happens)".

Constraints: safe upgrades (no loss of data an operator reasonably expects to keep without an explicit, documented choice);
existing patterns; YAGNI; single-replica coordinator.

## 2. Decision log

| # | Question | Chosen | Why | Conf. |
|---|---|---|---|---|
| T1 | Scope | Operational growth only: audit rows, finished outbox rows, retained task results, finished agent-run rows, blob sweep timing. Age-based deletion of conversations and messages is deferred to the data-governance scenario; conversation data is still kept until deleted or erased. | Conversation deletion by age is user-data policy | high |
| T2 | Audit rows | `KUBECLAW_RETENTION_AUDIT_DAYS`: unset or 0 keeps forever (default); otherwise 7..=3650. | Security record; explicit choice; the minimum protects recent-history readers | high |
| T3 | Finished rows of `principal_lifecycle_outbox` and `task_event_outbox` | `KUBECLAW_RETENTION_OUTBOX_DAYS`: default 30, range 1..=3650, 0 keeps forever. Deletes rows whose `delivered_at` or `gave_up_at` is older; never pending rows. `kubeclaw_outbox_gave_up` therefore falls as dead letters age out; alerts on it should fire on increase. | No reader for finished rows; matches the approvals pruner | medium |
| T4 | Results retained after `undeliverable` or `refused` | `KUBECLAW_RETENTION_TASK_RESULT_DAYS`: unset or 0 keeps forever (default); otherwise 1..=3650. For tasks in those delivery states with `ended_at` older than N days: `result_content` is set NULL and the new column `result_pruned_at` set; `result_preview` is kept (`task_result_shape` requires a non-NULL preview for completed and failed tasks, and the preview is small). Nothing else is touched; the row is never deleted. Admin `GET /admin/tasks/:id` returns `result_pruned_at`. Erase paths null the result (and replace the preview with `[erased]`) without setting it. | Admin-visible data must not vanish on upgrade without a choice | medium |
| T5 | Finished agent-run rows | `KUBECLAW_RETENTION_AGENT_RUN_DAYS`: unset or 0 keeps forever (default); otherwise 1..=3650. Deletes rows in one of the six terminal statuses (explicit predicate) with `ended_at` older than N days. Approvals and child runs that referenced a pruned run show a null run or parent. | Opt-in; safe by foreign-key design | medium |
| T6 | Blob garbage collection | The existing `sweep_orphaned_blobs` predicate also runs in every retention pass, whatever the day settings; the upload-time call stays. Not configurable. | Same safety as today without waiting for an upload | high |
| T7 | Mechanism | One always-on registered loop `retention`: first pass 5 minutes after start, then hourly; the test-only `KUBECLAW_RETENTION_TICK_SECS` sets both the initial delay and the period. The pass is `run_pass(pool, settings) -> PassReport`, callable from tests. Batches of 5000 rows per statement, at most 20 batches per class per pass (100,000 rows per class per hour; documented drain rate). Each class has its own error scope; the pass is Failed if any class failed. Counter `kubeclaw_retention_deleted_total{class}`; classes `audit`, `lifecycle_outbox`, `task_event_outbox`, `task_result`, `agent_run`, `blob`. | Bounded lock time and WAL per pass | high |
| T8 | Serving the predicates | (a) `authz_audit`: no new index; each batch takes the oldest 5000 rows by primary key and deletes those older than the cutoff, stopping when a batch deletes fewer than it took (ids track `created_at`; an out-of-order row is only left for a later pass, never deleted early). (b) Outboxes: migration 0090 adds a partial index per table on `COALESCE(delivered_at, gave_up_at)` over finished rows; pending rows are never in the window. (c) Task results: partial index on `ended_at` where the result is present and delivery is `undeliverable` or `refused`. (d) Agent runs: keyset scan, oldest `created_at` first, over the existing index, cursor advanced every batch and held per pass only. | Correct stop rule per table; no long build on the largest table | medium |
| T9 | Existing fixed pruners | Unchanged. | Not in the finding | high |
| T10 | Deferred | Manual prune command, audit export, partitioning, moving blobs out of Postgres (blob storage in Postgres is unchanged by this cycle). | Separate, larger changes | high |
| T11 | Docs | INSTALL "Retention" rewritten as one table of every pruner, old and new, plus what is never pruned and the drain rate; the "no retention job" and "unbounded growth" sentences corrected. CHANGELOG states prominently the one default that newly deletes data on upgrade (finished outbox rows after 30 days; 0 keeps) and the gauge consequence. | Behaviour change explicit | high |
| T12 | Tests | Unit: config parsing; batch and cursor logic. Store integration per class: old deleted, new kept; pending outbox rows with the lowest ids never deleted and never stall pruning of more than 5000 finished rows behind them; live runs never deleted and do not stall older terminal runs behind them, across passes; delivered-task results untouched; erase does not set `result_pruned_at`; 0 disables; batch cap respected and the next pass continues. Coordinator integration: `run_pass` with all classes; a failing class does not stop the others; counter values; blob sweep without an upload. Real binary: loop registered and running. e2e: the loop is running and the counter family is exposed. | Three levels | high |

## 3. Round notes

Round 1 (not coherent): the primary-key stop rule would stall on outboxes and agent runs; task-result wording; defaults versus
upgrade safety; test tick and initial delay. Round 2 (coherent): partial indexes and keyset cursor, task-result default 0,
tick sets both delays; notes applied: out-of-order audit rows, per-pass cursor, drain rate, erase interaction.

## 4. Implementation notes

- Constraint found while implementing T4: `task_result_shape` (migration 0029, lines 55-58) requires `result_preview IS NOT NULL` for
  `completed` and `failed` tasks, and undeliverable or refused tasks have one of those statuses, so the preview cannot be set NULL.
  `result_content` may be NULL for any status.
- Ruling: the retention pass sets only `result_content` to NULL and `result_pruned_at` to now(). `result_preview` stays: it is small
  and capped, still useful to an admin looking at the task, and keeping it needs no constraint change and no placeholder. The partial
  index predicate is `result_content IS NOT NULL AND delivery_status IN ('undeliverable','refused')`.
- Review fixes (second round):
  - Audit loop: a batch that took fewer rows than the batch size (`taken < batch`) also ends the class, so an empty or drained table is one
    statement, not 20. Other stop rules: counted classes stop when a batch affects fewer than `batch` rows; agent runs stop when no cursor
    is returned; every class stops at `max_batches`. They are small pure functions in `crates/coordinator/src/retention.rs`, unit-tested.
  - The agent-run window is bounded by `created_at < now() - age`: a deletable run has `created_at <= ended_at < cutoff`, so the scan ends at
    the cutoff and never re-reads retained, too-new rows. Status and `ended_at` filters are unchanged; `RunBatch.examined` reports the window size.
  - Concurrency: candidates are selected `ORDER BY <index order>, id LIMIT n FOR UPDATE SKIP LOCKED` and the outer UPDATE/DELETE repeats the
    state predicate (finished outbox rows; `result_content IS NOT NULL AND delivery_status IN (...)`; terminal status and `ended_at`), so a row
    a user or conversation erase nulled concurrently never gets `result_pruned_at`. The agent-run window is not locked (a skipped row must not
    shorten it and stall the cursor): a separate candidate CTE locks `FOR UPDATE OF r SKIP LOCKED`. Audit rows are immutable, so the audit
    batch keeps its CTE shape without SKIP LOCKED and only repeats the cutoff predicate. Every batch runs in a transaction with
    `SET LOCAL lock_timeout = '2s'` and `statement_timeout = '60s'`; a timeout is an error for that class in that pass.
  - The loop wraps each pass in `catch_unwind` (`PassResult::Panicked`), sleeps 50 ms between batches (zero in tests) and stops between
    batches and classes when `supervise::is_shutting_down()`; the stop predicate is a parameter (`run_pass_until`), so tests drive it without the global flag.
  - New counter `kubeclaw_outbox_gave_up_total{outbox}` (`channel_outbound`, `lifecycle`, `task_event`), incremented when a row is marked given up
    (`channel_outbound`: `failed` or `expired`). The gauge `kubeclaw_outbox_gave_up` falls as retention prunes dead letters, so `delta()` on it
    can miss a new one; the counter never falls. Alert on `increase(kubeclaw_outbox_gave_up_total[1h]) > 0`.
  - Migration 0090 on large installs: the three index builds run inside the startup migration within the `startupProbe` budget (5 minutes).
    Operators of very large installs raise `failureThreshold` for that rollout or pre-build the indexes with `CREATE INDEX CONCURRENTLY IF NOT
    EXISTS` (INSTALL "Retention"); an interrupted concurrent build leaves an INVALID index to drop and rebuild. The same holds for migration 0089.
