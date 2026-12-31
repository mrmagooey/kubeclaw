# v2 task-scoped workspaces: warm sandbox pods and managed volumes that live as long as a task

Status: built. Sections 9 (the audit paragraph), 6.5 and 14 (the sweeps are leader duties) and the `TaskEnded` naming describe what was built; the amendments of section 11 are applied to the earlier specs.
Builds on `docs/specs/2026-11-26-v2-warm-sandboxes.md` (cited as "W": warm sandbox pods, W1-W14), `docs/specs/2026-11-26-v2-managed-volumes.md` (cited as "V":
managed PVC volumes, V1-V16), `docs/specs/2026-12-22-v2-capability-background-runs.md` (capability-started background runs under a parent task) and
`docs/specs/2026-12-11-v2-coordinator-ha.md` (rows are the truth; any replica may act). It amends W2, W10 and W14 and V1, V2 and V4 (section 10).

## 1. Context and request

An agent engine runs as a kubeclaw capability. A user's request becomes a capability task (the parent task). The engine starts several
sibling background agent runs under it (`POST /v1/agent-runs` with `"background": true`; the run's `parent_task_id` is the engine task). Those runs execute
commands through `kubeclaw/sandbox_exec` and need files to persist across calls and across the sibling runs of the same engine task, to be invisible to
the user's other tasks, and to be cleaned up when the task ends.

The need, as triaged and agreed: "persistent per-task workspace or managed volume; ... per-run sandbox lifecycle". Defined as: "Workspace scoped to a
task, and a sandbox tied to a run. Warm sandboxes and volumes are keyed by user and conversation, not by task. A warm sandbox's maximum life is 4 h, while a
run can last 24 h. A warm sandbox can't mount a volume. Sibling runs and live turns share one pod, which serves one call at a time. Needed: a `task` scope for
volumes and warm sandboxes that lives as long as the parent task, and volumes on warm pods."

Constraints that bind the design: identity is pinned from rows, never from model text; no new authority (grants and approvals are unchanged); fail closed;
coordinator HA is active/active and rows are the truth; every cleanup path must be reachable by any replica; follow the existing patterns of W and V; YAGNI.

## 2. Facts the design rests on (verified in the tree)

Warm sandboxes
- Key `(sandbox, principal, conversation_id)`; tables `warm_sandbox` and `warm_sandbox_scope` (migration 0083). The live unique index is `warm_sandbox_live_idx`
  (`WHERE state <> 'stopping'`); `warm_sandbox_scope` has the composite primary key `(sandbox, principal, conversation_id)` and the generation counter.
- `crates/store/src/warm_sandbox.rs`: `start_row` (locks the user and the conversation `FOR SHARE`, then the cap advisory lock, upserts the scope row, inserts the
  `starting` row), `claim`, `peek`, `release`, `mark_stopping`, `lapse_leases`, `stop_idle_and_expired` (the ceiling clause `created_at + ceiling < now()` sits in
  both the `CASE` and the `WHERE`), `stop_orphaned`, `delete_row` (only a `stopping` row), `erase_conversation`, `erase_principal` (plain `UPDATE ... stopping`
  in the erase transaction), `drop_stale_scopes`. `StartError` has `Gone` (conversation or principal gone), `Exists`, `CapExceeded` and `Db`; the task feature adds `TaskEnded` (the task is not running), `Busy` (40P01 or 40001) and `VolumeBusy` (a volume is held or leased by another sandbox).
- `crates/coordinator/src/turn/warm.rs`: `dispatch`, `start`, `reap` and `reap_inline` (delete the pod, then poll `warm_pod_exists`; `INLINE_SETTLE` is 8 s),
  `drop_row_without_pod`, `wait_for_change` (busy wait `BUSY_WAIT_MAX` 30 s, poll 250 ms), `START_WAIT` 120 s, `RESET_NOTE`, the refusal constants `BUSY`,
  `TOO_MANY`, `COULD_NOT_START`, `CONVERSATION_GONE`. The pod is built from `WarmPodSpec { pod_name, warm_id, tool, lifetime, work: WorkSource }` and `/work` is an
  emptyDir today.
- `crates/coordinator/src/task/warm_sweep.rs`: `sweep_once` runs lapse, disabled, idle/expired, principal and orphaned as database steps, then returns early when
  `!deps.jobs.warm_available()`, then `reap_stopping`, the pod comparison, the network check and the orphan-pod step. `EVERY` is 30 s.
- Config: `KUBECLAW_SANDBOX_WARM` (default false), `_MAX_SECONDS` (default 3600, `300..=14400`), `_PER_PRINCIPAL` (default 2, `1..=10`), `_TOTAL` (default 50,
  `1..=500`); `SandboxWarm` in `turn/control.rs`. The sandbox manifest `warm` block is `{idle_seconds, max_seconds}`, validated by `validate_warm` in
  `admin/sandbox_routes.rs`; `warm` with `volumes` is refused there today. `Warm` and `SandboxEntry::fingerprint` (`turn/sandbox.rs`) carry the block; the
  fingerprint adds `volumes` only when there are some, so a sandbox without them fingerprints as before.
- The model text of a warm sandbox comes from `state_sentence` (`turn/sandbox.rs`); the listing is `offer_inner`, which skips a sandbox whose `volume::listed`
  check fails.

Managed volumes
- `volume_class` and `managed_volume` (migration 0084; index added by 0107). `managed_volume.scope` is CHECKed to `principal` or `conversation`; the inline check
  generated the names `volume_class_scope_check` and `managed_volume_scope_check`; the named constraints are `volume_class_scope_shape` and
  `managed_volume_scope_key`; the live unique index `managed_volume_live_idx` is `(class, principal, conversation_id) NULLS NOT DISTINCT WHERE state <> 'erasing'`.
  `NULLS NOT DISTINCT` already requires PostgreSQL 15, which INSTALL states as the floor for external databases.
- `crates/store/src/volume.rs`: `create_instance` (busy and unprovisioned, per-call lease), `mark_provisioned`, `acquire`, `heartbeat`, `release`, `lapsed_busy`
  (`lease_until < now()`, so a row without a lease never matches), `return_to_ready`, `abandon`, `mark_erasing`, `mark_class_erasing`, `stop_idle` (`state = 'ready'`
  and `idle_days IS NOT NULL`), `erasing_rows`, `delete_row`, `erase_conversation`, `erase_principal`, `put_class` (refuses a change of `scope`, `size_mib` or
  `storage_class` while any instance exists).
- `crates/coordinator/src/turn/volume.rs`: `acquire`/`take`/`create` (per-call leases, ascending id order), `listed`, `sentences`, the refusal texts
  (`the volume '<class>' is busy; try again`, `... needs a conversation`, `managed volumes are not enabled on this install`). A turn without a conversation carries
  the nil conversation id (`ctx.conversation.0.is_nil()`).
- `crates/coordinator/src/task/volume_sweep.rs`: runs every 60 s; the lapse step needs Kubernetes, the idle step is database-only, the erasing step deletes PVCs.
- Config: `KUBECLAW_VOLUMES` (default false), `KUBECLAW_VOLUME_MAX_MIB`, `KUBECLAW_VOLUME_PER_PRINCIPAL` (default 10, `1..=100`),
  `KUBECLAW_VOLUME_PRINCIPAL_MAX_MIB`, `KUBECLAW_VOLUME_TOTAL`. All caps count every row including `erasing`.

Erase and task end
- The erase transactions (`conversation.rs` erase, `principal_erase.rs`, `retention.rs`) call `warm_sandbox::erase_*` first and `volume::erase_*` second, in one
  transaction, and the pods and PVCs are deleted after commit.
- A tool call's `TurnContext` has no task id. A background run's own task id is its run id; `task.parent_task_id` (migration 0120) is set only on the child task
  of a capability-started run. `TurnKind::AgentRun { run, user_present, depth, nest }` is built by `background_context` (`task/agent.rs`, called from `execute`)
  and by `inner_context` (`turn/agent/run.rs`, for a foreground child).
- A task is over when `task.status <> 'running'`; `task.ended_at` is set exactly then (`task_ended_shape`, migration 0029). Migration 0122 reorders the locks of
  the conversation-delete cancel trigger (parents before children).
- The executor's subreaper kills every descendant at the end of each call (W4), so only files persist across calls, never processes.

## 3. Goals and non-goals

Goals
- A `task` scope for managed volumes and for warm sandboxes: one pod and one volume per (sandbox or class, user, conversation, task), shared by the sibling runs
  of one engine task and by nothing else.
- A task-scoped warm pod mounts task volumes (read-write) and deployment volumes (read-only), so files survive an idle reap, a cancelled call and a replaced pod.
- A pod lifetime that follows the task (up to 24 h) instead of the 4 h conversation ceiling, and cleanup of pods and volumes when the task ends, on every path
  (idle, cancel, erase, coordinator restart, a replica other than the one that started the pod).
- No new authority: `invoke sandbox:<name>` and `invoke volume:<class>` as before.

Non-goals
- Processes do not persist across calls. Only files persist (W4 stands).
- No parallel calls per pod: one call at a time per task pod. Parallel execution uses non-warm `sandbox_exec` without the task volume, or several sandboxes.
- No task-scoped volumes on conversation pods: a conversation-scoped warm sandbox still refuses `volumes` (V4 stands for it).
- No separate task-volume cap: task volumes count toward the existing per-principal, size and total volume caps.
- Cancelling one call still deletes the whole pod (W11). The follow-up "cancel kills only the exec" is recorded with its trigger (section 14) and not built here.
- Nested foreground children do not get a scope of their own: they inherit the parent run's.
- No pod pool per scope, no FIFO queue of waiting calls, no task-scoped `tool` volumes shared across users.

## 4. Decision table (TW1 to TW26)

| # | Question | Chosen | Conf. |
|---|---|---|---|
| TW1 | What "the task" of a task scope is | The run's scope task: the parent (engine) task when the run's task has a `parent_task_id`, else the run's own task. Sibling runs of one engine task therefore share; a model-started background run (no parent task) gets its own. | high |
| TW2 | Where it is computed | Once at execution start, in `execute` (`task/agent.rs`), and carried as `TurnKind::AgentRun { .., scope_task: Option<Uuid> }` (one indexed lookup of the run's task row). `TurnContext::scope_task()` reads it; it is `None` for every other kind. A resumed execution recomputes it. | high |
| TW3 | Nested children | A foreground child inherits `scope_task` from the parent run's context (`inner_context`); a child of a run that has none has none. A model-started background child resolves at its own execution start by TW1 (its task has no parent task, so it gets its own scope: a nested background run does not share the engine's workspace). | high |
| TW4 | Calls without a scope task (live turns, foreground capability calls, scheduled turns) | Task-scoped sandboxes are hidden from the `sandbox_exec` description and enumeration (`offer_inner`) and tools whose task-scoped volumes cannot be used are not listed (`volume::listed` takes the context's scope task); a call that still names one is refused `available only in background runs` (defence in depth). No fallback to conversation scope: that would share files across tasks. | medium |
| TW5 | Warm declaration | `warm.scope: "conversation" \| "task"`, default `conversation`; existing sandboxes and their fingerprints are unchanged. `scope` joins `warm_json()` only when it is `task`, so the fingerprint (and the approval canonical settings) of a conversation sandbox stays byte-identical; a change of scope or of volume mounts restarts the pod at the next call through the existing fingerprint mismatch. | high |
| TW6 | Volume declaration | `volume_class.scope` gains `task`. A task class has `size_mib`, optional `storage_class`, no `idle_days` (its lifetime is the task) and `retain_seconds` (0..=86400, default 0). `scope` stays immutable while instances exist (the existing 409); `retain_seconds` is mutable. | high |
| TW7 | A task row needs a conversation | A task pod or task volume requires a context with a conversation; the nil conversation is refused `this sandbox needs a conversation` (a task volume used by a plain tool: the existing `the volume '<class>' needs a conversation`). So warm and volume task rows always carry a non-NULL `conversation_id` and the warm columns stay NOT NULL. | high |
| TW8 | Store shape (migration 0123) | Nullable `task_id UUID` on `warm_sandbox`, `warm_sandbox_scope` and `managed_volume`, no foreign key (as `conversation_id`). The live unique indexes become `(.., task_id) NULLS NOT DISTINCT` and keep their names. `warm_sandbox_scope` gets a surrogate `id` primary key plus a unique index on the key. `managed_volume` gains `holder_warm_id UUID NULL`. `NULL` task rows keep today's behaviour exactly. The task-end predicate is `NOT EXISTS (SELECT 1 FROM task t WHERE t.id = row.task_id AND t.status = 'running')`, which also covers a deleted task. | high |
| TW9 | Every key query | Every warm and volume query keyed on a conversation also keys on `task_id IS NOT DISTINCT FROM $task`: claim, peek, the `start_row` conflict target, `drop_stale_scopes`, the volume key lookups; the per-principal counts split task rows from conversation rows (TW20). A conversation pod and a task pod of one sandbox and conversation never claim each other. | high |
| TW10 | Lifetime of a task pod | Bounded by `expires_at` (set at start from `min(warm.max_seconds, KUBECLAW_SANDBOX_WARM_TASK_MAX_SECONDS)`), by the idle timer (as today) and by the end of its task (stop reason `task_ended`). The conversation ceiling does not apply to task rows: `stop_idle_and_expired` adds `task_id IS NULL` to the ceiling clause in BOTH the `CASE` and the `WHERE`. A task sandbox's `warm.max_seconds` is validated against the task ceiling, and when unset defaults to it (the task end is the usual limit). Conversation pods are unchanged (`300..=14400`). | high |
| TW11 | Lifetime of a task volume | Erased when its task ends, after `retain_seconds` from the task's `ended_at`: sweep step to `erasing` with reason `task_ended`, then the existing PVC deletion. It is a scratch workspace: results leave through tool results, attachments and `/work/out` exports (`docs/specs/2026-12-30-v2-run-file-export.md`). | medium |
| TW12 | Volumes on warm pods | Only task-scoped warm pods, mounting task volumes (read-write) and deployment volumes (read-only, unleased as today). Conversation pods keep refusing volumes. A pod mounts its volumes at the declared paths, including `/work`, which replaces the emptyDir (`WorkSource::Pvc`). | low |
| TW13 | How a pod holds a volume | No per-call lease and no heartbeat for a held volume: `managed_volume.holder_warm_id` names the holding `warm_sandbox` row. A held row is `busy` with no owner and no lease, so the lease-lapse sweep, the idle step and the per-call `acquire` (which answers busy) all skip it. The hold is cleared only through `release_holds_of(warm_id)` (TW15). | medium |
| TW14 | First call of a task pod | Before `start_row`, each declared task volume is created and provisioned under the existing per-call lease (`create_instance`, PVC create, `mark_provisioned`) or acquired when it exists, in ascending class order; the `start_row` transaction then converts the caller's live per-call lease into the hold, conditional on `owner_instance = me AND lease_until > now() AND provisioned_at IS NOT NULL AND holder_warm_id IS NULL`. Zero rows converted: the start fails `the volume '<class>' is busy; try again` and the per-call lease is released as today. The starter's per-call volume heartbeat and release stop at conversion; a failed `start_row` keeps the per-call release. | high |
| TW15 | Releasing a hold | A store function `release_holds_of(warm_id)` is called inside EVERY transaction that deletes a `warm_sandbox` row (`delete_row`, the reap path, `drop_row_without_pod` and any other delete). Conditional: `busy` becomes `ready` with `last_used_at = now()`; `erasing` stays `erasing`; `holder_warm_id` becomes NULL in both cases. This is safe because a row is deleted only after its pod is confirmed gone (TW16) or when no pod was ever created; a test pins each delete path. | high |
| TW16 | "Confirmed gone" for a row with holds | The reap's check is: the pod answers 404 AND `pods_with_volume(volume id)` lists nothing for each held volume, on two checks at least 1 s apart within one reap call. Rows without holds keep the single pod check. | high |
| TW17 | Constraint and backstop | `CHECK (holder_warm_id IS NULL OR (owner_instance IS NULL AND lease_until IS NULL AND state IN ('busy','erasing')))`. The volume sweep backstop: a row whose `holder_warm_id` names a `warm_sandbox` row that does not exist is cleared as in TW15 once `pods_with_volume` is 0 on two checks 1 s apart in one pass (this step needs Kubernetes and is gated like the other pod checks). | high |
| TW18 | Erase stops the holder | `mark_erasing`, `mark_class_erasing`, `abandon`, `erase_conversation` and `erase_principal` move the holder warm row (if any) to `stopping` in the same transaction (reason `volume_erased`, or `erased` inside the erase transactions), so the pod is reaped and never claimed again. Order and retry are fixed by the lock-order rules (section 8). | high |
| TW19 | Restart ordering | A new warm row for a key cannot take a hold until the previous holder is reaped. Outside any transaction, the starter that finds a declared volume held by another warm row reads that row: `stopping` means `reap_inline` it (idempotent, any instance) and retry, bounded by the 120 s start wait; a live holder of the SAME key means a concurrent starter won, so loop back to claim; a live holder of another sandbox means fail fast `volume in use by sandbox <name>`. It never creates a pod that would hang on the ReadWriteOnce attach. | high |
| TW20 | Caps | New `KUBECLAW_SANDBOX_WARM_TASK_PER_PRINCIPAL` (default 4, `1..=20`) counted over task rows only; conversation rows keep `KUBECLAW_SANDBOX_WARM_PER_PRINCIPAL`; `KUBECLAW_SANDBOX_WARM_TOTAL` counts both. All count `stopping` rows as today. Task volumes count toward `KUBECLAW_VOLUME_PER_PRINCIPAL` (default 10), the size cap and the total; there is no separate task-volume cap (sizing guidance goes in INSTALL). | medium |
| TW21 | Concurrency | One call at a time per pod (accepted, stated). The busy wait of a task pod is `min(call timeout, 600 s)` with jittered polling (250 ms, plus or minus 25 %); conversation pods keep `min(30 s, call timeout)`. The tool result is unchanged; the wait is counted (section 9). A cancel of one call deletes the pod: waiters start a fresh pod (generation + 1). | low |
| TW22 | A start after the task ended | `start_row` and task volume creation take `SELECT 1 FROM task WHERE id = $t AND status = 'running' FOR SHARE` and return a distinct `TaskEnded` (`the task has ended`; `Gone` stays the conversation or principal) otherwise, which serialises a start against the task ending. | high |
| TW23 | Task-end sweeps | Warm: mark-stopping of task rows and deletion of task scope rows are database-only steps placed with the other database steps, before the early return of `sweep_once`; `reap_stopping` stays after it. Volume: the task-end mark-erasing is database-only, outside the Kubernetes gate, and requires `state = 'ready' AND holder_warm_id IS NULL` after `retain_seconds`. Cleanup is never gated by the feature switches; it needs a working job runner to delete pods, and with none the holds persist and the volume step waits for them. A task-end step skips `starting` rows with a live lease (TW22 makes the window harmless). | high |
| TW24 | In-flight call at task end | The parent-end cascade cancels the child tasks; the task-end step stops the row; the conditional release at the end of the call affects 0 rows and the output is discarded (the call returns `the sandbox connection failed`). | medium |
| TW25 | Processes and a cancelled call | Processes do not persist across calls. A cancelled or failed call deletes the pod (W11); with a volume at `/work` the files survive, and the next call's result carries the volume-aware restart note (section 11). | medium |
| TW26 | Authorization and approvals | Unchanged: `invoke sandbox:<name>` and `invoke volume:<class>` per declared class; the sandbox in a background run still needs an approval-reachable run (the stored `approval_reachable` flag of the run). Model-started background runs get task scope through TW1. | high |

## 5. Schema: migration `0123_task_workspaces.sql`

```sql
-- docs/specs/2026-12-23-v2-task-workspaces.md TW5, TW6, TW8, TW13, TW17: task-scoped warm sandboxes and managed volumes.
-- `task_id` is deliberately NOT a foreign key (as `conversation_id`): the task-end sweeps end rows whose task is not running or no longer exists.

-- (1) Warm sandboxes: the task joins the key.
ALTER TABLE warm_sandbox ADD COLUMN task_id UUID NULL;
DROP INDEX warm_sandbox_live_idx;
CREATE UNIQUE INDEX warm_sandbox_live_idx
    ON warm_sandbox (sandbox, principal, conversation_id, task_id) NULLS NOT DISTINCT WHERE state <> 'stopping';
CREATE INDEX warm_sandbox_task_idx ON warm_sandbox (task_id) WHERE task_id IS NOT NULL;

-- (2) The generation counter: a nullable column cannot be part of a primary key, so the key moves to a unique index and the table gets a surrogate key.
ALTER TABLE warm_sandbox_scope ADD COLUMN task_id UUID NULL;
ALTER TABLE warm_sandbox_scope DROP CONSTRAINT warm_sandbox_scope_pkey;
ALTER TABLE warm_sandbox_scope ADD COLUMN id UUID NOT NULL DEFAULT gen_random_uuid();
ALTER TABLE warm_sandbox_scope ADD CONSTRAINT warm_sandbox_scope_pkey PRIMARY KEY (id);
CREATE UNIQUE INDEX warm_sandbox_scope_key_idx
    ON warm_sandbox_scope (sandbox, principal, conversation_id, task_id) NULLS NOT DISTINCT;
CREATE INDEX warm_sandbox_scope_task_idx ON warm_sandbox_scope (task_id) WHERE task_id IS NOT NULL;

-- (3) Volume classes: scope `task`, a retention window after the task ends, and no idle_days for a task class.
ALTER TABLE volume_class ADD COLUMN retain_seconds INTEGER NOT NULL DEFAULT 0 CHECK (retain_seconds BETWEEN 0 AND 86400);
ALTER TABLE volume_class DROP CONSTRAINT volume_class_scope_check;
ALTER TABLE volume_class ADD CONSTRAINT volume_class_scope_check CHECK (scope IN ('deployment', 'principal', 'conversation', 'task'));
ALTER TABLE volume_class DROP CONSTRAINT volume_class_scope_shape;
ALTER TABLE volume_class ADD CONSTRAINT volume_class_scope_shape CHECK (
    CASE WHEN scope = 'deployment'
         THEN claim IS NOT NULL AND size_mib IS NULL AND storage_class IS NULL AND idle_days IS NULL
         WHEN scope = 'task'
         THEN claim IS NULL AND size_mib IS NOT NULL AND idle_days IS NULL
         ELSE claim IS NULL AND size_mib IS NOT NULL AND idle_days IS NOT NULL
    END);
ALTER TABLE volume_class ADD CONSTRAINT volume_class_retain_shape CHECK (scope = 'task' OR retain_seconds = 0);

-- (4) Managed volumes: the task joins the key, and a warm pod can hold the volume for its life.
ALTER TABLE managed_volume ADD COLUMN task_id UUID NULL;
ALTER TABLE managed_volume ADD COLUMN holder_warm_id UUID NULL;
ALTER TABLE managed_volume DROP CONSTRAINT managed_volume_scope_check;
ALTER TABLE managed_volume ADD CONSTRAINT managed_volume_scope_check CHECK (scope IN ('principal', 'conversation', 'task'));
ALTER TABLE managed_volume DROP CONSTRAINT managed_volume_scope_key;
ALTER TABLE managed_volume ADD CONSTRAINT managed_volume_scope_key CHECK (
    CASE scope
         WHEN 'principal'    THEN conversation_id IS NULL     AND task_id IS NULL
         WHEN 'conversation' THEN conversation_id IS NOT NULL AND task_id IS NULL
         ELSE                     conversation_id IS NOT NULL AND task_id IS NOT NULL
    END);
ALTER TABLE managed_volume ADD CONSTRAINT managed_volume_holder_shape CHECK (
    holder_warm_id IS NULL
    OR (owner_instance IS NULL AND lease_until IS NULL AND state IN ('busy', 'erasing')));
DROP INDEX managed_volume_live_idx;
CREATE UNIQUE INDEX managed_volume_live_idx
    ON managed_volume (class, principal, conversation_id, task_id) NULLS NOT DISTINCT WHERE state <> 'erasing';
CREATE INDEX managed_volume_task_idx ON managed_volume (task_id) WHERE task_id IS NOT NULL;
CREATE INDEX managed_volume_holder_idx ON managed_volume (holder_warm_id) WHERE holder_warm_id IS NOT NULL;
```

- Existing rows get `task_id` NULL, `holder_warm_id` NULL and `retain_seconds` 0; the new shape CHECK accepts every existing row (a conversation row has a non-NULL
  conversation id; the old check already forced it). The unique indexes keep their names, so the `LIVE_INDEX` constants in `warm_sandbox.rs` and `volume.rs`
  that map a 23505 to `StartError::Exists` and the volume equivalent keep working. The surrogate `id` default uses `gen_random_uuid()` (PostgreSQL 13 and later;
  the floor is 15).
- `warm_sandbox_scope` is bounded as before: conversation scope rows by the 30-day stale drop, task scope rows by the task-end step (TW23).
- A store test (the `migrations_*` pattern) asserts the old constraint names exist before the migration, the new CHECKs accept and refuse the right rows (a
  task row without a conversation or without a task id; a `ready` row with a holder; a conversation row with a task id; a non-zero `retain_seconds` on a
  non-task class; a task class with `idle_days`), and that two live rows of one key with `task_id` NULL are still refused (`NULLS NOT DISTINCT`).

## 6. Flows

### 6.1 Scope-task resolution at execution start (TW1 to TW4)

1. `execute` (`task/agent.rs`) reads the run's task row once: `SELECT COALESCE(parent_task_id, id) FROM task WHERE id = $run_task`. The result is the scope task.
   A lookup failure fails closed: the run's context carries no scope task, so its task-scoped resources are refused.
2. `background_context` gets the value and builds `TurnKind::AgentRun { run, user_present, depth, nest, scope_task }`. `inner_context` copies it from the parent
   context into a foreground child. Every other construction site (`speak.rs`, `delegation.rs`, the test fixtures) sets `None`.
3. `TurnContext::scope_task()` is the only reader. A model-started background run has no parent task, so its scope task is its own task id (TW1).

### 6.2 Listing, hiding and refusal (TW4, TW7)

- `offer_inner` (`turn/sandbox.rs`) skips a sandbox whose manifest has `warm.scope = task` when `ctx.scope_task()` is `None` (with `KUBECLAW_SANDBOX_WARM` off,
  the warm block behaves per-call as today and the scope is moot: the sandbox is listed as a per-call one and is not task-scoped). It also skips a sandbox that
  mounts a task-scoped class under the same condition. `volume::listed` takes the scope task into its `usable` rule for plain tools.
- `dispatch_sandbox`, `turn/volume.rs::check_call` and the warm dispatch repeat the check: a call that names a task-scoped sandbox or class without a scope
  task is refused `available only in background runs` (typed `ToolUnavailable`). A call with a scope task but a nil conversation is refused
  `this sandbox needs a conversation` (sandboxes) or `the volume '<class>' needs a conversation` (plain tools; the existing text now also covers task classes).

### 6.3 Warm task-pod start (TW12, TW14, TW19, TW22)

`dispatch` claims by `(sandbox, principal, conversation, task)` (TW9). No live row means a start:

1. Readiness and the caps are checked as in W7 (network readiness before any row).
2. Volumes, outside any transaction, in ascending class-name order, for each declared task class:
   a. the key row `(class, principal, conversation, task)` is looked up. None: `create_instance` (busy, unprovisioned, per-call lease), then the PVC create and
      `mark_provisioned`. It takes the task row `FOR SHARE` and returns `CreateError::TaskEnded` when the task is not running (TW22). A volume held by another warm row: the restart
      wait of step 3. A `ready` row: `acquire` (per-call lease). `busy` with a per-call owner: the existing 250 ms poll up to the start deadline, then
      `the volume '<class>' is busy; try again`.
   b. Deployment classes need nothing (read-only, unleased).
   The per-call heartbeat of V7 runs for the volumes taken so far.
3. Restart wait (outside any transaction, bounded by the 120 s start wait): when the volume's `holder_warm_id` names a row that is `stopping`, call
   `reap_inline` on it (idempotent, any instance; it deletes the pod, applies TW16 and, deleting the row, releases the hold in the same transaction) and retry the
   acquire. A live holder of the SAME key (same sandbox, principal, conversation and task): a concurrent starter won, loop back to claim. A live holder of another
   sandbox: fail `volume in use by sandbox <name>`, release what was taken.
4. `start_row` (one transaction): user `FOR SHARE`, conversation `FOR SHARE`, task `FOR SHARE` and running (else `TaskEnded`, `the task has ended`), the cap advisory
   lock, the scope upsert (generation + 1, conflict target the four-column unique index), the `starting` insert (`expires_at` from TW10), then the volume rows
   `FOR UPDATE` in ascending id order and, for each task volume, the conversion of the caller's per-call lease into the hold:
   `UPDATE managed_volume SET holder_warm_id = $warm, owner_instance = NULL, lease_until = NULL WHERE id = $v AND owner_instance = $me AND lease_until > now() AND
   provisioned_at IS NOT NULL AND state = 'busy' AND holder_warm_id IS NULL`. Zero rows affected rolls the transaction back and the start fails
   `the volume '<class>' is busy; try again`; the per-call leases are released as today. A deadlock (40P01) or a serialization failure is mapped to the same retryable
   busy refusal, never to an internal error (section 8).
5. After commit the per-call volume heartbeats stop (the hold has no lease), the warm heartbeat starts, and the pod is created with the volumes mounted:
   `WarmPodSpec` gains `mounts` (claim, path, read-only, volume id); `/work` as a mount replaces the emptyDir; the pod template carries
   `kubeclaw.io/volumes=true` and `kubeclaw.io/volume-id-<n>` labels like a Job; `fsGroup` and `fsGroupChangePolicy: OnRootMismatch` follow V16.
6. Wait for Running (120 s), `mark_busy`, dispatch. Failure after step 4: a definitive 4xx refusal drops the row without a pod (`drop_row_without_pod`, which
   releases the hold in its delete transaction); anything else goes through `stop_and_delete`, so the hold is released by the reap after the pod is confirmed gone.
   A coordinator that dies between the conversion and the pod leaves a `starting` row whose lease lapses into `stopping` (reason `lease`), which any replica reaps.

### 6.4 Claim, busy wait and reap (TW15, TW16, TW21)

- Claim: as W5 with the four-column key; a fingerprint mismatch stops the row (`changed`) and starts a new one through 6.3. The new pod's start waits for the old
  holder (step 3), so the replacement is never created while the old pod still has the volume attached.
- Busy wait: a busy task row is polled by non-locking reads every 250 ms (plus or minus 25 %, jittered) for at most `min(call timeout, 600 s)`, cancellation-aware,
  then refused `the sandbox is busy; try again`. Conversation rows keep 30 s and a fixed 250 ms poll.
- Reap (`reap_within`, used by `reap`, `reap_inline` and the sweep): delete the pod; then for a row with holds (read `SELECT id FROM managed_volume WHERE
  holder_warm_id = $row`) require TW16; then one transaction deletes the warm row and calls `release_holds_of`. A not-yet-gone pod or an unavailable listing
  leaves the row `stopping` for the next sweep. Every stop reason (idle, expired, changed, failed, `task_ended`, `volume_erased`, `erased`, lease lapse, sweep
  failure) ends in this reap, so no heartbeat is needed for a hold and any replica can finish it.

### 6.5 Task-end sweeps (TW10, TW11, TW23)

Warm sweep (`sweep_once`, every 30 s, leader):
1. With lapse, disabled, idle/expired, principal and orphaned, and before the early return on `!warm_available()`:
   - `stop_task_ended`: `UPDATE warm_sandbox w SET state = 'stopping', stop_reason = 'task_ended', owner_instance = NULL, lease_until = NULL WHERE w.task_id IS NOT NULL
     AND w.state <> 'stopping' AND NOT (w.state = 'starting' AND w.lease_until > now()) AND NOT EXISTS (SELECT 1 FROM task t WHERE t.id = w.task_id AND t.status = 'running')`.
   - `drop_task_scopes`: delete the `warm_sandbox_scope` rows of task keys whose task is not running (no 30-day accumulation).
2. After the early return, as today: `reap_stopping`, the pod comparison, the network check, orphan pods.

Volume sweep (every 60 s, leader):
1. Database-only, outside the Kubernetes gate, after the lapse step and beside the idle step: rows with `task_id` set, `state = 'ready'`, `holder_warm_id IS NULL` and
   no task that is either running or ended less than the class's `retain_seconds` ago go to `erasing` with `stop_reason = 'task_ended'`. A `busy` row (a per-call
   lease in flight, or a hold) waits for its release and is caught by a later sweep. This runs whatever `KUBECLAW_VOLUMES` says.
2. The existing erasing step deletes the PVC and drops the row once it is gone.
3. The hold backstop of TW17 (gated by Kubernetes).

Erasure of a task volume therefore follows the pod deletion: up to about two minutes after the task ends (one warm sweep to stop and reap the pod, then one volume
sweep). Documented.

### 6.6 Erase paths with the holder stop (TW18)

- `mark_erasing(id, reason)`, `mark_class_erasing(class, reason)` and `abandon(id, owner)` each run in ONE transaction: a plain `SELECT holder_warm_id` of the
  row(s); `UPDATE warm_sandbox SET state = 'stopping', stop_reason = 'volume_erased', owner_instance = NULL, lease_until = NULL WHERE id = ANY($holders) AND state <> 'stopping'`
  FIRST; then the volume `UPDATE ... RETURNING holder_warm_id`. If a returned holder differs from the ones that were stopped (a start converted a lease in the
  window), the transaction rolls back and retries from the select, at most three times, then fails retryably: the store returns `HolderRace` and both instance-erase
  routes answer it as the existing admin code `start_busy` (`503`, `Retry-After: 2`), whose meaning is widened accordingly (no new error code). `abandon` is conditional on the per-call owner, which
  the holder CHECK makes mutually exclusive with a holder; it shares the code path.
- `erase_conversation` and `erase_principal` run inside the erase transactions after the warm erase (which already stops every task row of the conversation or
  principal, because task rows carry both), and defensively stop the holder of every volume they mark before the volume `UPDATE`.
- A stopped holder is reaped by the next claim, the next sweep or the erase's after-commit pod deletion; the volume stays `erasing` and its PVC deletion waits for
  the pod through the pvc-protection finalizer, as V10 does.

## 7. Validation and admin surface

- Sandbox `PUT` (`admin/sandbox_routes.rs`): `warm.scope` must be `conversation` or `task`; `warm.max_seconds` is validated against
  `KUBECLAW_SANDBOX_WARM_MAX_SECONDS` for conversation scope and `KUBECLAW_SANDBOX_WARM_TASK_MAX_SECONDS` for task scope (`300..=ceiling`); an unset task
  `max_seconds` defaults to the task ceiling and an unset `idle_seconds` to 900 capped at `max_seconds`. `warm` with `credentials` stays refused.
- `volumes` with `warm` is accepted only when `warm.scope = task` (the old line "volumes cannot be combined with warm in this release" becomes "volumes can be
  combined with warm only when warm.scope is task"). With the classes loaded, a task-scoped warm sandbox may declare only `task` and `deployment` classes
  (`principal` and `conversation` classes are refused: a pod must not hold a user-wide volume hostage); deployment classes stay read-only; `/work` may be a task
  volume. A non-warm sandbox or a plain tool may declare a task class (per-call lease, TW14's per-call path; RWO serialisation as today).
- Class `PUT` (`admin/volume_routes.rs`, `validate_class`): `scope: "task"` takes `size_mib` and optional `storage_class` and `retain_seconds` (0..=86400, default 0);
  `idle_days` and `claim` are refused for it; `retain_seconds` on another scope is refused; changing `scope` while instances exist stays a `409`.
- `GET /admin/volumes/:name/instances` rows gain `task_id` and `holder_warm_id`. There is no admin listing of warm rows today and none is added (the metrics of
  section 9 and the instances route are the operator's view).
- `SandboxEntry::fingerprint` and the approval canonical settings gain the scope and mounts only for task sandboxes (TW5).

## 8. Global lock-order rules

These hold in every transaction that touches more than one of the tables involved.

1. A `warm_sandbox` row is locked or updated BEFORE any `managed_volume` row, everywhere. No statement touches both tables at once (no single CTE), so the order is
   visible in code review.
2. `start_row` order: user `FOR SHARE`, conversation `FOR SHARE`, task `FOR SHARE` (running), the cap advisory lock, the scope upsert and warm insert, then
   volume rows `FOR UPDATE` in ascending id order.
3. The transactions that delete a warm row call `release_holds_of` AFTER the warm `DELETE` and in the same transaction (rule 1).
4. The erase-side volume operations (`mark_erasing`, `mark_class_erasing`, `abandon`) do the plain `SELECT holder_warm_id`, the warm `UPDATE` first, then lock and
   update the volume row and re-check `holder_warm_id`; a mismatch rolls back and retries rather than taking a warm lock after a volume lock.
5. The erase transactions keep their order (warm erase, then volume erase).
6. Volumes outside `start_row` are created and acquired one at a time in ascending class order, each in its own short transaction; no transaction holds two
   volume rows except `start_row` and `mark_class_erasing`, which take them in ascending id.
7. No path that ends or cancels a task takes a user or conversation lock stronger than `SHARE` after it has locked the task row (the migration 0122 order,
   parents before children). The implementation audits `complete`, `cancel`, the timeout sweep, the parent-ended trigger and the conversation-delete trigger
   against this rule; a deadlock test runs `start_row` against each of them.
8. A deadlock (40P01) or serialization failure inside `start_row` is a retryable `the sandbox is busy; try again`, not an internal error.

## 9. Configuration, metrics, activity and audit

Configuration (parsed in `config.rs` with `parse_bounded_seconds`, carried in `SandboxWarm` of `turn/control.rs`, listed in the environment-reference array and in
INSTALL):

| Variable | Default | Range | Meaning |
|---|---|---|---|
| `KUBECLAW_SANDBOX_WARM_TASK_MAX_SECONDS` | 86400 | `300..=86400` | the ceiling of a task pod's lifetime and of `warm.max_seconds` for `scope: task`; also caps the pod's `activeDeadlineSeconds` |
| `KUBECLAW_SANDBOX_WARM_TASK_PER_PRINCIPAL` | 4 | `1..=20` | task warm rows per user, stopping ones included; conversation rows are counted by `KUBECLAW_SANDBOX_WARM_PER_PRINCIPAL` |

ASCII digits only; anything else aborts startup. `KUBECLAW_SANDBOX_WARM_MAX_SECONDS` (default 3600, `300..=14400`), `KUBECLAW_SANDBOX_WARM_TOTAL` (counts both kinds),
`KUBECLAW_SANDBOX_WARM`, `KUBECLAW_VOLUMES` and the volume caps keep their meaning and defaults. The class field `retain_seconds` is registry data, not an
environment variable. The validation rules for `warm.scope`, `volumes` with warm and `retain_seconds` are in section 7.

Metrics:
- `kubeclaw_sandbox_warm_stops_total{sandbox,reason}` gains the reasons `task_ended` and `volume_erased` (the `STOP_REASONS` list in `turn/sandbox.rs`).
- `kubeclaw_volume_deleted_total{class,reason}` gains `task_ended` (`DELETE_REASONS` in `turn/volume_metrics.rs`; anything else counts as `other`).
- New `kubeclaw_sandbox_warm_waits_total{scope}` (a call waited for a busy pod; `scope` is `conversation` or `task`) and
  `kubeclaw_sandbox_warm_wait_seconds_total{scope}` (the seconds waited), both rendered by `turn/sandbox.rs::render`.
- `kubeclaw_sandbox_exec_total` is unchanged (outcome `busy` still counts a wait that timed out).

Activity and audit:
- A tool result that is a TW4/TW7/TW22 refusal shows in the run's activity entry as an ordinary refused call with the refusal text.
- No `authz_audit` row is written on a task-end erase, of a volume or of a warm pod. `authz_audit` records authorization decisions (principal, verb, resource,
  verdict, reason, via); a sweep that erases scratch storage of an ended task makes none, and the existing volume sweep records its idle erasures the same way.
  The record is: `stop_reason = 'task_ended'` on the row; the metric `kubeclaw_volume_deleted_total{class,reason="task_ended"}` when the PVC is gone; one
  `tracing` line at info level per row moved to `erasing` (volume id, class, `task_ended`); and the `task_ended` count of the sweep report (rows moved in that
  pass). A warm task-end stop is a metric (`kubeclaw_sandbox_warm_stops_total{reason="task_ended"}`). A test asserts that the `authz_audit` row count is unchanged by
  a task-end sweep.
- Audit rows double in one case: when a task-scoped sandbox or a task-scoped volume class exists, the admission of a model-started background run lists the tools
  twice (once under the parent's visible tools, once under the run's own scope task), so the authorization rows of that listing appear twice. The doubling is limited
  to such installs and to model-started background runs; the run's execution context, and so its own audit rows, are unchanged. (A capability child lists once, under
  the parent task.)

## 10. Model-visible texts

Exact strings (each is the whole `isError` text, typed `ToolUnavailable` unless noted):

| Where | Text |
|---|---|
| a task-scoped sandbox or class named outside a background run | `available only in background runs` |
| a task sandbox in a context with no conversation | `this sandbox needs a conversation` |
| a start or a task volume creation after the task ended (`StartError::TaskEnded`; the volume twin is `CreateError::TaskEnded`) | `the task has ended` |
| the volume is held by another sandbox's pod | `volume in use by sandbox <name>` (`<name>` is the holder's registered sandbox name) |
| a volume busy at start or conversion | `the volume '<class>' is busy; try again` (existing) |
| a busy task pod after the wait | `the sandbox is busy; try again` (existing) |

Descriptions and notes:
- A warm task sandbox without a `/work` volume says: `Files in /work persist between calls in this task (up to <idle> idle, <lifetime> total); processes do not.`
- With a task volume at `/work` it says: `Processes do not persist between calls; files in /work persist for this task.` (the `volume::sentences` arm for the `task`
  scope reads ` Files in <path> persist for this task.`; the warm sentence above is not added in that case).
- The restart note of W10 becomes volume-aware. A replacement pod (generation above 1) with a volume at `/work` prefixes the result with
  `(a new sandbox was started; earlier processes are gone; files in /work are kept)`. Without a volume at `/work` the text is the existing
  `(a new sandbox was started; earlier files in /work are gone)`.

## 11. Amendments to the earlier specs (the plan applies them)

Warm sandboxes (`docs/specs/2026-11-26-v2-warm-sandboxes.md`):
- W2 (scope): add "A sandbox with `warm.scope: task` has one pod per `(sandbox, principal, conversation_id, task_id)`, shared by the background runs of one task and
  by no live turn; see the task-workspaces spec." The conversation scope text is unchanged.
- W10 (what the model sees): the restart note is volume-aware (section 10); the state sentence of a task sandbox says "in this task".
- W14 (managed volumes compatibility): the seam is used: a task-scoped warm pod mounts managed volumes and is their holder through `managed_volume.holder_warm_id`; the
  `WorkSource` input gains a PVC variant and the pod builder takes mounts. Conversation pods still use an emptyDir.
- Also note in W1 that the manifest `warm` block gains `scope` and that `KUBECLAW_SANDBOX_WARM_TASK_MAX_SECONDS` and `_TASK_PER_PRINCIPAL` exist, and in W6 that the
  sweep has the task-end steps and the new stop reasons.

Managed volumes (`docs/specs/2026-11-26-v2-managed-volumes.md`):
- V1 (scopes): `task` is a fourth scope: one PVC per `(class, principal, conversation, task)`, created on first use inside a background run, erased when the task
  ends after `retain_seconds`. The `tool` scope stays rejected.
- V2 (who a volume belongs to): a task volume belongs to the run's scope task; a task class used by a call with no scope task or no conversation is refused
  (`available only in background runs`, `the volume '<class>' needs a conversation`).
- V4 (declaring use): "`volumes` with `warm` is refused so far" becomes: allowed for a sandbox whose `warm.scope` is `task`, mounting only task and deployment
  classes; a conversation-scoped warm sandbox still refuses `volumes`. The background-tool refusal and the `parallel_safe` refusal are unchanged.
- V7 (lease): add that a warm task pod holds its volumes through `holder_warm_id` instead of a per-call lease, and that the per-call lease is converted into the
  hold in `start_row`; V10 (erasure) and V11 (sweep) gain the holder stop and the task-end step.
- V3 (classes): `retain_seconds`, the `task` shape without `idle_days`.

Other specs: the capability-background-runs spec gets one cross-reference sentence where it says sibling runs share nothing but the parent task's conversation.

## 12. Docs to change

- `docs/INSTALL.md`: the two variables (variable table and "Warm sandboxes (migration 0083)"), the `task` scope of volume classes and `retain_seconds` ("Managed
  volumes (migration 0084)"), sizing guidance (a user running three engine tasks needs `KUBECLAW_SANDBOX_WARM_TASK_PER_PRINCIPAL` of at least 3 and volume
  caps for three task volumes; there is no separate task-volume cap), the erasure delay after task end, the metrics, and "Upgrading to task-scoped workspaces
  (migration 0123)" (a full stop).
- `docs/tool-author-guide.md`: section 14 "Warm sandboxes (`warm`) and `approval: first_use`" gains `warm.scope` and the task ceiling; "Managed volumes
  (`volumes`)" gains the `task` scope, volumes on task pods, `/work` as a task volume, and the refusal texts.
- `docs/capability-author-guide.md`, "Porting an agent framework": a checklist item recommending, for an engine that runs shell commands, a task-scoped warm
  sandbox with a task volume at `/work` (the operator registers both; processes do not persist, files do; one call at a time per pod; engines needing parallel
  execution use a non-warm sandbox without the task volume; the first call of a run in a task whose pod was reaped carries the restart note).
- `docs/PROJECT-STATE.md`: find the highest risk number first (`grep -n '^5[0-9][0-9]\. ' docs/PROJECT-STATE.md`; it is 530 at the time of writing, so the first new
  risk is 531; re-check before writing, since another change may take numbers first) and number the risks of section 14 from the next free one. Status table
  row and "Current numbers": migration 0123, the two variables, the new highest risk.
- `CHANGELOG.md` `[Unreleased]`: Added (the `task` scope, `warm.scope`, volumes on task pods, `retain_seconds`, the new metrics and stop reasons), Operator change
  (two variables, migration 0123, a full-stop release).
- `docs/ADMIN-API.md`: `warm.scope`, the class fields `scope: task` and `retain_seconds`, the instances route fields; `docs/openapi.json` regenerated if the admin
  schema changes.
- Docs pins: the existing `e2e/tests/docs_warm_sandboxes.rs` and `docs_managed_volumes.rs` gain the new strings; `docs_env_reference.rs` and `docs_derived.rs` are
  run and updated; `docs/DOC-TESTS.md` is updated if a pin file is added.

## 13. Test plan

### 13.1 Store (unit and integration, real Postgres: `crates/store/tests/warm_sandbox.rs`, `volume.rs`, a new `task_workspaces.rs`)

- Migration 0123: constraint names before, the new CHECKs accept and refuse the right rows, `NULLS NOT DISTINCT` on all three keys, the surrogate key, existing rows
  unchanged, the 23505 mapping to `StartError::Exists` with the kept index names.
- Keys: a conversation row and a task row of one sandbox and conversation coexist and never claim each other; two task rows of different tasks coexist; the same
  for volumes of the three scopes; `drop_stale_scopes` keeps a task scope that has a row and ignores task scopes it does not own; scope rows of a task are deleted
  by the task-end step.
- `start_row`: `TaskEnded` for a missing or non-running task (`the task has ended`) and for a missing conversation (distinct variants); the split per-principal cap (task
  versus conversation rows); the total cap over both; the conversion of a per-call lease into a hold (success; stale lease; unprovisioned; already held; two volumes
  with one failing rolls both back); a deadlock mapped to the retryable busy refusal.
- `release_holds_of`: called by `delete_row`, the reap path and `drop_row_without_pod` (one test per delete path, a hold of a `busy` row returns it `ready`, an
  `erasing` row stays `erasing`, the hold is NULL in both).
- Sweep queries: `stop_task_ended` (a task that ended, was cancelled, was deleted; a running task untouched; a `starting` row with a live lease skipped, with a
  lapsed lease stopped); `stop_idle_and_expired` with `task_id IS NULL` in the ceiling clause (a 5 h task row survives, a 5 h conversation row is expired; both
  the `CASE` and the `WHERE` are covered); the volume task-end step (`retain_seconds` 0 and non-zero measured from `ended_at`, a held row skipped, a `busy` per-call
  row skipped, a deleted task erased); the holder backstop.
- Erase: `mark_erasing`, `mark_class_erasing`, `abandon`, `erase_conversation`, `erase_principal` stop the holder; a concurrent `mark_class_erasing` against
  `reap`/`delete_row` of the holder (lock order, no deadlock, no leaked hold); the rollback-and-retry when a conversion lands in the window.
- Class `PUT`: the task shape, `idle_days` refused, `retain_seconds` rules, scope immutability.

### 13.2 Coordinator integration (fake job runner: `warm_sandbox_turn.rs`, `managed_volumes_turn.rs`, a new `task_workspaces_turn.rs`)

Every concern scenario:
- Scope resolution: a capability child resolves to the parent task; a model-started background run to its own task; a foreground child inherits; a child of a run
  without a scope has none; a live turn has none.
- Hiding and refusal: a task sandbox and a tool with a task volume are absent from a live turn's listing and from `sandbox_exec`'s enumeration; a forced call is
  refused `available only in background runs`; a nil conversation is refused `this sandbox needs a conversation`.
- Sibling runs of one task share a pod and a task volume (a file written by one is read by the other); a second task of the same user is isolated (own pod, own
  volume, same sandbox and conversation); a conversation pod and a task pod do not interfere.
- Leak paths: a hold is released by each delete path (normal idle reap, start failure with a definitive refusal, start failure with an unknown outcome, lease
  lapse, task end, fingerprint change, sweep failure); a hold never outlives its pod (the reap waits while `pods_with_volume` is non-zero and does not wait when no
  volume is held; two checks 1 s apart); the backstop clears a hold whose warm row is missing.
- Erase during hold: a class erase, a single-volume erase, a conversation erase and a principal erase while the pod holds the volume stop the pod, the volume ends
  `erasing`, the PVC deletion waits for the pod, no new call claims the stopped row.
- Restart ordering: an idle-reaped pod followed by a call starts a new pod that waits for the old hold (`reap_inline`), keeps the files, carries the volume-aware
  note; a live holder of the same key loops back to claim; a live holder of another sandbox fails `volume in use by sandbox <name>`; the start does not create a pod
  while the hold is unreleased.
- The 5 h ceiling: with a fake clock or a backdated `created_at`, a task pod older than the conversation ceiling survives the sweep while its task runs and its
  `expires_at` is honoured; a conversation pod of the same age is expired.
- Key isolation: two users, two conversations, two tasks, two sandboxes mounting the same class: each gets its own row and volume.
- Three concurrent tasks of one user at default caps (`KUBECLAW_SANDBOX_WARM_TASK_PER_PRINCIPAL` 4, `KUBECLAW_VOLUME_PER_PRINCIPAL` 10): all three get a pod and a
  task volume even when the user already has two conversation volumes and two conversation pods.
- Start after task end: a call racing the task's completion and a call after it get `the task has ended`; no row and no PVC is left.
- Task end: the pod is stopped and reaped, the hold released, the volume erased after `retain_seconds`, the in-flight call's output discarded; the sweeps run with
  `KUBECLAW_SANDBOX_WARM` and `KUBECLAW_VOLUMES` off and with the runner unavailable (holds persist, nothing is erased early).
- Busy wait: sibling calls wait up to the call timeout (capped at 600 s), jittered, counted in the metrics; a cancel of one call deletes the pod and the waiter
  starts a fresh one (generation + 1) on the same volume.
- Deadlock test: `start_row` runs concurrently against task completion, cancellation, the timeout sweep, the parent-ended trigger, the conversation-delete trigger,
  `mark_class_erasing` and the reap, in a loop; no 40P01 surfaces and every outcome is a refusal or a success.
- Admin: the validation matrix of section 7 (scope values, ceilings, volumes with warm for each scope and class kind, `retain_seconds`).

### 13.3 Cluster e2e (`e2e/tests/task_workspaces.rs`, the warm-sandboxes and managed-volumes components in the overlay)

- An engine task (the echo capability) starts two background runs under one task; both run commands in a task-scoped warm sandbox whose `/work` is a task volume: the
  first writes a file, the second reads it; exactly one warm pod and one PVC exist for the task.
- A second task of the same user in the same conversation runs the same sandbox: it does not see the file and has its own pod and PVC.
- Idle reap: after the idle timeout the pod is gone, the PVC remains; the next call starts a new pod, reads the file and its result carries the volume-aware note.
- Cleanup at task end: completing the first task deletes its pod and (with `retain_seconds` 0) its PVC within the two sweep intervals; the second task's resources
  are untouched until it ends.
- The cluster run has not been done at the time of writing; the integration level above is the evidence until it is.

## 14. Rollout, residual risks and implementation order

Rollout
- Migration 0123 changes constraints and rebuilds indexes, and an older replica does not know the `task` scope, `warm.scope` or the hold: it is a full stop in active
  (HA) mode. Stop every replica, migrate, start; INSTALL "Upgrading to task-scoped workspaces (migration 0123)" says so. Roll every replica before an operator
  registers a `task` class or a `warm.scope: task` sandbox.
- E2E gate map (`e2e/gate/affected.map`): add `crates/store/migrations/0123* @full`; append the token `task_workspaces` to the lines of
  `crates/store/src/warm_sandbox.rs`, `crates/store/src/volume.rs`, `crates/coordinator/src/turn/warm.rs`, `crates/coordinator/src/turn/volume*.rs`,
  `crates/coordinator/src/turn/sandbox.rs`, `crates/coordinator/src/task/warm_sweep.rs`, `crates/coordinator/src/task/volume_sweep.rs`,
  `crates/coordinator/src/task/agent.rs` and `crates/coordinator/src/admin/sandbox_routes.rs` and `volume_routes.rs`.
- HA: every sweep step is conditional on the row's state and idempotent; the holds are rows, so any replica's sweep or `reap_inline` finishes a release; the
  warm sweep and the volume sweep are leader duties (each begins with the singleton gate), so a replica that is not the leader runs neither; a leader change hands
  both to the next leader and every step is conditional on the row's state.

Residual risks (numbered after finding the highest, see section 12)
- One call at a time per task pod: a long call blocks its sibling runs up to 600 s, then they are refused busy. Engines that need parallel execution use a non-warm
  sandbox without the task volume or several sandboxes; a pool or a concurrent-exec option is deferred.
- Cancelling one call deletes the pod and ends every other call waiting on it; the next call starts a fresh pod, so a long-running sibling call is lost with a
  sibling's cancel. Follow-up "cancel kills only the exec", to be built if engines report lost work after a sibling's cancel.
- Processes never persist across calls; an engine that expects a background daemon in the sandbox does not work.
- A task volume and a task pod are erased up to about two minutes after the task ends (pod stop, reap, then the volume sweep), plus `retain_seconds`; until then they
  count against the caps.
- A hold depends on the job runner being able to delete the pod and list pods: with no runner (or Kubernetes unreachable) holds and task volumes persist and keep
  counting, and nothing is erased early. The backstop and the reap run once the pods are confirmed gone.
- A reap that cannot confirm `pods_with_volume` (a listing error) leaves the row `stopping` indefinitely and the volume held; the failure is logged each sweep and the
  rows are visible in the caps.
- A task pod's volume is the only copy of its files: an operator deleting the class instances, a storage class without `reclaimPolicy: Delete` (the PV outlives the
  PVC), or a task that ends early loses or retains data as for any managed volume (V10 risks apply).
- Task volumes share the per-user volume caps with conversation volumes: a user with many concurrent engine tasks can exhaust `KUBECLAW_VOLUME_PER_PRINCIPAL`; the
  refusal is the existing quota message. There is no separate cap.
- A task pod that has no task volume loses its files at every idle reap and every cancel; only a `/work` volume gives persistence across them.
- A model-started background child of an engine run gets its own scope, not the engine's workspace (TW3).
- `volume in use by sandbox <name>` shows the name of another sandbox of the same user, task and conversation only.
- An older replica does not understand the new scope; release is a full stop (above).

Implementation order (for the plan)
1. Store: migration 0123 and its test; `task_id` in the warm and volume key queries, `StartError` variants, `release_holds_of`, the hold conversion in `start_row`,
   the sweep queries, the erase-side holder stop, class `retain_seconds` and the `task` scope shape; store tests.
2. Context: `scope_task` on `TurnKind::AgentRun`, `execute` resolution, `inner_context` inheritance, `TurnContext::scope_task()`; hiding and refusals.
3. Warm dispatch: the start sequence with volumes, the restart wait, `WarmPodSpec` mounts and the PVC `/work`, the reap with TW16, the busy wait, texts; fake runner
   support for mounts and `pods_with_volume`.
4. Sweeps: the warm and volume task-end steps and their placement, the hold backstop, the metrics and audit row.
5. Admin validation, config and the descriptions; coordinator integration tests including the deadlock test.
6. Cluster e2e, the gate map lines, then docs, pins and the amendments of section 11.
