# v2 subagent run ownership and leases

Status: approved r5 (3 coherence rounds; the user chose one fix-verification pass; its deadline-predicate finding applied). Addresses the subagent half of PROJECT-STATE risks 111/292
("Subagent runs assume ONE coordinator replica ... a restart fails running runs; with two replicas a peer's live runs would
be failed") and is the base for cycle 6 (resume from persisted transcripts).

## 1. Request

User, verbatim: "Deliver all items in the suggested order"; item 5: "Multi-replica (agent_run owner/lease)". Programme
constraints: security model, existing patterns (lease-conditional writes as in `lifecycle_outbox`, SKIP LOCKED claims),
YAGNI; cycle 6 (persisted transcripts, resume) follows and builds on this.

## 2. Today (facts)

- `claim_pending` uses `FOR UPDATE OF r SKIP LOCKED` but records no owner. `reconcile_startup` fails EVERY `running`
  agent_run row whose `started_at` is before this process's start (application clock vs DB clock), foreground and
  background, completing background tasks with `coordinator_restarted`. Comment: single-replica assumption (risk 111).
- The coordinator as a whole is single-replica by design: turn ordering/queue, cancel registry, LiveTurns (gateway
  Turn-mode liveness and per-turn budgets/slots), pending approvals, admin sessions, Jobs reconciler are in process memory
  (risks 111, 169, 189, 203, 229, 284; INSTALL "Run exactly one coordinator replica"; Deployment `replicas: 1`,
  `strategy: Recreate`).
- Leases already used: `principal_lifecycle_outbox.leased_until`, `task_event_outbox`, task delivery `next_attempt_at`,
  all with lease-conditional writes.
- No process identity exists (only `process_started`).

## 3. Decision log

| # | Question | Options | Chosen | Why | Conf. |
|---|---|---|---|---|---|
| L1 | Scope and value | (a) make the coordinator multi-replica; (b) agent-run ownership + lease + lease-based recovery, coordinator stays single-replica; (c) docs only | (b). Every `running` agent_run row has an owner process and a lease; a dead owner's rows are recovered by lease expiry, in database time, by any process. Value delivered now: no clock-based boot reconcile; a second or overlapping coordinator process (manual pod, a future rolling strategy) no longer fails another's live agent runs; graceful shutdown hands runs over at once (L11). Value for cycle 6: this is the claim/lease seam — cycle 6 changes the recovery OUTCOME of a background row from `failed` to re-queued `pending` (resume from its stored transcript); nothing else in this cycle's mechanism changes. NOT claimed: multi-replica support (turn ordering, LiveTurns, approvals, admin sessions, Jobs stay per process; `replicas: 1`; INSTALL keeps "run one coordinator"). | (a) is a programme of its own; (b) is the base cycle 6 needs | medium |
| L2 | Process identity | (a) pod name; (b) UUID per process | (b): `instance_id = Uuid::new_v4()` at startup, logged at info; held per `TurnDeps`/`BackgroundJobs` instance (not a global), so tests can run two instances against one DB. | No deploy change; testable | high |
| L3 | Columns | — | Migration `0076_agent_run_lease.sql`: `agent_run.owner_instance UUID NULL`, `lease_until TIMESTAMPTZ NULL`; partial index `(lease_until) WHERE status = 'running'`. Applied while the old coordinator is stopped (Deployment `strategy: Recreate`, documented), so NULL-lease running rows belong to a dead process. Admin run view shows both. | Additive | high |
| L4 | Acquire | — | Foreground insert (`status='running'`) and `claim_pending` set `owner_instance = me`, `lease_until = now() + lease` in the same statement. | Owned from the first running moment | high |
| L5 | Renew, fence, stop | (a) per-row renew; (b) one statement per process per tick | (b): a heartbeat task every `lease/3`: `UPDATE agent_run SET lease_until = now() + $lease WHERE owner_instance = $me AND status = 'running' RETURNING id` (conditional on status only, so a renew racing an expiry is decided by row order: whichever conditional UPDATE commits first wins, and recovery's own predicate re-checks `lease_until < now()`). FENCING: every write that ENDS or updates a still-running row — `finish` (and its callers `finish_with_retry`, `end_stopped`, `end_failed`, the `RunRowGuard` drop path), counters, `set_task_text` — takes the owner and adds `AND owner_instance = $me` to its `status IN ('pending','running')` predicate (pending rows have no owner; `finish_pending_of_ended_tasks` keeps its own predicate). `set_result_preview` keeps the hardening D4 rule for ended rows and gets the owner predicate only for a running row: `WHERE id = $1 AND ((status = 'running' AND owner_instance = $me AND mode = 'background') OR status NOT IN ('pending','running'))` — so delivery's post-end guarded preview is never dropped whoever ended the row; `finish` and recovery may clear or keep the owner without affecting it (store tests updated). A fenced write is a no-op. BACKGROUND runs: the existing in-flight registry gains a stop handle; a background id absent from the heartbeat's returned set is aborted at once (its future dropped; no wait for an in-flight tool call — a side effect already started is not undone; at-most-once is not promised and is documented). If the heartbeat fails (DB error), each background run aborts itself when its last confirmed renewal (monotonic `Instant` taken BEFORE the statement) + lease − margin (lease/6) passes. FOREGROUND runs: no stop handle (none exists; the turn owns them) — the lease serves recovery only, fencing is the owner predicate on writes, and deadline enforcement stays the turn's job. The heartbeat uses its own short pool-acquire timeout. | One round trip per tick; a recovered background run stops driving tools; no new foreground plumbing | medium |
| L6 | Recovery order and invariant | (a) task then row (today); (b) row then task | (b), for both owner and recovery: THE ROW IS THE AUTHORITY. Owner: on completion of a BACKGROUND row (`task_id IS NOT NULL`), one transaction: lock the task row `SELECT status FROM task WHERE id = $task FOR UPDATE` (the same lock order `admin_cancel_task` uses, so no deadlock), then the owner-conditional `finish`, then `complete_task`, then commit — so a cancel or timeout either happened before (row gets `stopped_status`) or waits until after (task already completed; cancel is a no-op). FOREGROUND rows (`task_id IS NULL`) keep a plain owner-conditional `finish` with the run's own ending. Background details: if the task is still `running` AND `deadline_at > now()` (the predicate `complete_task` itself uses) the row gets the run's own ending; if the task already ended (cancelled or timed out during the last call) the row gets `stopped_status` (cancelled / timed_out) — so the row never claims success on an ended task; only if that statement wrote does the owner call `complete_task` with the result, whose outcome no longer changes the row; if it was fenced, nothing further (the foreground turn sees `Ok(false)`; `record_end` runs only when finish wrote). Recovery (agent pass, every tick, every process, LIMIT 20): select expired `running` rows (`lease_until IS NULL OR lease_until < now()`) `FOR UPDATE SKIP LOCKED`, `UPDATE … SET status='failed', ended_at=now(), result_preview=<fixed>, owner_instance=NULL` RETURNING; then complete each recovered background row's task with `coordinator_restarted` (fixed text, unchanged; now "the process running it stopped"). A row ended while its task stays `running` (crash between the two writes, or `complete_with_retry` exhausting its retries): a state-keyed sweep step selects `mode='background'` rows with an ended status whose task is still `running`, whose `ended_at` is older than one lease (so an owner still retrying `complete_task` is never pre-empted; with the transaction above this only happens after a crash or a lost connection), and completes the task idempotently (`AlreadyCompleted`/`NotRunning` are fine) with a fixed text chosen by row status: `coordinator_restarted` for a recovered row, otherwise `the subagent's result was lost` (is_error). The deadline sweeper (`task::timeout_overdue`, every tick) remains the backstop. Metrics are recorded only by the statement that actually ended the row (RETURNING), in both paths, so nothing is double-counted. `reconcile_startup`, its clock cutoff, `first_agent_pass` and `retry_agent_startup` are removed. | Whoever wins the row decides the task; no succeeded task with a failed row except the documented crash gap | medium |
| L7 | Lease length | — | `KUBECLAW_AGENT_RUN_LEASE_SECONDS`, default 60, range 15..=600; heartbeat lease/3; margin lease/6. Tests set it below the range through the constructor (not the env); the e2e profile sets 15. | Recovery within a minute | high |
| L8 | Pending rows | — | Unchanged: unowned until claimed; `finish_pending_of_ended_tasks` unchanged. | They lose nothing | high |
| L9 | Cancellation | — | Unchanged (watcher polls the task row; works across processes). | Already replica-safe | high |
| L10 | Gateway and LiveTurns | — | Unchanged and documented: a background run's inner calls are checked against the owning process's LiveTurns; with the supported single replica that is always the owner. A multi-replica gateway needs DB-backed turn liveness (out of scope; noted on risk 111). | Scope | high |
| L11 | Graceful shutdown | (a) let leases expire; (b) release | (b): on shutdown, after the background runs are stopped, one statement `UPDATE agent_run SET lease_until = now() WHERE owner_instance = $me AND status = 'running'`, so the next process recovers them on its first pass instead of up to one lease later. | One statement; faster restart recovery | high |

## 4. Design

- store: migration; `agent_run::{insert, claim_pending}` take `owner, lease`; `renew_leases(owner, lease) -> Vec<Uuid>`;
  `recover_expired(limit) -> Vec<RunRow>`; owner predicates on running-row writes.
- coordinator: `instance_id`; config `agent_run_lease`; heartbeat task spawned at startup with shutdown and a test seam
  to pause it; the background in-flight registry gains stop handles; owner-first completion order; `reconcile_startup`
  replaced by recovery in the agent pass; self-stop timer per background run; lease release on graceful shutdown.
- Docs: INSTALL "Operating subagents" (after a restart: recovered within one lease; overlapping processes are safe for
  agent runs; the coordinator still runs one replica for the other reasons), PROJECT-STATE (risk 292 rewritten; risk 111
  note), CHANGELOG, env row.

## 5. Testing

- store: acquire sets owner/lease; renew returns only own running rows; recover takes only expired/NULL rows, SKIP LOCKED;
  owner predicate makes a foreign finish a no-op.
- coordinator: two `TurnDeps`-like process instances against one DB (two instance ids): B's startup does NOT fail A's
  live runs (the regression of risk 292); A stops heartbeating (simulated by stopping its heartbeat task) → B recovers A's
  rows after the lease, completes the task with `coordinator_restarted`, and A's run is fenced (stopped, no further writes)
  when A's next heartbeat returns without the id; heartbeat DB failure → self-stop at lease − margin; config range.
- coordinator, more: owner-first order (fenced owner completes nothing); recovery-sweep completes a task left running after
  a crash between row and task; metrics counted once (deltas, not absolute, since counters are process-global); graceful
  shutdown releases leases.
- e2e (lease 15 s in the e2e profile): restart the coordinator Pod during a background run → `failed`
  (`coordinator_restarted`) on the new Pod's first passes (lease released on graceful shutdown).

## 6. Round notes

Implementation note (Task 4): L6's "then `complete_task`" is skipped when the task has already ended or is past its deadline (the finish then wrote the stopped status); a past-deadline task is left to the deadline sweeper (`timeout_overdue`), at most one tick later, and the result is discarded; the finish and the skipped `complete_task` are one transaction, so there is no crash gap between them, and the state-keyed sweep after one lease is only the backstop (risk 318).

Final review: a background run stays registered (so its row stays renewed) until `complete_run` returns, not only until its loop ends; a fencing cancel during the final write is harmless because every write is owner-conditional. Graceful shutdown waits for the agent pass in flight before its release, so no claim commits after it. Recovery and its sweep stop for the pass after three timeouts or database errors (one failing row does not starve the rows behind it).

Verification (r4 → r5): the task-derived rule also requires `deadline_at > now()`. Plan notes: add `complete_task_in_tx` (the pool versions become wrappers; the timeout branch returns a flag instead of committing); all three background `complete_with_retry` paths use the transaction form, one transaction per attempt with the sleep outside; lock order task → agent_run; recovery completes tasks only after its row update commits, never nested; backoff total < lease.
Round 3 (r3 → r4): foreground rows (`task_id IS NULL`) excluded from the task-derived rule; background finish + complete_task in one transaction with the task locked `FOR UPDATE` first (closes the cancel race and the finish/complete window); sweep grace = one lease.
Round 2 (r2 → r3): owner finish reads the task status in the same statement (no success on an ended task); `set_result_preview` owner predicate only for running rows (D4 post-end writes kept); state-keyed task sweep with grace and fixed texts by status; owner predicate on every ending path, `record_end` only on a write.
Round 1 (r1 → r2): C1 value stated, cycle 6 seam named (failed → pending), no multi-replica claim; C2 foreground: lease for recovery and owner-predicate fencing only, no new handle; C3 renew conditional on status only; C4 row-first order for owner and recovery, recovery sweep, crash gap documented; C5 at-most-once not promised, abort not wait; C6 NULL leases safe under Recreate; C7 reconcile_startup and its retry flags removed, LIMIT, metrics on RETURNING; C8 deadlines stay with the turn; C9 monotonic self-stop clock, shutdown release, heartbeat acquire timeout, test lease override; C10 per-instance state, pause seam, metric deltas, e2e lease 15 s.
