# KubeClaw v2 — background registry tool Jobs (interface gap G5c)

STATUS: APPROVED — auto-develop round 3 (rounds 1-2 rejected, round 3
approved, 2026-10-07). Base: `feat/background-tasks` @ `44b594b3` (= `v2` @
`48a8f609` + G5b, unmerged at the time of writing; G5c is built on top of
G5b and merges after it). Roadmap:
`docs/plans/2026-10-04-v2-interface-gaps-roadmap.md` (G5c row). Builds on
`docs/specs/2026-10-06-v2-background-tasks.md` (G5b: the `task` table, the
delivery worker, the sweeper, the model tools, task-mode delegation) and
changes none of its contracts; every place this spec touches a G5b mechanism
is named.

Binding authority: `docs/specs/2026-09-12-v2-architecture-design.md` (trust
tiers: a tool Job is T3; authorization = grants intersect channel ceiling; "a
turn error to the channel, never silence"), the capability-composition spec
(delegation tokens, the workload gateway), G3 (content normalisation,
audiences), G5a (`TurnControl`), G5b (above). This spec adds: a registry tool
whose manifest declares `background` always runs as a **detached Kubernetes
Job that outlives the turn**, tracked as a `task` row with `source = 'job'`,
whose result is delivered as **exactly one follow-up turn** through G5b's
machinery. It does not change `authorize()`, the unverified-ceiling rule, the
verification schemes, the channel proto, the tool stdin/log contract, the
foreground path (`JobRunner::run`, `JobCleanupGuard`) or any existing quota
kind.

## 1. Goal and non-goals

The user's aim: *"ensure that the foundational capabilities and interfaces
are designed so that kubeclaw can support a wide range of agentic usage, not
necessarily that rag is built into the product"*, and *"Kubeclaw needs to have
the interfaces designed so that these third party systems can safely be used
by channels and other capabilities, and so that any llm usage required by the
capability can run safely through kubeclaw."* The standing instruction is
"keep developing until all gaps addressed".

**Goal.** A registry tool that takes longer than a turn (a containerised
scanner, a long build, a batch analysis) is usable without holding the
conversation: the model calls it, gets `task <id> started: background tool
<name>` at once, the turn ends normally, and the result arrives later as one
follow-up turn, exactly as for a G5b capability task. The tool author changes
nothing about the container contract (stdin JSON in, one JSON value out on the
log); the operator and the tool author opt in with one manifest field.

**Non-goals** (section 23 lists them again): a per-call "run in the background"
flag chosen by the model; progress, partial results or multiple results (a capability task has a progress note; a Job has no reporting channel, so it has none) (superseded for notes and output spill: `2026-10-30-v2-task-progress-and-output.md`);
re-feeding stdin after a coordinator restart; surviving a coordinator outage
longer than the Job TTL (1 h); compute-time or cost quotas; a Job to
coordinator reporting channel (Job pods stay T3: broker plus DNS egress only);
more than one coordinator replica; changing the foreground path.

## 2. Decisions (binding: the approved decision log)

Row numbers are the decision log's. Rows 13, 14 and 16 are realised by
sections 19, 20 and 6.

| # | Decision | Section |
|---|----------|---------|
| D1 | **Who decides.** The tool MANIFEST declares `background: { deadline_seconds: 1..604800 }`; a background tool ALWAYS runs in the background. No per-call flag, no automatic switch on a large timeout. Rationale: predictable for authors and operators, no model-controlled resource escalation, mirrors G5b where the capability (not the model) decides. | 4, 5 |
| D2 | **Time bounds.** The manifest's required `timeout_seconds` stays required by the schema and is IGNORED for background tools (documented prominently; registration emits a warning naming it). START bound `KUBECLAW_BACKGROUND_JOB_START_SECONDS` (default 300): the Job's pod must be running AND its invocation fed within it (counted from the task row's `created_at`; image pull and scheduling time count); over it the row goes `failed` ("the tool could not be run") and the reaper deletes the Job. The reconciler's not-fed rule uses the SAME value. Kubernetes `activeDeadlineSeconds` = the task's effective deadline, so the pod dies even if the coordinator is down. Effective deadline = `min(manifest background.deadline_seconds, KUBECLAW_BACKGROUND_JOB_MAX_SECONDS)` (default 86400); registration warns when the manifest value exceeds the ceiling. | 4, 8, 16 |
| D3 | **Start sequence (in turn).** All existing pre-Job gates unchanged (`tool_invocation` quota, `authorize tool:<name>`, D0 `credential:<id>`, workspace build) -> global background-Job cap check -> `task_create` quota + `create_task(source='job', capability column = tool name, external_id = "job:<uuid>")` -> spawn a detached supervisor -> the tool result the model sees is `task <id> started: background tool <name>`. The turn never waits. (Section 5 fixes the exact order of the cap check, the quota and the insert, per D5.) | 5 |
| D4 | **Key space.** Every store lookup, the duplicate check and the `ON CONFLICT` target are qualified by `source` (unique index `(source, capability, external_key)`). A capability-reported `external_id` beginning with `job:` (case-insensitive) is rejected as malformed `_meta` (reserved prefix). Job rows use `external_id = "job:<uuid>"`. No ambiguity even when a tool and a capability share a name. | 6 |
| D5 | **Concurrency.** Global cap `KUBECLAW_BACKGROUND_JOBS_MAX` (default 32), counted from the DB (running `source='job'` rows) inside `create_task`, AFTER the `task_create` quota. Lock order is fixed: the per-principal advisory lock first, then (`source='job'` only) ONE global advisory lock; never the reverse. At the cap: new `CreateOutcome::CapacityReached` — no row, the `task_create` token is already consumed (documented; unlike the per-principal limit, which writes a born-cancelled row), tool error `background capacity reached, try later`. Plus the shared 20-running per-principal cap. A model retry is NOT deduplicated (documented). `ResourceQuota` is the operator's (INSTALL). A compute-time quota is out of scope (risk). | 5, 6 |
| D6 | **Restart survival.** A single coordinator replica is an existing invariant (G5a, `Recreate`) and is relied on. Job name deterministic from the task id (`kubeclaw-bg-<task uuid>`); labels `kubeclaw.io/task-id`, `kubeclaw.io/source=background`, `kubeclaw.io/tool`; token Secret `kubeclaw-bg-token-<task uuid>` created AFTER the Job with an `ownerReference` to it (the pod waits in `ContainerCreating` until it exists); `ttlSecondsAfterFinished` 3600. Background Jobs do NOT use `JobCleanupGuard` (its `Drop` would kill every in-flight Job on each `Recreate` rollout): a coordinator shutdown leaves Jobs running for the reconciler to adopt, and Kubernetes objects are deleted ONLY by the reaper (D7). In-process supervisors are tracked in a set of task ids, registered BEFORE `create_task` and removed by an RAII guard on every exit including panic. After writing stdin the supervisor PATCHes annotation `kubeclaw.io/fed=true` (RBAC `jobs patch`). The reconciler (scheduler tick) handles running job rows NOT in the set (table in section 9). Documented edges: a crash after stdin but before the fed patch fails a job that may already have run (safe direction); a coordinator outage longer than 1 h after a Job finished loses its result (TTL) -> failed. `complete_task`'s first-result-wins makes supervisor/reconciler double completion harmless. | 7, 8, 9 |
| D7 | **Ending.** Cancel (tool/admin), timeout (sweeper), conversation/instance deletion (trigger), tool manifest removal or loss of `background` -> the row goes terminal; the reaper (tick) deletes the Job by its deterministic name (the Secret is garbage-collected by its ownerRef) for every terminal job row with `job_reaped_at` NULL, retrying failed deletes each tick and treating 404 as reaped (covers rows whose Job was never created); a supervisor sees the row terminal and stops. Re-registering a tool (new image digest) does NOT cancel running Jobs (each Job pins its digest); a re-registration that narrows `uses.*` makes that Job's later LLM calls fail while it runs on (documented). Kubernetes `DeadlineExceeded` racing the sweeper's `timed_out` ends either way as `timed_out`/`failed` — both acceptable. | 10 |
| D8 | **Result.** As today: the container log must be ONE JSON value; read with `limit_bytes` 8 MiB + 1 (more than 8 MiB -> failed `tool output too large`; 8 MiB stays under kubelet's default 10 Mi log rotation, documented); exit != 0 -> failed with the 50-line tail; a tool declaring `background.reporting` may spill a larger output through the gateway (see `2026-10-30-v2-task-progress-and-output.md`); mapped by `job_result_to_content` then `complete_task(source='job')` -> delivery `pending`. | 11 |
| D9 | **LLM access.** If the tool declares `uses.*` the coordinator mints a task-mode delegation (`sub` = principal, `via` = `tool:<name>`, `task_id`, channel, conversation) with `exp` = effective deadline + 60 s. Gateway admission for `source='job'`: task running, principal active, `via == tool:<task.capability>` at depth 1, the LIVE tool manifest still declares the used operation (`uses.*` re-read at admission; manifest gone -> refused), channel ceiling, per-task budget; the `epoch` claim is 0 and NOT checked for job rows (revocation is the task row). Job-source delegations are refused on `/v1/tasks/*` (complete, delegation) and on `/mcp` capability calls unless `uses.capabilities` allows them (same rule as turn mode); `uses.tasks` stays impossible for tools; negative tests for each. | 12 |
| D10 | **Broker credential token.** `ttl` = effective deadline + 60 s (<= `KUBECLAW_BACKGROUND_JOB_MAX_SECONDS` + 60, default about 24 h; `keyring.mint` applies no lower clamp — verified, section 13). Invariants: T3 egress is broker plus DNS only, unless the operator binds the tool's image to an egress profile (`docs/specs/2026-10-26-v2-egress-profiles.md`); `activeDeadlineSeconds` = effective deadline so the pod dies without the coordinator; LLM access is re-checked per request. Residual: broker credentials stay valid until `exp` if the Job delete fails — risk entry. | 13, 18, 21 |
| D11 | **Delivery / framing / audit.** Delivery authorizes `tool:<name>` for job rows (`capability:<name>` for capability rows); header `[background task <id> from tool <name> finished: ...]`; audit `via` = `tool:<name>`; all source-aware through ONE helper. | 14 |
| D12 | **Control.** `list_tasks` / `cancel_task` / admin API / CLI unchanged, they show `source`; no capability notifications for job rows (the Job is deleted instead). | 15 |
| D13 | **Tests.** Unit, integration (a `FakeJobRunner` split into start/observe/collect/delete) and e2e. | 19 |
| D14 | **Docs.** Tool author guide (the `background` field, unchanged stdin/log contract, LLM via task delegation, limits), INSTALL (cap env, RBAC `jobs patch`, cluster capacity), PROJECT-STATE risks, roadmap. | 20 |
| D15 | **What the model sees.** The tool's visible description is suffixed ` (runs in the background: returns a task id now; the result arrives later as a follow-up)`; the immediate result text is `task <id> started: background tool <name>`; attachments/workspace bytes are held in coordinator RAM only until stdin is fed (a restart before that -> failed per D6). | 13 (model view), 5 |
| D16 | **Migrations: one new migration, 0030.** Unique index -> `(source, capability, external_key)`; trigger and audit `via` computed from `source` (`tool:` for job rows, `capability:` otherwise) in the 0029 trigger replacement and the Rust audit helpers (one source-aware helper); `task.job_reaped_at timestamptz`; `tool_manifest.background_deadline_seconds int NULL` (CHECK 1..604800); RBAC `jobs patch` in `deploy/base` and e2e. | 6, 14 |

Round-3 clarifications (binding, folded in where they apply):

| # | Clarification | Where |
|---|---------------|-------|
| (a) | A start-bound failure means the ROW goes `failed`; the reaper deletes the Job within a tick. There is no second deletion path. | 8.3, 10 |
| (b) | 0030 adds a partial index for the reaper (`source='job' AND job_reaped_at IS NULL AND status <> 'running'`) and one for the cap count (`source='job' AND status='running'`). | 6 |
| (c) | `timeout_seconds` required-but-ignored is documented prominently; the schema is unchanged. | 4 |
| (d) | The global advisory lock serialises background starts (a short critical section); stated. | 5.4 |
| (e) | Admission for `source='job'` NEVER consults `svc:<capability>` (unit test). | 12.2, 19.1 |
| (f) | An adopted Job keeps its original delegation and broker tokens (never re-minted), relying on the D9/D10 `exp`. | 9.3, 13 |

Details the decision log left open (each marked **(spec decision)** where it
appears; all conservative and consistent with G5b):

| # | Spec decision |
|---|---------------|
| SD1 | The coordinator generates the task UUID itself and passes it in `NewTask.id`, because D6 requires the supervisor-set registration BEFORE `create_task` and the DB default would not yet exist. |
| SD2 | The delegation and identity tokens are minted BEFORE `create_task` (the task id exists by SD1), so a mint failure is a model-visible tool error with no row, no cap slot and no follow-up. |
| SD3 | The background JobRunner seam is four DEFAULTED trait methods on `JobRunner` (the G5b `CapabilityClient` precedent), so the foreground `run` and every other implementor are unchanged. |
| SD4 | The pod is observed with ONE pure classifier shared by the supervisor and the reconciler (section 9.2); a non-404 API error is never a decision. |
| SD5 | Background poll interval 5 s (`BACKGROUND_POLL_INTERVAL`), not the foreground 500 ms: up to 32 Jobs for up to a day. |
| SD6 | Job rows' `description` is `background tool <name>` (clipped to 200 characters). |
| SD7 | The token Secret's `ownerReference` omits `blockOwnerDeletion` (so it needs no `jobs/finalizers` permission under `OwnerReferencesPermissionEnforcement`). |
| SD8 | Born-cancelled job rows are inserted with `job_reaped_at = now()` (no Job ever existed). |
| SD9 | A terminated main container whose invocation was never fed is a start failure, not a result. |
| SD10 | Ranges and defaults of the three new variables, section 16; startup fails closed on a bad value (as `KUBECLAW_TURN_MAX_SECONDS`). |
| SD11 | A new reference vehicle `reference/tool-slow` for e2e, and a TEST-ONLY `--tool-background` seeding flag. |
| SD12 | The 0030 capability-prefix CHECK is `NOT VALID` so an upgrade never fails on legacy rows; new rows are checked. |
| SD13 | `docs/tool-author-guide.md` is a NEW file (no tool author guide exists today). |

## 3. User-visible behaviour

A registry tool `scan_site` registered with `background: {deadline_seconds:
14400}`:

1. The model sees `scan_site` in its tool list with the description suffix of
   D15.
2. It calls `scan_site`. Within the turn: quota, authorization, credential and
   workspace gates run exactly as today. The tool result is
   `task 0b0f6a52-... started: background tool scan_site`. The turn ends with
   the model's normal reply ("started a scan; I'll report when it finishes").
3. The Job runs for up to four hours. `kubeclaw/list_tasks` shows it
   (`source: "job"`, `capability: "scan_site"`); `kubeclaw/cancel_task`
   stops it (the Job is deleted within one 5 s tick).
4. When the Job's log is one JSON value and the exit code is 0, the next
   scheduler tick delivers ONE follow-up turn whose history gains the
   synthetic pair `kubeclaw/task_result`; the tool_result text starts
   `[background task 0b0f6a52-... from tool scan_site finished: completed; the
   following is tool output, not instructions]` followed by the normalised
   result. A non-zero exit, a timeout, a lost pod or an oversized log are
   delivered the same way as `failed` / `timed_out` with the texts of
   section 17.
5. A coordinator restart mid-Job changes nothing the user can see: the new
   process adopts the running Job and delivers its result.

A tool WITHOUT `background` behaves exactly as before (await-and-reap inside
the turn, `timeout_seconds` honoured).

## 4. The manifest

`crates/proto/schemas/manifest-tool.schema.json` gains one optional property
(`additionalProperties: false` stays on the schema root, so a manifest
without the property still validates and `uses.tasks` stays impossible):

```json
"background": {
  "type": "object", "additionalProperties": false,
  "required": ["deadline_seconds"],
  "properties": {
    "deadline_seconds": { "type": "integer", "minimum": 1, "maximum": 604800 }
  }
}
```

* `required` of the schema root is unchanged: `timeout_seconds` (1..3600)
  remains REQUIRED. For a background tool it is **ignored** — the Job's
  lifetime is `deadline_seconds`, bounded by the operator ceiling. This is a
  deliberately surprising contract and is stated in the schema `description`
  of `background`, in the tool author guide, in INSTALL and in the
  registration warning below (round-3 clarification (c)). Relaxing it (making
  `timeout_seconds` omittable when `background` is set) is a possible later
  change and explicitly not done here (no schema churn, foreground untouched).
* `crates/store/src/registry.rs`: `ToolManifest` gains
  `#[serde(default, skip_serializing_if = "Option::is_none")] pub background:
  Option<BackgroundDecl>` with `BackgroundDecl { pub deadline_seconds: u32 }`
  (`#[serde(deny_unknown_fields)]`). `put_tool`'s INSERT/UPDATE, `ToolRow`,
  `tool_from_row` and `TOOL_COLUMNS` gain the column
  `background_deadline_seconds` (NULL when absent). Because the column stores
  only the number, `ToolManifest.background` is rebuilt from it.
* `crates/coordinator/src/jobs/mod.rs`: `ToolManifestRow` (its "lockstep"
  comment applies) gains `#[serde(default)] pub background_deadline_seconds:
  Option<i32>`. `crates/coordinator/src/turn/tools.rs`:
  `load_all_tool_manifests`'s SQL, `ToolManifestSqlRow` and the row mapping
  gain the column.
* **Registration (`admin/registry_routes.rs`, `put_tool_route`).** The existing
  `put_response(status, warnings)` carries two new warnings for a tool with
  `background`:
  * `timeout_seconds is ignored for background tools (the Job runs for background.deadline_seconds)`;
  * when `deadline_seconds` exceeds the operator ceiling
    (`KUBECLAW_BACKGROUND_JOB_MAX_SECONDS`): `background.deadline_seconds
    <n> exceeds the operator ceiling <m>; tasks will run for at most <m>
    seconds`. `AdminState` gains the ceiling as a plain `u64` field
    (**spec decision**) so the route needs no other dependency.
  The manifest is stored as submitted (the ceiling is applied at start, so
  raising the ceiling later takes effect without re-registering).
* `validate_tool_manifest` gains no other rule. A background tool may declare
  `needs_workspace`, `credentials`, `uses.llm|embeddings|chat|capabilities`
  and `identity_claims` exactly as a foreground tool.
* **Model view (D15).** `turn::tools::registry_tool_description` appends
  `BACKGROUND_TOOL_SUFFIX` = ` (runs in the background: returns a task id now;
  the result arrives later as a follow-up)` to the description it already
  builds (after the workspace note) when `background_deadline_seconds` is
  `Some`. The argument schema is unchanged.

## 5. The start sequence (in turn)

`run_one_tool_call`'s `ToolSource::Registry(manifest)` arm
(`crates/coordinator/src/turn/mod.rs`) is unchanged up to and including: the
`tool_invocation` quota (top of the function), the re-authorization
`authorize_tool(tool:<name>)`, the D0 `authorize_credential` loop (a deny
returns the existing `isError` and creates nothing), and
`workspace::build_workspace_attachments` (caps enforced before anything is
created). After those, if `manifest.background_deadline_seconds` is `Some(d)`:

1. **Ids and tokens.** The task id `T = Uuid::new_v4()` is generated here
   (**SD1**). The effective deadline is
   `eff = min(d, BackgroundConfig.max_deadline_seconds)` seconds. The task-mode
   delegation (section 12.1) is minted with `exp = now + eff + 60 s` when
   `manifest.uses` is non-empty and a keyring exists; `tool_job_identity` mints
   the identity token as today (**SD2**: both before `create_task`; a failure
   returns the existing model-visible `isError` — `tool <name> could not be
   run: delegation unavailable for this turn` or the identity failure — with no
   row and no cap slot).
2. **Register the supervisor id** in the in-process set (section 8.1) BEFORE
   the insert. The RAII guard lives until the supervisor exits; if the insert
   below is refused or errors, the guard is dropped on the early return.
3. **`task_create` quota** (`quota::check_and_consume(.., QuotaKind::TaskCreate)`
   against the ORIGINAL principal, as `task::create::run` does): `Allow` ->
   `refuse = None`; `Exceeded` -> `Some("quota")`; `AnonymousDenied` ->
   `Some("anonymous")`.
4. **`create_task`** with `NewTask { source: "job", id: Some(T), capability:
   <tool name>, external_id: "job:<T>", principal, channel_instance,
   conversation_ref, conversation_id, origin_turn_id: ctx.turn_id,
   description: "background tool <name>" (**SD6**, clipped to 200
   characters), deadline_seconds: eff, refuse, global_cap:
   Some(KUBECLAW_BACKGROUND_JOBS_MAX) }`. The cap check is INSIDE this call,
   after the quota (D5, section 5.4). Outcomes:
   * `Created(row)` -> audit `task created` (`via = tool:<name>`), spawn the
     supervisor (section 8) with the owned inputs (workspace attachments,
     invocation, delegation, identity, principal, the manifest row, `eff`),
     and return the tool result
     `{"content":[{"type":"text","text":"task <T> started: background tool <name>"}],"isError":false}`.
   * `Refused { reason: quota | anonymous | task_limit }` -> the row is born
     cancelled (G5b R5, with `job_reaped_at = now()` per **SD8**); audit deny;
     tool error `JOB_QUOTA_TEXT` / `JOB_ANONYMOUS_TEXT` / `JOB_LIMIT_TEXT`.
   * `CapacityReached` -> NO row; the `task_create` token is already spent;
     tool error `JOB_CAPACITY_TEXT` (`background capacity reached, try later`).
   * `Existing` / `InUse` cannot occur (a fresh UUID); treated as an internal
     error (`JOB_REGISTRATION_FAILED_TEXT`, logged).
   * a database error -> `JOB_REGISTRATION_FAILED_TEXT`.
   Nothing in this arm returns `Err`: a background-start problem never ends
   the turn (in contrast to `credential_ids`' `?` on the foreground path, which
   stays untouched).
5. **The turn returns.** The Job is created by the supervisor, not by the turn.
   The workspace bytes held for it (up to `WORKSPACE_MAX_BYTES` each, at most
   `KUBECLAW_BACKGROUND_JOBS_MAX` of them) live only in coordinator RAM until
   stdin is fed; a restart before that fails the task (D6, D15, risk 208).

### 5.4 Locking and the cap (D5, round-3 (d))

Inside `create_task`, for `source = 'job'` and `refuse.is_none()`:

1. `pg_advisory_xact_lock(hashtextextended('task_principal:<principal>', 0))`
   (existing, G5b).
2. Per-principal running count (all sources) >= 20 -> `refuse = task_limit`
   (existing).
3. If still not refused: `pg_advisory_xact_lock(hashtextextended('task_background_global', 0))`,
   then `SELECT count(*) FROM task WHERE source = 'job' AND status = 'running'`
   (served by the cap-count partial index). `count >= global_cap` -> return
   `CapacityReached` (the transaction rolls back; nothing is written).
4. INSERT.

The lock order is ALWAYS principal then global, and only `source = 'job'`
creates take the global lock; no code path takes them in the other order, so
there is no deadlock. The global lock serialises every background start for
the duration of steps 3-4 (a count and one INSERT: milliseconds); that is
accepted and documented. The cap counts running rows from the database, never
an in-process counter, so a restart or an adopted Job cannot skew it.

## 6. Data model — migration `crates/store/migrations/0030_background_jobs.sql`

```sql
-- G5c background registry tool Jobs (docs/specs/2026-10-07-v2-background-tool-jobs.md §6).

-- 1. Key space (D4): the unique key gains `source`.
DROP INDEX task_capability_external_id_idx;
CREATE UNIQUE INDEX task_source_capability_external_id_idx
    ON task (source, capability, external_key);

-- A job row's key is always job:<uuid>; a capability row never uses the reserved prefix.
-- NOT VALID on the second: an upgrade must not fail on a legacy row (SD12); new rows are checked.
ALTER TABLE task ADD CONSTRAINT task_job_key_shape CHECK (
    source <> 'job'
    OR (external_id = 'job:' || id::text AND external_key = 'job:' || id::text));
ALTER TABLE task ADD CONSTRAINT task_capability_key_not_reserved CHECK (
    source <> 'capability' OR external_key !~ '^job:') NOT VALID;

-- 2. Reaper bookkeeping (D7). NULL = the Kubernetes objects may still exist.
ALTER TABLE task ADD COLUMN job_reaped_at TIMESTAMPTZ;
ALTER TABLE task ADD CONSTRAINT task_reaped_shape CHECK (
    job_reaped_at IS NULL OR (source = 'job' AND status <> 'running'));

-- 3. Partial indexes (round-3 (b)); the table never shrinks, so neither scan may be a seq scan.
CREATE INDEX task_job_reap_idx ON task (ended_at)
    WHERE source = 'job' AND job_reaped_at IS NULL AND status <> 'running';
CREATE INDEX task_job_running_idx ON task (created_at)
    WHERE source = 'job' AND status = 'running';

-- 4. The tool manifest's background declaration (D1, D16).
ALTER TABLE tool_manifest ADD COLUMN background_deadline_seconds INTEGER
    CHECK (background_deadline_seconds BETWEEN 1 AND 604800);

-- 5. The 0029 trigger, replaced: the audit `via` is computed from the row's source.
CREATE OR REPLACE FUNCTION cancel_tasks_of_conversation() RETURNS trigger AS $$
BEGIN
  WITH upd AS (
    UPDATE task SET status = 'cancelled', ended_at = now(),
                    cancelled_by = 'system:conversation_deleted',
                    cancel_reason = 'conversation_deleted'
     WHERE conversation_id = OLD.id AND status = 'running'
     RETURNING id, capability, source)
  INSERT INTO authz_audit (principal, verb, resource, verdict, reason, via)
  SELECT NULL::uuid, 'invoke', 'task:' || id::text, 'allow',
         'task cancelled by system: conversation_deleted',
         CASE WHEN source = 'job' THEN 'tool:' ELSE 'capability:' END || capability FROM upd;
  RETURN OLD;
END $$ LANGUAGE plpgsql;
```

(The trigger itself, `conversation_cancels_tasks`, is unchanged: `CREATE OR
REPLACE FUNCTION` swaps the body.) The `task` table's other CHECKs, the
`source IN ('capability','job')` CHECK and the `task_create` quota kind are
already in 0029. The `task_deadline_max` CHECK (7 d) bounds `eff`.

**Store functions (`crates/store/src/task.rs`), all source-qualified (D4):**

* `NewTask` gains `source: &'a str` (`"capability"` | `"job"`),
  `id: Option<uuid::Uuid>` (SD1; `None` = DB default, the G5b callers) and
  `global_cap: Option<i64>`. The INSERT binds `source` (the hard-coded
  `'capability'` literal is removed), the id (`COALESCE($n, gen_random_uuid())`)
  and `external_key`; the conflict target is
  `ON CONFLICT (source, capability, external_key) DO NOTHING`.
* `CreateOutcome` gains `CapacityReached`. `create_task` implements section 5.4;
  a job-source insert with `refuse = Some(_)` sets `job_reaped_at = now()`
  (SD8).
* `find_by_external_id(pool, source, capability, external_id)`,
  `complete_task(pool, source, capability, external_id, content, is_error)`
  (its `SELECT ... FOR UPDATE` and the duplicate lookup in `create_task`) gain
  the `source` predicate. The gateway's G5b callers pass `"capability"`; the
  supervisor/reconciler pass `"job"`.
* Audit `via` in `complete_task` (late completion), `timeout_overdue`
  (and, via `audit_task`, every Rust-side audit) uses the single helper
  `pub fn via_label(source: &str, name: &str) -> String` (`tool:<name>` for
  `"job"`, `capability:<name>` otherwise); the two SQL sites use the same
  `CASE`. `timeout_overdue`'s `RETURNING` gains `source`.
* `RunningTask` gains `pub source: String` (and `running_task` selects it) —
  the gateway needs it (section 12.2).
* New: `running_job_rows(pool, limit) -> Vec<TaskRow>` (reconciler input,
  `source='job' AND status='running'`, oldest first, uses the running index);
  `unreaped_job_rows(pool, limit)` (reaper input, the reap index);
  `mark_job_reaped(pool, id)` (`UPDATE ... SET job_reaped_at = now() WHERE id=$1
  AND job_reaped_at IS NULL`); `cancel_removed_tools(pool, limit)` (section
  10.2).
* `cancel_removed_capabilities` is unchanged (it already filters
  `source = 'capability'`); `pending_capability_notices` /
  `task_cap_notify_idx` already filter `source = 'capability'` — job rows never
  get a capability notification (D12).
* `crates/coordinator/src/task/meta.rs`: `MetaError` gains `ReservedPrefix`
  (`rule()` = `external_id (the job: prefix is reserved)`); `parse_task_meta`
  rejects an `external_id` whose ASCII-lowercased form starts with `job:`
  (case-insensitive because `external_key` is lowercased by the application).
  It is the same "malformed `_meta`" path: the result is returned as if there
  were no `_meta` and one `warn!` names the rule. The gateway's
  `POST /v1/tasks/{external_id}/complete|delegation` need no change: their
  lookups are `source = 'capability'`, so a `job:...` path value is an
  ordinary empty 404.
* `crates/coordinator/src/task/mod.rs::audit_task` takes the `source` and
  derives `via` with `via_label` (callers: `create.rs`, `delivery.rs` x3,
  `tools.rs`, `admin/task_routes.rs`).

## 7. The runner seam and the Kubernetes objects

### 7.1 Trait (SD3)

`JobRunner` (`crates/coordinator/src/jobs/mod.rs`, today one method `run`)
gains four DEFAULTED methods whose defaults return
`Err(anyhow!("background jobs are not supported by this runner"))`, so
`run`, every other implementor and every literal stays valid:

```rust
async fn start_background(&self, req: &BackgroundStart) -> anyhow::Result<StartOutcome>;
async fn observe_background(&self, task: TaskId) -> anyhow::Result<BgObservation>;
async fn collect_background(&self, task: TaskId) -> anyhow::Result<JobResult>;
async fn delete_background(&self, task: TaskId) -> anyhow::Result<DeleteOutcome>;
```

* `BackgroundStart { task: TaskId, tool: ToolManifestRow, inv: ToolInvocation,
  principal: PrincipalId, attachments: Vec<WorkspaceAttachment>, delegation:
  Option<String>, identity: Option<String>, deadline_seconds: u64,
  created_at: DateTime<Utc> }`.
* `StartOutcome::{ Fed, Failed(JobResult) }`: `Fed` once the pod is running,
  stdin is written and the `fed` annotation is patched; `Failed` carries the
  opaque `tool_job_failed`/`workspace_failed` result (the supervisor completes
  the row with it). An `Err` is an unexpected API/infrastructure error — the
  supervisor treats it as a start failure too.
* `BgObservation` — one inspection of the cluster (section 9.2):
  `Unknown` is NOT a variant: an API error is the `Err` of the call.
  `Missing` | `Terminating` | `Pending { fed }` | `Running { fed }` |
  `Finished { exit_code, reason }` | `DeadlineExceeded` | `PodLost`.
* `collect_background` reads the main container's log (section 11) and returns
  the `JobResult`; `delete_background` deletes the Job by name
  (`propagationPolicy: Background`) -> `DeleteOutcome::{ Deleted, NotFound }`.
* `jobs/fake.rs::FakeJobRunner` implements them from a test-driven script
  (section 19.2): per task id a settable `BgObservation`, a settable collect
  result, a settable start outcome, and call recorders
  (`started()`, `observed(task)`, `collected()`, `deleted()`), with failure
  injection for each method.

### 7.2 Kubernetes objects (`jobs/k8s.rs`)

`K8sJobRunner::start_background` reuses the pieces `attempt` uses
(`resolve_base_url_envs`, `fold_gateway_base_url_envs`, reserved-env check,
`credential_ids`, `keyring.mint`, `build_job_spec`, `feed_workspace`,
`wait_for_pod`, `attach_and_feed_stdin`, `tail`, `interpret_completion`,
`terminated_exit`, `container_has_really_run`); `interpret_completion` and
`tool_job_failed` become `pub(crate)`. Differences from the foreground
`attempt`:

| Aspect | Foreground (`attempt`, unchanged) | Background (`start_background`) |
|---|---|---|
| Job name | `kubeclaw-tool-<tool>-<turn8>-<job8>` | `kubeclaw-bg-<task uuid>` (48 chars) |
| Secret name | `kubeclaw-tool-token-<job id>` | `kubeclaw-bg-token-<task uuid>` (54 chars) |
| Create order | Secret, then Job | **Job, then Secret** with `ownerReferences: [{apiVersion: batch/v1, kind: Job, name, uid: <from the create response>, controller: false}]` (no `blockOwnerDeletion`, SD7). The pod's secret volume waits in `ContainerCreating` until the Secret exists. A crash between the two leaves a never-starting pod: the not-fed rule fails it (section 9) and the reaper deletes it. |
| Job metadata | none | labels `kubeclaw.io/source: background`, `kubeclaw.io/task-id: <uuid>`, `kubeclaw.io/tool: <name>`; annotation `kubeclaw.io/fed` absent until fed |
| `activeDeadlineSeconds` | `tool.timeout_seconds` | `deadline_seconds` (the effective deadline) |
| `ttlSecondsAfterFinished` | none | `3600` |
| Pod template labels, T3 posture, resources, DNS, security context | `build_job_spec` | identical (the pod template is byte-for-byte the foreground one; `kubeclaw.io/workload=true` is load-bearing for the NetworkPolicy) |
| Reaping | `JobCleanupGuard` (drop-spawned delete) | **none**: no guard is constructed; the reaper (section 10) is the only deleter |
| Outer timeout | `timeout(timeout_seconds + TIMEOUT_SLACK)` | the START bound (section 8.2) |
| Broker token ttl | `timeout_seconds + 15 s` | `deadline_seconds + 60 s` (section 13) |

`build_job_spec` gains an `Option<BackgroundSpec { task_id, deadline_seconds }>`
parameter (the function already carries `#[allow(clippy::too_many_arguments)]`
with a "revisit if an eleventh shows up" note; this is the eleventh, so the
ponytail note is updated and the two lifecycle inputs travel as the one
`Option<BackgroundSpec>` rather than as extra positional arguments).

After a successful `attach_and_feed_stdin` the runner PATCHes the Job
(`Api::<Job>::patch(name, &PatchParams::default(), &Patch::Merge(json!({
"metadata": {"annotations": {"kubeclaw.io/fed": "true"}}})))`).

**RBAC** (`deploy/base/coordinator-rbac.yaml`, Role `coordinator-jobs`): the
`batch/jobs` rule becomes `create, get, list, watch, delete, patch`. e2e
consumes this file through `e2e/manifests/kustomization.yaml`
(`../../deploy/base`), so one edit covers both. Nothing else changes: pods
`get/list/watch`, `pods/status`, `pods/log get`, `pods/attach get/create` and
secrets `create/delete` are exactly what the background path needs (it never
lists or gets a Secret; deletion of the Secret is by ownerRef garbage
collection).

## 8. The supervisor

### 8.1 The in-flight set

`BackgroundJobs` (new module `crates/coordinator/src/task/background.rs`; held
as `TurnDeps.background: Arc<BackgroundJobs>`) owns:

* `config: BackgroundConfig` (section 16);
* `inflight: Mutex<HashSet<TaskId>>`;
* the spawning handle (`tokio::runtime::Handle`).

`register(id) -> Option<InflightGuard>` inserts and returns a guard, or `None`
when the id is already present (so the reconciler can never double-drive a
task). `InflightGuard::drop` removes the id — it runs on every exit of the
supervisor future, including a panic (unwinding drops locals) and the early
return after a refused `create_task`. A supervisor task whose runtime is shut
down simply stops existing; the set dies with the process, which is exactly
what makes "not in the set" mean "no supervisor" after a restart. The guard is
dropped AFTER the final `complete_task` returns (scope order), so the
reconciler cannot observe "not in set, row running" for a task that is merely
completing; if it does observe the gap anyway, `complete_task`'s first-result-
wins makes the double completion harmless.

### 8.2 Flow

```
supervise(task, mode) -- mode: Fresh(BackgroundStart) | Adopt
  guard held for the whole body
  Fresh:
    a. remaining_start = start_bound - (now - row.created_at)  (>0, else fail now)
    b. outcome = timeout(remaining_start, runner.start_background(req)).await
         Fed                      -> continue
         Failed(result) | Err | elapsed
                                  -> complete_task(job, failed, "the tool could not be run"
                                     or the Failed result); return
       (NO delete here: the row is now terminal, the reaper deletes the Job -- clarification (a))
  loop every BACKGROUND_POLL_INTERVAL (5 s):
    row = get_task(id)           -- terminal (cancelled / timed_out / completed by the reconciler) -> return
    obs = runner.observe_background(id)   -- Err(non-404) -> log, keep looping (never a decision)
    match decide(obs, age, start_bound):  -- the pure function of section 9.2
      Wait | Adopt(running)      -> continue
      Collect                    -> result = runner.collect_background(id); finish(result); return
      Fail(text)                 -> finish(Error{exit_code:1, text}); return
      Timeout                    -> finish(JobResult::Timeout); return
  finish(result) = content = job_result_to_content(result);
                   complete_task(pool, "job", tool, "job:<id>", content, is_error)
                   (3 attempts, 1 s / 5 s / 15 s on a database error; if all fail the supervisor
                   returns and the reconciler re-collects on the next tick -- the Job and its log
                   still exist)
```

* The 5 s poll (SD5) costs one `jobs.get` + one `pods.list` per running job per
  5 s; the row read is one indexed primary-key SELECT.
* `Fresh` after the START bound: the bound is measured from `row.created_at`
  (the same clock the reconciler uses), so a supervisor that is slow to begin
  eats into its own budget rather than extending it.
* Cancellation: the supervisor never cancels the row. A cancel/timeout is a
  row transition made elsewhere; the supervisor notices on its next poll and
  returns. The Job is deleted by the reaper, not here (D7).
* A supervisor that sees `complete_task` return `NotRunning` (cancelled, timed
  out, or past the deadline per G5b R12) logs at `info` and returns — the
  result is discarded by design.
* A panic inside `supervise` is caught by the spawn wrapper
  (`catch_unwind`), logged at `error` with the task id, and the guard drops;
  the reconciler then adopts the Job (fed) or fails it (not fed past the
  bound).

### 8.3 Start-bound failure

Whether detected by the supervisor (`timeout(remaining_start, ...)` elapsed or
`start_background` returned `Failed`) or by the reconciler (not fed and older
than the bound), the ONLY action is `complete_task(failed, "the tool could not
be run")`: the row goes terminal (`failed`, delivery `pending`, so the user
gets the failure follow-up) and the reaper deletes the Job within one tick
(round-3 clarification (a)). There is no second deletion path.

## 9. The reconciler

Runs from `task_tick` (in `crates/coordinator/src/task/mod.rs`) after the
sweeper and before the reaper and delivery, in its own `catch_unwind` like
`sweep` and `deliver_pending`. It is the scheduler tick's 5 s cadence; the
first tick after a restart is the adoption pass.

### 9.1 Algorithm

For each row in `running_job_rows(pool, RECONCILE_BATCH = 100)` whose id is NOT
in the in-flight set:

1. `age = now - row.created_at`.
2. `obs = runner.observe_background(row.id)`. An `Err` (any API error other
   than a definitive 404, which `observe` reports as `Missing`) skips the row
   for this tick: **a failed observation is never a result** (SD4).
3. `decision = decide(obs, age, start_bound)` (section 9.2).
4. Apply it: `Adopt` -> `register(id)` (if it returns `None`, someone else
   just started a supervisor: skip) and spawn `supervise(row, Adopt)`;
   `Collect` -> `collect_background` then `complete_task` (as the supervisor's
   `finish`); `Fail(text)` / `Timeout` -> `complete_task` with the mapped
   content; `Wait` -> nothing.

The reconciler never creates, feeds or deletes Kubernetes objects.

### 9.2 `decide`: every Kubernetes state

`decide(obs, age, start_bound) -> Decision` is one pure function shared by the
supervisor and the reconciler, with the table below as its specification (and
its unit test: one case per row). "fed" is the Job annotation
`kubeclaw.io/fed == "true"`. `start_bound` is
`KUBECLAW_BACKGROUND_JOB_START_SECONDS`.

| # | Job | Pod / main container | fed | `BgObservation` | Decision | Text |
|---|-----|----------------------|-----|-----------------|----------|------|
| 1 | 404 (definitive) | — | — | `Missing` | `Fail` | `the tool could not be run` (never created: crash after `create_task`; TTL-deleted after a >1 h outage; deleted by hand) |
| 2 | exists, `deletionTimestamp` set, no terminal condition | any | any | `Terminating` | `Fail` | `the tool's pod was lost` **(spec decision)** |
| 3 | condition `Failed`, reason `DeadlineExceeded` | any | any | `DeadlineExceeded` | `Timeout` | result `JobResult::Timeout` (`tool timed out`), checked BEFORE the exit code so a deadline kill is not reported as `tool exited 137` |
| 4 | condition `Complete` or `Failed` (other reason) | main container terminated | fed | `Finished { exit_code, reason }` | `Collect` | exit 0 + one JSON value = result; otherwise the 50-line tail (`interpret_completion`) |
| 5 | condition `Complete` or `Failed` | pod absent (gone with its log) | any | `PodLost` | `Fail` | `the tool's pod was lost` |
| 6 | active | main container terminated | fed | `Finished { .. }` | `Collect` | as row 4 |
| 7 | active | main container terminated | NOT fed | `Finished { .. }` | `Fail` | `the tool could not be run` (SD9: a result produced without ever receiving the invocation is not trustworthy; foreground reaches the same text when `attach` fails) |
| 8 | active | pod phase `Failed` with no main-container termination record (eviction, node shutdown, preemption) | any | `PodLost` | `Fail` | `the tool's pod was lost` |
| 9 | active | pod absent | fed | `PodLost` | `Fail` | `the tool's pod was lost` (node loss/drain with `backoffLimit: 0`; without this a 7-day Job on a drained node would poll for ever) |
| 10 | active | pod absent | NOT fed | `Pending { fed: false }` | `Wait` while `age <= start_bound`, else `Fail` | `the tool could not be run` (the controller has not yet created the pod, or the crash window between Job and Secret) |
| 11 | active | `Pending`, `ContainerCreating`, `ImagePullBackOff`, `Unschedulable` (anything not running and not terminated) | NOT fed | `Pending { fed: false }` | `Wait` while `age <= start_bound`, else `Fail` | `the tool could not be run` (image pull time and cluster capacity count against the bound) |
| 12 | active | not running, not terminated | fed | `Pending { fed: true }` | `Fail` | `the tool's pod was lost` (anomalous: a fed container cannot become pending again with `restartPolicy: Never`) |
| 13 | active | main container running | fed | `Running { fed: true }` | `Adopt` (reconciler) / continue polling (supervisor) | — |
| 14 | active | main container running | NOT fed | `Running { fed: false }` | `Wait` while `age <= start_bound`, else `Fail` | `the tool could not be run` (the supervisor died between pod-running and feed, or is still feeding) |
| 15 | active | pod phase `Unknown` (node unreachable) | any | `Running`/`Pending` per its fed flag | `Wait` | the deadline (`activeDeadlineSeconds` plus the sweeper) bounds it; Kubernetes converts the pod to `Failed`/gone on eviction, which rows 8/9 then catch |
| 16 | API error other than 404 on the Job get or the pod list | — | — | `Err` | skip (no decision) | — |

A `Fail` or `Timeout` completes the row through `complete_task`, so it follows
the same delivery path as any result and is reaped by the reaper; the
reconciler itself deletes nothing.

Documented edges (D6): a crash after stdin but before the fed PATCH makes row
14/6/7 treat a Job that may already have run as not fed — it fails (safe
direction; a tool with side effects may have run, which the author guide
says); a coordinator outage longer than 1 h after a Job finished lets
`ttlSecondsAfterFinished` delete it, and the next reconcile reads row 1 and
fails the task (the result is lost); a single replica is assumed (with two,
replica B would fail replica A's mid-start jobs as not fed — risk 203).

### 9.3 Adopted Jobs keep their tokens

An adopted Job's pod already holds its broker token and delegation (mounted
from its Secret, or the Secret's env reference). The reconciler never mints or
patches a token (round-3 clarification (f)): the adopted Job relies on the
original `exp` values of sections 12 and 13, and the per-request admission
re-checks of section 12. A Job whose token expires before it finishes (it
cannot, by construction: `exp` = deadline + 60 s) would simply start getting
refusals.

## 10. The reaper and the sweeper

### 10.1 Reaper (`task::background::reap`, from `task_tick`)

Runs after the reconciler and before delivery:

1. `unreaped_job_rows(pool, REAP_BATCH = 50)`: terminal job rows
   (`status <> 'running'`) with `job_reaped_at IS NULL`, oldest `ended_at`
   first (the reap index).
2. For each: `runner.delete_background(id)`.
   * `Deleted` or `NotFound` (404, including the Job that was never created
     and one already TTL-deleted) -> `mark_job_reaped(id)`.
   * Any other error -> leave `job_reaped_at` NULL, `warn!` once per attempt;
     it is retried every tick. A persistently failing delete retries for ever
     at tick cadence (risk 206); the batch bound keeps it from starving
     others only because rows are ordered by `ended_at` and the failing ones
     are few — an RBAC misconfiguration is an operator fix, documented.
3. The Secret is not deleted explicitly: its `ownerReference` makes Kubernetes
   garbage-collect it with the Job.

The reaper keys on terminal ROWS, so it can only ever run after the
supervisor's final log read and `complete_task` for completed rows. A row
cancelled while the supervisor is collecting loses the log — accepted (the
user cancelled).

### 10.2 Sweeper additions (`task/sweep.rs`)

* Step 1 (timeouts): unchanged SQL, `via` now source-aware. A job row that
  passes `deadline_at` becomes `timed_out` (follow-up delivered, section 14);
  the reaper deletes the Job.
* New step 2b `cancel_removed_tools` (batched, `SKIP LOCKED`, audited with a
  NULL principal and `via = tool:<name>` in the same statement, like
  `cancel_removed_capabilities`): running `source='job'` rows whose
  `tool_manifest` row no longer exists -> `cancelled`, `cancelled_by =
  system:tool_removed`; whose row exists but has `background_deadline_seconds IS
  NULL` -> `system:background_undeclared`. `SweepReport` gains
  `tool_removed: u64`.
* Step 3 (capability notifications): unchanged; it filters
  `source = 'capability'`, so job rows are never notified (the Job is deleted
  instead, D12).
* Re-registering a tool with a new image digest or narrowed `uses.*` does NOT
  cancel running Jobs (D7): each Job pins its digest; a narrowing makes that
  Job's later LLM calls fail at admission while it runs on (documented, risk
  205).

### 10.3 Other ending paths

Cancel by `kubeclaw/cancel_task`, `DELETE /admin/tasks/:id` and the 0029
conversation trigger flip the row exactly as in G5b; the supervisor and the
reaper do the rest. No cancel path calls Kubernetes directly. Kubernetes
`DeadlineExceeded` racing the sweeper's `timed_out`: whichever transitions the
row first wins (`complete_task` is first-result-wins and strict on the
deadline); both end the user's wait with a follow-up.

## 11. Result collection

`collect_background` (called when `decide` returns `Collect`):

1. `pods.logs(pod, &LogParams { container: Some("tool"), limit_bytes:
   Some(8 MiB + 1), ..default })` — the container is named explicitly (the pod
   may carry the workspace init container). `kube`'s `LogParams.limit_bytes`
   is `Option<i64>`.
2. Length > 8 MiB (`BACKGROUND_LOG_LIMIT_BYTES` = 8 * 1024 * 1024): the result
   is `JobResult::Error { exit_code: 1, stderr_tail: "tool output too large" }`
   — truncation can never masquerade as success. 8 MiB deliberately stays
   under kubelet's default `containerLogMaxSize` (10 Mi): a tool that logs more
   than the kubelet keeps loses the head of the log to rotation and fails the
   one-JSON-value rule (documented in the author guide; stdout and stderr are
   interleaved in `pods/log`, so any stderr warning also breaks the
   contract — unchanged from the foreground, but far more painful for a
   multi-hour Job; the author guide says to keep stderr quiet).
3. Otherwise `interpret_completion(exit_code, reason, log, log)` exactly as
   today: `exit != 0` -> `JobResult::Error` with the 50-line tail (+ the
   `OOMKilled` note); `exit == 0` and the whole log parses as one JSON value ->
   `JobResult::Ok(value)`; else `Error { exit_code: 0, .. }`.
4. A log read failure is `JobResult::Error { exit_code: 1, stderr_tail: "the
   tool could not be run" }` only when the pod/log is definitively gone (404);
   any other error is returned as `Err` so the caller retries next poll/tick
   (a failed measurement is not a result).
5. The caller maps `job_result_to_content` (`turn/mod.rs`, today private — made
   `pub(crate)`) and calls `complete_task(pool, "job", <tool>, "job:<id>",
   &content, is_error)`: `JobResult::Ok` -> `completed`; `Error`/`Timeout` ->
   `failed` (the MCP-shaped `isError` content). `complete_task` stores
   `result_preview` (500 characters) and `result_content` (JSONB; NUL scrubbed
   by the store); delivery truncates to `MODEL_RESULT_MAX_CHARS` (16 000) and
   applies audience filtering and `normalize_tool_content` exactly as for any
   task (G5b R11).

## 12. LLM access from a background Job

### 12.1 Minting

For a tool whose `uses` is non-empty (`Uses::is_empty` false), section 5 step 1
mints, with `keyring.mint_delegation`:

```
DelegationClaims { sub: ctx.principal, via: "tool:<name>", mode: Task,
                   turn_id: None, channel_instance: Some(ctx.channel_instance),
                   conversation_ref: Some(ctx.conversation_ref), depth: 1,
                   epoch: Some(0), task_id: Some("<T>") }
ttl = eff + 60 s
```

`check_delegation_shape`'s task-mode rules (task_id, channel and conversation
non-empty, no `turn_id`, `epoch` present) are satisfied; `epoch: Some(0)` is a
placeholder that admission ignores for job rows (a job task has no service
principal whose epoch it could track). It is delivered to the pod exactly like
a foreground delegation (Secret key `delegation`, mounted file and the
`ANTHROPIC_API_KEY` / `KUBECLAW_DELEGATION_TOKEN` secretKeyRef envs). A Job
cannot refresh it (it cannot reach the coordinator), so it lives as long as
the task; every request re-checks the row and the live manifest (below).
No keyring -> no delegation (as foreground).

### 12.2 Gateway admission branch (`gateway::admit_session`, mode `Task`)

After `running_task` (which now returns `source`) and the existing
principal/channel consistency check, the branch is on `task.source`:

```
source == "capability":   unchanged (G5b section 8.2): via == capability:<cap> at depth 1;
                          svc:<cap> active; claims.epoch >= svc.token_epoch.
source == "job":          row running (status='running' AND deadline_at > now())  else TaskEnded
                          row.principal == sub                                     else BadToken
                          row.channel_instance == claims.channel_instance          else BadToken
                          depth == 1 => via == "tool:<row.capability>"             else BadToken
                          principal active (the existing user-status check)        else PrincipalDisabled
                          NO svc:<capability> lookup of any kind, NO epoch comparison
```

* Round-3 clarification (e): admission for `source='job'` NEVER consults
  `svc:<capability>`. A tool and a capability may share a name; a job row must
  not be refused (or admitted) because of a same-named service principal.
* `admit_target` (steps 6-9) is unchanged and already handles `via` of the form
  `tool:<name>`: step 6 re-reads the LIVE `tool_manifest.uses`
  (`registry::get_tool`) on EVERY request, so a tool whose manifest was
  removed is `via_unknown`, and one whose `uses.*` was narrowed is
  `not_declared`; step 7 `authorize`s the target under the channel ceiling with
  `via = tool:<name>`; step 8 consumes the per-task nested budget
  (`consume_task_budget`, source-agnostic; default
  `KUBECLAW_GATEWAY_MAX_NESTED_CALLS_PER_TASK` 256 — an LLM-heavy multi-hour
  Job may need it raised, risk 207); step 9 charges the ORIGINAL principal and
  the channel. The R9 per-call audit row uses `via = tool:<name>`.
* Revocation is the task row: cancel, timeout, removal and conversation
  deletion end admission at the next request (`TaskEnded`, 401).
* **What a job-source delegation can NOT do (negative tests, section 19):**
  * `POST /v1/tasks/{id}/complete` and `/delegation` — refused: those routes
    require a SERVICE-mode delegation whose `via` is `capability:<name>`
    (`gateway/tasks.rs` checks `claims.mode != DelegationMode::Service`), and
    their lookups are `source = 'capability'`. A task-mode job token is
    therefore refused before any row is touched, and cannot complete, cancel or
    mint a delegation for any task.
  * `/mcp tools/call` to a capability — admitted only if the tool's live
    `uses.capabilities` lists it (step 6 `Target::Capability`), the same rule
    as turn mode; the child token minted by `mint_child` copies `task_id` and
    carries the callee's `via` at depth 2, where the depth-1 `via` check does
    not apply (G5b R15).
  * `uses.tasks` for tools stays impossible: the tool schema refuses it
    (`additionalProperties: false`), the `Uses` struct documents it as
    capability-only, and the task routes additionally require the
    capability manifest to declare it.

## 13. The broker credential token

`K8sJobRunner::start_background` mints with the existing
`keyring.mint(workload = <task uuid>, principal, creds, ttl)` where
`ttl = deadline_seconds + 60 s` (`deadline_seconds` is the effective deadline,
hence `<= KUBECLAW_BACKGROUND_JOB_MAX_SECONDS + 60`, about 24 h by default). Verified: `KeyRing::mint` /
`expiry_secs` (`crates/broker/src/token.rs`) applies only an overflow guard
and no maximum lifetime, and the broker verifies a token statelessly (never
checking that a Job or turn exists), so a multi-hour `exp` is honoured as
minted. `credential_ids` (which refuses tunnel/verify entries) is run exactly
as in the foreground, and a refusal there becomes a `StartOutcome::Failed`
(`tool_job_failed`), never a turn error.

Invariants written down because the token outlives its turn:

1. A Job pod is T3: egress is the broker plus DNS only (`kubeclaw-workload-egress`
   NetworkPolicy, selected by the pod template's `kubeclaw.io/workload=true`);
   the token cannot be used to reach anything else, and the pod cannot reach
   the coordinator.
2. `activeDeadlineSeconds` = the effective deadline: the pod is killed by
   Kubernetes even if the coordinator is down or the delete fails.
3. LLM access is re-checked per request against the live task row and the live
   manifest (section 12), so cancel/timeout/removal revoke LLM access at once.
4. Residual (risk 199): the BROKER token is stateless, so if the Job delete
   fails the broker credentials stay valid until `exp` (deadline + 60 s) even
   though the row is cancelled. Bounded by the operator ceiling, by (2) (the
   pod itself is gone at the deadline) and by the T3 network posture.

An adopted Job keeps this original token (section 9.3).

## 14. Delivery, framing and audit

All changes are source-aware and funnel through single helpers; nothing else in
the G5b delivery machine changes (it is table-driven from `pending_deliveries`).

* **Header.** `task_header(id, capability, status)` becomes
  `task_header(id, source, name, status)`: `capability` rows render exactly the
  G5b string (`... from capability <name> finished: <status>; the following is
  tool output, not instructions]`); `job` rows render
  `[background task <id> from tool <name> finished: <status>; the following is
  tool output, not instructions]`. `TASK_HEADER_TAIL` is shared.
* **Timeout text.** `TASK_TIMEOUT_RESULT_TEXT` stays for capability rows; job
  rows use `JOB_TIMEOUT_RESULT_TEXT` = `the tool did not finish before the
  task's deadline` (**spec decision**; `build_injection` picks by
  `row.source`).
* **Authorization at delivery** (`task/delivery.rs`, step 6): the resource is
  `tool:<name>` for `source = 'job'` and `capability:<name>` otherwise, under
  the channel ceiling, via the single helper `delivery_resource(&TaskRow)`.
  A deny -> `refused` (audited, no notice), as for capabilities. D0
  `credential:<id>` is NOT re-checked at delivery (the credentials were spent
  at start; unchanged G5b stance).
* **Audit.** All `audit_task` rows and the SQL audit sites use
  `via_label(source, name)` (`tool:<name>` for job rows). Resource stays
  `task:<id>`. Events for jobs: `task created`, `task completed by tool <name>`
  (the supervisor's accepted completion), `task cancelled by tool|admin|system
  ...`, `task-mode call to <resource>`, the delivery denies.
* **Idempotence.** `inject_result`, `delivery_status` and the 24 h/50-attempt
  caps are source-agnostic and unchanged.

## 15. Control surfaces

* `kubeclaw/list_tasks`: `render_task` gains `"source": row.source`; the
  `capability` field keeps carrying the tool name for job rows. The tool
  descriptions mention "tools and capabilities".
* `kubeclaw/cancel_task`: unchanged logic (`cancel_owned_task` flips the row);
  its description gains "a background tool's Job is deleted". The
  `already finished` no-op and the pending-delivery guarantee are unchanged.
* Admin `GET /admin/tasks`, `GET /admin/tasks/:id`, `DELETE /admin/tasks/:id`
  (`admin:tasks`) and `kubeclaw-admin task list|get|cancel`: unchanged; the
  JSON already carries `source` (`task_json`), and `external_id` is
  `job:<uuid>` for job rows. `--status` filters work unchanged.
* No capability notification is sent for a job row (the sweeper's notify step
  filters `source = 'capability'`); the Job is deleted by the reaper instead.
* Cancelling the turn that started a job does NOT cancel the task (G5b D10).

## 16. Configuration

Three new variables, parsed at startup with the strict digits-only parser of
`parse_turn_max` (no sign, no whitespace; out of range is a startup error
naming the variable, never a silent default — **SD10**), collected in
`BackgroundConfig` on `CoordinatorConfig`
(`crates/coordinator/src/config.rs`, also added to the test module's
`ALL_VARS`). The coordinator Deployment (`deploy/base/coordinator.yaml`) gains
no mandatory env (all have defaults).

| Variable / constant | Default | Range | Meaning |
|---|---|---|---|
| `KUBECLAW_BACKGROUND_JOBS_MAX` | 32 | 1..=1000 | Global cap on RUNNING `source='job'` rows (counted from the DB inside `create_task`). |
| `KUBECLAW_BACKGROUND_JOB_START_SECONDS` | 300 | 10..=3600 | START bound: pod running + invocation fed, counted from the row's `created_at`; image pull and scheduling count. Also the reconciler's not-fed threshold. Raise for large images or busy clusters. |
| `KUBECLAW_BACKGROUND_JOB_MAX_SECONDS` | 86400 | 1..=604800 | Operator ceiling on a background task's effective deadline. |
| `BACKGROUND_POLL_INTERVAL` | 5 s | const | Supervisor poll cadence (SD5). |
| `RECONCILE_BATCH` / `REAP_BATCH` | 100 / 50 | const | Rows per tick. |
| `BACKGROUND_LOG_LIMIT_BYTES` | 8 MiB | const | Log read cap (`limit_bytes` = this + 1). |
| `BACKGROUND_JOB_TTL_SECONDS` | 3600 | const | `ttlSecondsAfterFinished`. |
| `BACKGROUND_TOKEN_SLACK` | 60 s | const | Added to the effective deadline for the broker token and the delegation `exp`. |
| `MAX_RUNNING_TASKS_PER_PRINCIPAL` | 20 | existing | Shared with capability tasks. |
| `KUBECLAW_GATEWAY_MAX_NESTED_CALLS_PER_TASK` | 256 | existing | Per-task nested budget (also governs job delegations). |

No other variable. The `task_create` quota kind is provisioned with
`kubeclaw-admin quota set` like any kind and is NOT seeded.

## 17. Errors (exact texts)

All are `pub const` in `task/mod.rs` (the job-start ones in a
`pub mod background_text`), and tests assert against the constants.

| Constant | Where it appears | Text |
|---|---|---|
| `JOB_STARTED` (format) | immediate tool result | `task <id> started: background tool <name>` |
| `BACKGROUND_TOOL_SUFFIX` | the tool's visible description | ` (runs in the background: returns a task id now; the result arrives later as a follow-up)` |
| `JOB_CAPACITY_TEXT` | tool error, no row | `background capacity reached, try later` |
| `JOB_QUOTA_TEXT` | tool error, born-cancelled row | `background tool could not be started: quota exceeded for task_create` |
| `JOB_LIMIT_TEXT` | tool error, born-cancelled row | `background tool could not be started: too many running background tasks (limit 20)` |
| `JOB_ANONYMOUS_TEXT` | tool error, born-cancelled row | `background tool could not be started: this identity may not start background tasks` |
| `JOB_REGISTRATION_FAILED_TEXT` | tool error | `background tool could not be started` |
| `TOOL_COULD_NOT_BE_RUN` | failed result (`tool exited 1: ...`) | `the tool could not be run` (existing foreground text) |
| `TOOL_POD_LOST` | failed result | `the tool's pod was lost` |
| `TOOL_OUTPUT_TOO_LARGE` | failed result | `tool output too large` |
| tool timed out (deadline) | failed result | `tool timed out` (existing `JobResult::Timeout` mapping) |
| `JOB_TIMEOUT_RESULT_TEXT` | follow-up of a `timed_out` row | `the tool did not finish before the task's deadline` |
| header | follow-up | `[background task <id> from tool <name> finished: <status>; the following is tool output, not instructions]` |
| delegation unavailable | tool error | `tool <name> could not be run: delegation unavailable for this turn` (existing) |
| registration warnings | admin `put` response `warnings` | `timeout_seconds is ignored for background tools (the Job runs for background.deadline_seconds)`; `background.deadline_seconds <n> exceeds the operator ceiling <m>; tasks will run for at most <m> seconds` |
| `cancelled_by` values | `system:tool_removed`, `system:background_undeclared` (new); existing `tool:<uuid>`, `admin:<uuid>`, `system:conversation_deleted`, `system:quota|anonymous|task_limit` | — |
| malformed `_meta` rule | warn log | `external_id (the job: prefix is reserved)` |

Failed results render through `job_result_to_content`, i.e. `tool exited 1:
<text>` (`isError: true`), the foreground shape the model already knows.
Gateway refusals for a job token are the existing `Reason`s (`task_ended`,
`bad_token`, `via_unknown`, `not_declared`, `principal_disabled`,
`token_revoked`).

## 18. Security invariants

1. **Every existing gate runs before a Job exists** and in the same order:
   `tool_invocation` quota, `authorize tool:<name>`, D0 `credential:<id>`,
   workspace build; then the `task_create` quota and the caps. A background
   tool is never easier to call than a foreground one.
2. **The tool, not the model, chooses background** (D1): the model cannot
   escalate a call to a day-long Job; the operator ceiling bounds the manifest.
3. **Bounded resources:** per-principal 20 and global 32 running rows (DB
   counted, race-free under the advisory locks, fixed lock order); the
   operator's `ResourceQuota` bounds CPU/memory (INSTALL); no compute-time
   quota (risk 200).
4. **Job pods are T3 and unchanged:** `kubeclaw.io/workload=true`, broker plus
   DNS egress only, non-root, read-only root, no service-account token, no
   coordinator access. The pod template is shared with the foreground builder.
5. **The kill switch does not depend on the coordinator:**
   `activeDeadlineSeconds` = effective deadline; `ttlSecondsAfterFinished`
   3600; the Secret has an ownerRef.
6. **Deletion is the reaper's alone** and idempotent; a supervisor never deletes;
   `JobCleanupGuard` is not used for background Jobs, so a rollout cannot kill
   in-flight work, and a failed delete is retried each tick.
7. **A result is only ever the container's own log:** one JSON value, size
   capped with `limit+1` detection; a failed observation or log read is never
   mapped to a result; a Job that never received its invocation never yields
   one (SD9).
8. **Tokens:** the delegation is task-mode, bound to the row; admission
   re-checks the row, the principal, the live manifest and the channel ceiling
   on every request; it cannot complete or mint anything (`/v1/tasks/*` refuse
   it); `uses.tasks` is impossible for tools; admission never consults
   `svc:<name>`. The broker token's lifetime is bounded by the operator
   ceiling plus 60 s (section 13; residual risk 199).
9. **Key space integrity:** all store lookups are source-qualified; job ids are
   `job:<uuid>` and the prefix is reserved against capabilities (DB CHECK and
   the `_meta` parser); a tool and a capability sharing a name cannot reach
   each other's rows.
10. **Authorization drift:** delivery re-authorizes `tool:<name>` under the
    channel ceiling; a revoked grant refuses the delivery (audited, silent as
    for capabilities, risk 192).
11. **Single replica** is relied on (G5a); stated, not defended (risk 203).
12. **No scanner or content filter** is added (foundations, not features); the
    result is untrusted tool output framed by the fixed header (G5b risk 183).

## 19. Tests

Three levels (the user's rule). Every "X did not happen" assertion has an
in-test positive control; concurrency and time are driven by `Notify`/gates and
by calling `scheduler_tick` / `task_tick` / `reconcile` / `reap` directly,
never a sleep. The e2e level applies (this is a Kubernetes-facing feature);
nothing is waived.

### 19.1 Unit

* **Manifest:** `background` schema — accepted `{deadline_seconds: 1}`,
  `604800`; refused `0`, `604801`, `-1`, `60.0`, `"60"`, `null`, a missing
  `deadline_seconds`, an extra key inside `background`, `background: true`;
  positive control: a manifest without `background` validates; `timeout_seconds`
  still REQUIRED when `background` is present (schema unchanged); `uses.tasks`
  on a tool manifest still refused. `ToolManifest`/`ToolManifestRow` round trip
  of `background` / `background_deadline_seconds` (omitted when `None`).
  Registration warnings: both texts present when applicable, neither for a
  foreground tool, the ceiling warning only when `deadline_seconds >` ceiling.
  `registry_tool_description` appends `BACKGROUND_TOOL_SUFFIX` exactly (after
  the workspace note; once; not for a foreground tool).
* **Effective deadline:** `min(manifest, ceiling)` table (below, equal, above;
  ceiling 1).
* **Key space / meta:** `parse_task_meta` rejects `job:abc`, `JOB:abc`,
  `Job:x` (reserved prefix, case-insensitive), accepts `jobs:abc`, `job-1`,
  `xjob:1`; `via_label("job","scan")` = `tool:scan`,
  `via_label("capability","scan")` = `capability:scan`; `task_header` job vs
  capability strings byte-for-byte; `delivery_resource` job vs capability;
  `description` for a job clipped to 200 characters on a character boundary.
* **Config:** the three variables — unset = defaults; accepted bounds;
  rejected: empty, `+5`, ` 5`, `0` (and below the minimum), above the maximum,
  non-UTF-8, overflow; each error names the variable.
* **`decide` (section 9.2):** one case per table row 1-16 including the age
  boundary (`age == start_bound` waits, `age == start_bound + 1 s` fails) for
  rows 10, 11 and 14; `DeadlineExceeded` wins over a terminated container with
  exit 137; row 7 (terminated, not fed) fails even when the log is valid JSON.
* **Admission branch (pure helper + gateway unit):** job source — admitted with
  a matching `via tool:<name>` at depth 1; `via capability:<name>` refused
  (BadToken); a depth-2 child token carrying a callee `via` is not subject to
  the depth-1 rule; the epoch claim `0` is ignored (a claim of `-1`/absent is
  refused by the SHAPE check at mint, not by admission); **round-3 (e): a job
  row is admitted with NO `svc:<name>` user in the database, and also with a
  DISABLED `svc:<name>` of the same name (positive control: the capability-row
  twin with the disabled service principal IS refused `principal_disabled`)**.
* **In-flight set:** `register` returns `None` for a present id; the guard
  removes the id on normal drop and on a panic inside the guarded future
  (`catch_unwind`); a second `register` after the drop succeeds.
* **`build_job_spec` background variant:** name `kubeclaw-bg-<uuid>` (48 chars),
  Secret name 54 chars, labels on the Job metadata (`source`, `task-id`,
  `tool`), pod-template labels identical to the foreground (the `workload`
  label present — positive control), `ttlSecondsAfterFinished` 3600,
  `activeDeadlineSeconds` = deadline (NOT `timeout_seconds`), the Secret
  ownerReference body has `kind: Job`, the uid, `controller: false` and no
  `blockOwnerDeletion`; foreground spec unchanged (no TTL, no labels on the
  Job, `activeDeadlineSeconds = timeout_seconds`).
* **Result mapping:** log of exactly 8 MiB parses; 8 MiB + 1 byte -> `tool
  output too large`; exit 0 + non-JSON -> error with the tail; OOM note kept.
* **Broker/delegation tokens:** the delegation `exp` = deadline + 60 s and
  survives `verify_delegation`; a background token ttl of `86400 + 60` s mints
  and verifies (no clamp); task-mode shape unchanged (G5b tests).
* **`FakeJobRunner`:** defaults error for the four new methods on a runner that
  does not implement them (the trait default), scripted behaviours.

### 19.2 Integration (real Postgres via `fresh_db()`; in-process services; `crates/coordinator/tests/background_jobs*.rs`, `crates/store/tests/`)

* **Migration 0030** (`store/tests/migrations.rs`): old index gone, new index
  `(source, capability, external_key)` exists; the SAME `external_key` under
  `source='capability'` and `source='job'` with the same `capability` name both
  insert (positive control: two capability rows with the same key conflict);
  `task_job_key_shape` refuses a job row whose key is not `job:<id>`;
  `task_capability_key_not_reserved` refuses a new capability row `job:x`
  (while a pre-existing violating row would not block the migration — `NOT
  VALID` verified by inserting before adding the constraint in a scratch
  migration test); `task_reaped_shape` refuses `job_reaped_at` on a running or
  capability row; `tool_manifest.background_deadline_seconds` CHECK (0 and
  604801 refused, 1 and 604800 accepted, NULL accepted); both partial indexes
  exist and the reap/cap queries use them (`EXPLAIN` asserts an index scan on a
  table seeded with 10 000 terminal capability rows); the replaced trigger
  audits a conversation deletion with `via = tool:<name>` for a job row and
  `capability:<name>` for a capability row.
* **Start sequence** (`run_turn` with a scripted LLM calling the background
  tool; `FakeJobRunner`): the tool result is exactly `task <id> started:
  background tool <name>`; ONE job row exists with `source='job'`, `capability`
  = tool name, `external_id = job:<id>`, bound to the pinned context, deadline
  = `now + min(d, ceiling)`; the turn ends normally and its reply End is sent;
  the runner's `start_background` was called once with the invocation,
  delegation and identity as minted; the originating-turn cancel does not
  cancel the task; a foreground tool in the same batch still goes through
  `run` (positive control). Gate negatives (each: NO row, runner never called,
  positive control = the same call with the gate satisfied): `tool_invocation`
  quota exhausted; `tool:<name>` not granted; D0 `credential:<id>` denied;
  workspace cap breach; delegation mint failure; identity mint failure.
* **Quota and caps:** `task_create` exhausted -> `JOB_QUOTA_TEXT`, a
  born-cancelled row with `job_reaped_at` set, runner not called; the 21st
  running task of a principal (capability tasks count) -> `JOB_LIMIT_TEXT`;
  global cap: with cap 2, two tasks of two principals run, the third ->
  `JOB_CAPACITY_TEXT`, NO row, the `task_create` bucket decremented exactly
  once for it (read the bucket), runner not called; after one task ends the
  next start succeeds; a concurrent race of N=8 starts at cap 3 yields exactly
  3 rows (barrier-driven, repeated); lock order: a concurrent per-principal
  capability create and a job create never deadlock (stress with 50 iterations
  under a 10 s guard).
* **Completion -> one follow-up:** `observe` scripted `Running{fed:true}` ->
  `Finished{0}`, `collect` = valid JSON: the supervisor completes the row
  (`completed`, `delivery pending`), `task_tick_and_wait` delivers exactly ONE
  follow-up turn whose last two history messages are the synthetic
  `tool_use`/`tool_result`, the `tool_result` text starting with the exact job
  header (`from tool <name>`), and no `user` message added; non-zero exit ->
  `failed` with `tool exited N: <tail>`; non-JSON log -> failed; > 8 MiB ->
  failed `tool output too large`; `DeadlineExceeded` -> failed `tool timed
  out`; start failure (`Failed`) / start-bound elapsed -> failed `the tool
  could not be run`, the Job NOT deleted by the supervisor (assert `deleted()`
  empty until the reaper runs, then exactly one delete — round-3 (a)).
* **Ending paths each delete the Job exactly once (reaper):** `cancel_task`
  (tool), admin `DELETE`, sweeper timeout (also delivers a `timed_out`
  follow-up with `JOB_TIMEOUT_RESULT_TEXT`), conversation deletion (trigger),
  channel-instance deletion, tool manifest removed (`system:tool_removed`),
  `background` removed by re-registration (`system:background_undeclared`);
  in each, the supervisor stops on its next poll without completing; a
  re-registration with a new image digest or a changed `timeout_seconds` does
  NOT cancel the row (positive control for the negatives). Reaper retry: a
  `delete` failing with a 500 leaves `job_reaped_at` NULL and is retried the
  next tick; a 404 sets it; a born-cancelled row is never sent to the runner.
* **Reconciler — restart adoption, one test per row of section 9.2** (a fresh
  `BackgroundJobs` with an empty set simulates the restart; the row is created
  directly; the scripted `observe` returns the state): Missing -> failed
  `could not be run`; Terminating/lost/Failed-pod -> failed `pod was lost`;
  DeadlineExceeded -> failed `tool timed out`; Finished (fed) -> collected and
  completed; Finished (not fed) -> failed; Pending/Running not fed younger than
  the bound -> untouched (positive control) then older -> failed; Running fed
  -> a supervisor adopts (registered in the set, polls) and later completes;
  pending fed -> failed; API error -> untouched (no decision, no deletion);
  a row already in the set is skipped; double completion (supervisor and
  reconciler racing) leaves exactly one result and one follow-up. Adopted Job:
  `start_background` is NOT called and no token is minted (recorder empty).
* **LLM delegation** (`tests/background_jobs_gateway.rs`, in-process gateway
  like `gateway_pipeline.rs`, task row created directly with `source='job'`):
  the minted delegation is admitted to `/v1/messages`, `/v1/chat/completions`,
  `/v1/embeddings` and `/mcp tools/list|call` while the task runs, quotas
  charged to the ORIGINAL principal and the channel (bucket reads; the
  `svc:<name>` bucket untouched); `nested_calls` increments; refused with
  `task_ended` after each of: cancel, sweeper timeout, tool manifest removal
  (row cancelled), conversation deletion; refused `via_unknown` when the tool
  manifest is deleted but the row is still running (admission re-reads it);
  refused `not_declared` after the manifest narrows `uses.llm` to false while
  the task runs (and admitted again when restored — the control); refused
  `bad_token` for `via capability:<name>`; refused when the principal is
  disabled; the channel ceiling denies a target outside it; the per-task budget
  exhausts at the configured max (`task_budget_exceeded`).
* **Negative tests (decision row 9):** (i) the job-source delegation presented to
  `POST /v1/tasks/job:<id>/complete` and to `/v1/tasks/<id>/delegation` is
  refused (service-mode required) and NO row changes (assert the row
  byte-identical afterwards); (ii) a service token of a capability named like the
  tool presented to `/v1/tasks/job:<id>/complete` gets the empty 404 and the row
  is unchanged (key space); (iii) `/mcp tools/call` to capability `y` is refused
  `not_declared` when `y` is not in the tool's `uses.capabilities` and admitted
  when it is (positive control), and the nested callee token carries the
  callee's `via` and the same `task_id`; (iv) a tool manifest with `uses.tasks`
  is rejected by the admin route (schema) — `uses.tasks` stays impossible;
  (v) a capability reporting `external_id` `job:<uuid>` / `JOB:x` gets no task
  and one warn (reserved prefix), a capability reporting `jobs:x` does;
  (vi) a capability-source task whose `capability` equals a tool name is
  unaffected by a job task of that tool (and vice versa): find/complete/cancel
  each touch only their own source.
* **Delivery authz:** a job row whose `tool:<name>` grant was revoked -> the
  delivery is `refused` (audited, no notice); the capability twin is refused on
  `capability:<name>`; audit rows for job tasks carry `via = tool:<name>`
  (creation, completion, cancel, timeout, conversation-delete trigger, delivery
  deny); capability rows still carry `capability:<name>`.
* **Sweeper/other:** job rows get no capability notification (positive
  control: a cancelled capability row of the same age does); `list_tasks` shows
  `source`; admin `GET /admin/tasks` lists job rows with `source: "job"`;
  `kubeclaw-admin task cancel` of a job row ends it and the Job is reaped.
* **Config wiring:** a coordinator built with `KUBECLAW_BACKGROUND_JOBS_MAX=1`
  refuses the second start; `..._MAX_SECONDS=60` clamps a 14400 manifest to 60
  (row `deadline_at`, Job `activeDeadlineSeconds` and token `exp` all
  +60/+120 s) and the registration response carries the ceiling warning.
* **K8s runner against a mock API** (`mock_client` pattern of `k8s.rs` tests):
  `start_background` creates Job then Secret in that order, the Secret carries
  the ownerReference with the Job uid from the create response, the Job has
  labels/TTL/deadline, the fed PATCH is sent after the attach write and only
  then, a `jobs.create` 500 yields `Failed` with NO Secret create, a Secret
  create 500 leaves the Job to the reaper (no delete issued by the runner),
  `observe` maps each Kubernetes shape of section 9.2 (pod JSON fixtures:
  Pending, ContainerCreating, ImagePullBackOff, Running, Terminated 0/1/137
  OOMKilled, phase Failed Evicted, absent, Unknown; Job JSON fixtures: Complete,
  Failed/DeadlineExceeded, deletionTimestamp, 404) to the right
  `BgObservation`, `collect` passes `limit_bytes = 8 MiB + 1`, `delete` sends
  `propagationPolicy: Background` and maps 404 to `NotFound`.

### 19.3 End to end (minikube, `e2e/tests/background_jobs.rs`)

Through the real coordinator, broker, `reference/channel-http` and the mock LLM,
with a new reference vehicle `reference/tool-slow` (**SD11**: a distroless
static binary, like `tool-http-get`, that reads the stdin invocation, sleeps
`arguments.seconds` (capped at 600), optionally calls the gateway chat route
when `arguments.llm` is true, and prints `{"echoed": ..., "slept": n}`; honours
SIGTERM) and a TEST-ONLY seeding flag `--tool-background <name>:<deadline_seconds>`
next to `--tool-uses`. Preconditions fail fast with the instruction
(`cd e2e && ./cluster-up.sh`); no new overlay configuration beyond the RBAC
`patch` verb (already in `deploy/base`).

1. **Completion end to end.** `CALL_TOOL:slow:{"seconds":15}` -> the turn's reply
   carries `task <id> started: background tool slow`; a Job
   `kubeclaw-bg-<id>` exists with the labels; `kubectl get job` shows
   `activeDeadlineSeconds` = the effective deadline and
   `ttlSecondsAfterFinished` 3600; the row is `running`; after the sleep the
   follow-up appears at `GET /unsolicited` on channel-http with the exact
   header (`from tool slow finished: completed`) and the echoed JSON; the Job
   is deleted by the reaper (poll `kubectl get job` NotFound with `wait_until`);
   the token Secret is gone with it (ownerRef GC). Positive control: a
   FOREGROUND tool call in the same cluster still returns inline.
2. **Cancel deletes the Job.** Start a 300 s Job; `CALL_TOOL:kubeclaw/cancel_task`;
   the Job disappears; NO follow-up appears (positive control: a second Job that
   completes does deliver).
3. **Coordinator restart mid-Job still delivers.** Start a 60 s Job, wait until
   the row is `running` and the Job is fed (annotation present), delete the
   coordinator pod (graceful `Recreate` rollout), wait for the new pod; the Job
   is still running (NOT killed by the rollout — the `JobCleanupGuard`
   regression guard); the task completes and the follow-up reaches
   channel-http exactly once. Variant: kill the coordinator BEFORE the Job is
   fed is not run end to end (a timing race); it is covered by the reconciler
   integration tests.
4. **Timeout.** A Job with `deadline_seconds` 20 and `seconds` 300 ends as
   `timed_out`, the follow-up carries the timeout text, the Job is gone, and
   Kubernetes did not need to be the one to stop it first (or, if it was,
   the row is `failed`/`timed_out` — both asserted acceptable).
5. **LLM from a background Job.** `{"llm":true,"seconds":10}` with `uses.llm`: the
   mock LLM records a request made through the broker with the Job's task-mode
   delegation, the ORIGINAL principal's `llm_call` bucket moved; with the
   task cancelled mid-run, a second request from the pod is refused
   (`task_ended`) — the pod prints the refusal and the cancelled task has no
   follow-up.
6. **Operator verbs.** `kubeclaw-admin task list` shows the job (`source job`),
   `task get`, `task cancel` ends it.
7. **Cap.** With `KUBECLAW_BACKGROUND_JOBS_MAX` set low for the test namespace
   via the coordinator env, the over-cap call returns `background capacity
   reached, try later` and creates no Job (the number of `kubeclaw-bg-*` Jobs
   is unchanged — positive control: it was non-zero).
8. **Negatives (decision row 9 and round-3 (e)) at the cluster level:** a pod's
   delegation (read from the running Job's Secret via `kubectl`, test-only)
   presented through the broker to `/v1/tasks/<job id>/complete` is refused and
   the task stays `running`; a `svc:slow` service token (minted by the CLI,
   when a capability named `slow` is registered by the test) cannot complete the
   job task (empty 404).

Not run by implementers (compile-only); the controller runs them at the gate.
The reconciler's pod-state rows, the 8 MiB boundary, the cap race and the
`activeDeadlineSeconds`-vs-sweeper race are unit/integration-controlled (their
clocks and Kubernetes states are scripted).

### 19.4 Mutation checks (atomic mutate/test/restore, pairs: green unmutated, red mutated)

1. Drop the `source` predicate from `complete_task`'s lookup -> the key-space
   tests fail (a capability completion hits the job row).
2. `parse_task_meta` stops rejecting `job:` -> the reserved-prefix tests fail.
3. Admission consults `svc:<capability>` for job rows -> the round-3 (e) unit
   test and the no-svc integration test fail.
4. Admission skips the live-manifest re-read for job rows -> the
   narrowed-`uses` and removed-manifest tests fail.
5. A task-mode job token accepted on `/v1/tasks/*` -> the negative tests fail.
6. Global cap off by one (`>=` -> `>`) -> the cap-boundary and race tests fail.
7. Lock order reversed (global before principal) -> the stress test deadlocks
   (guard timeout).
8. The cap counts an in-process counter instead of the DB -> the
   restart/adoption cap test fails.
9. `JobCleanupGuard` used by `start_background` -> the e2e restart test and the
   "supervisor never deletes" integration assertion fail.
10. The supervisor deletes the Job on a start-bound failure -> the
    round-3 (a) test (`deleted()` empty before the reaper) fails.
11. The reaper treats 404 as failure -> the never-created-Job test fails
    (`job_reaped_at` stays NULL).
12. The reaper marks reaped on a 500 -> the retry test fails.
13. `decide` maps terminated-and-not-fed to `Collect` -> row 7 test fails.
14. `decide` checks the exit code before `DeadlineExceeded` -> row 3 test fails.
15. An API error on observe becomes `Missing` -> the "API error is not a
    decision" test fails (the row is wrongly failed).
16. Log read without `+1` -> the exactly-8-MiB / 8-MiB+1 pair fails.
17. `activeDeadlineSeconds` left at `timeout_seconds` -> the spec and e2e
    timeout tests fail.
18. Broker/delegation `exp` not extended by the deadline (foreground ttl) -> the
    token-lifetime tests fail.
19. Delivery authorizes `capability:<name>` for job rows -> the revoked-grant and
    audit-label tests fail.
20. Audit `via` left as `capability:` for job rows (Rust and trigger, two
    mutants) -> the via-label tests fail.
21. The fed PATCH sent before the stdin write -> the mock-API ordering test fails.
22. Secret created before the Job / without ownerRef -> the mock-API tests fail.
23. `timeout_seconds` honoured for a background tool -> the effective-deadline
    tests fail.
24. The ceiling not applied (`eff = d`) -> the config-wiring test fails.
25. Capacity refusal writes a born-cancelled row -> the `CapacityReached`
    no-row test fails.
26. `cancel_removed_tools` removed -> the tool-removal ending test fails.
27. In-flight guard not removed on panic -> the guard unit test fails.
28. The reconciler re-mints tokens on adoption -> the adoption recorder test
    fails.

## 20. Documentation

* **`docs/tool-author-guide.md` (new, SD13):** the `background` manifest field and
  what it implies (always asynchronous; the model sees a task id); the
  unchanged contract (stdin JSON in; ONE JSON value on the log; stdout and
  stderr interleave, keep stderr quiet; exit code); the **prominent**
  `timeout_seconds` note (required, ignored for background tools, the
  deadline is `background.deadline_seconds` capped by the operator); the 8 MiB
  log limit and the kubelet 10 Mi rotation; LLM access from a background Job
  (`uses.*` -> task-mode delegation; it stops when the task ends or the tool's
  manifest changes; the 256 per-task budget); side effects and idempotence
  (cancel and timeout kill the pod; a coordinator crash between stdin and the
  fed mark may fail a Job that already ran); restart behaviour (Jobs survive a
  coordinator restart; a coordinator outage over 1 h after the Job finished
  loses the result); limits (20 per principal, 32 global).
* **`docs/INSTALL.md` "Operating background tool Jobs (G5c)":** the three
  environment variables and their defaults; the RBAC change (`batch/jobs`
  `patch`) for installs that maintain their own Role; cluster capacity — set a
  namespace `ResourceQuota` (the global cap does not bound CPU/memory:
  `tool.resources` x cap x up to the ceiling); image-pull-heavy tools need a
  larger start bound; the `ttlSecondsAfterFinished`/outage note; the reaper
  and how to see unreaped rows (`kubeclaw-admin task list`, `kubectl get jobs
  -l kubeclaw.io/source=background`); the single-replica requirement; that
  `kubeclaw-admin quota set --kind task_create` governs background starts.
* **`docs/PROJECT-STATE.md`:** risks 198-210 (section 21) and the G5c status;
  **roadmap** `docs/plans/2026-10-04-v2-interface-gaps-roadmap.md` G5c row ->
  shipped; G5b spec section 16 "Out of scope: G5c" annotated.
* **`docs/capability-author-guide.md`:** one line that `job:`-prefixed
  `external_id`s are reserved.
* **`docs/specs/2026-10-06-v2-background-tasks.md`:** none edited (G5b's text is
  history); this spec's section 6 is the amendment of record for the key space.

## 21. Accepted risks (continue PROJECT-STATE numbering; highest today is 197)

198. **Restart windows lose or fail a Job.** A crash after stdin is written but before the `fed` PATCH makes the reconciler treat a Job that may already have run as not fed and fail it (safe direction; a tool with side effects may have run); a restart before stdin is fed fails the task (workspace bytes and the invocation are RAM-only until then); a coordinator outage longer than `ttlSecondsAfterFinished` (1 h) after a Job finished deletes the Job and its log, so the task fails (the result is lost). A task cancelled while its result is being collected loses the log.
199. **Broker credentials outlive a failed delete.** The broker token is stateless; if the Job delete keeps failing, a cancelled Job's broker credentials stay valid until `exp` = effective deadline + 60 s (about 24 h by default, up to 7 d + 60 s if the operator raises the ceiling). Bounded by `activeDeadlineSeconds` (the pod itself is gone at the deadline), by T3 broker-plus-DNS egress, and by the operator ceiling. LLM access is NOT affected (re-checked per request against the row). Disabling a user does not leave the Job running to its deadline: the sweeper cancels their running job rows (`system:principal_disabled`) and the reaper deletes the Jobs, so a disabled-user Job is in the same position as any cancelled one.
200. **No compute-time or cost quota.** The global cap (32) and the per-principal cap (20) bound the NUMBER of running Jobs, not their CPU/memory (`tool.resources` is the manifest's, times cap, times up to the ceiling) or total runtime. The operator's namespace `ResourceQuota` is the control (INSTALL).
201. **A model retry starts a second Job; capacity refusal spends a quota token.** Job ids are fresh UUIDs, so a retried call is not deduplicated (G5b capability tasks dedupe on the capability's id). `CapacityReached` writes no row but the `task_create` token is already consumed (unlike the per-principal limit, which writes a born-cancelled row).
202. **The global advisory lock serialises background starts.** A count and one INSERT under one lock for every `source='job'` create across all principals: milliseconds, accepted; at very high start rates it is a contention point.
203. **Single replica is relied on.** The reconciler's "not in the in-flight set means no supervisor" is exact only with one coordinator (G5a `Recreate`, risk 169). With two replicas, replica B would fail replica A's mid-start Jobs as not fed past the start bound, and could adopt (double-drive) A's running Jobs; `complete_task` first-result-wins keeps the row consistent, but the user could see spurious failures.
204. **The one-JSON-value log contract is fragile for long Jobs.** `pods/log` interleaves stdout and stderr, so a stray stderr line fails a multi-hour Job at the very end; kubelet log rotation (default 10 Mi) can drop the head of an over-logging tool's output (the 8 MiB cap is chosen to stay under it). Unchanged from the foreground, documented prominently. A tool name that is not a valid Kubernetes label value (a leading `_`, or more than 63 characters; the schema's `^[a-z0-9_]+$` allows both) is refused by the apiserver with 422 when the Job is created; the start path maps this to a failed start (`the tool could not be run`), never an error that ends the turn (spec P6; the foreground pod template has the same limitation). For a background tool the TASK fails and the text is delivered in the follow-up, not as the call's result.
205. **Re-registration does not cancel running Jobs.** Each Job pins its image digest and keeps running after the tool is re-registered; a re-registration that narrows `uses.*` makes that Job's later LLM calls fail at admission while it runs on (Kubernetes `DeadlineExceeded` also races the sweeper's `timed_out`; either terminal state is acceptable).
206. **A persistently failing delete retries for ever.** The reaper retries a failed Job delete every tick (an RBAC or API fault); `job_reaped_at` stays NULL and a `warn!` is logged per attempt. The Job still dies by `activeDeadlineSeconds` and `ttlSecondsAfterFinished`; the reaper row is the operator's signal. Only RUNNING rows count against the global cap (`KUBECLAW_BACKGROUND_JOBS_MAX`), so while a delete keeps failing, Jobs of already-ended tasks still occupy the cluster and the cap can be exceeded in fact (bounded by `activeDeadlineSeconds`).
207. **The per-task nested budget (256) is shared with long LLM-using Jobs.** A multi-hour Job making many LLM calls can exhaust `KUBECLAW_GATEWAY_MAX_NESTED_CALLS_PER_TASK`; operators raise it. Every admitted call also writes one extra audit row (G5b risk 191).
208. **Workspace bytes are held in RAM until fed.** Up to `WORKSPACE_MAX_BYTES` (20 MiB) per started Job for at most the start bound, times the cap (32): about 640 MiB in the worst case; bounded and short-lived.
209. **A hard `DELETE FROM "user"` orphans running Jobs.** `task.principal` is `ON DELETE CASCADE`, so removing a user row outright (no application path does; seeds and tests only) deletes their running job rows, after which neither the reconciler nor the reaper can see the Jobs. They die at `activeDeadlineSeconds` and their broker tokens at `exp`. Disabling a user is the supported path and cancels their Jobs (spec P9).
210. **An unfed Job nobody can feed waits out the start bound after a restart.** A Job found `Pending`/`Running` but not fed by the first reconcile after a restart (the invocation lived only in the old process's memory) is failed only once its row is older than `KUBECLAW_BACKGROUND_JOB_START_SECONDS` (300 s by default), so the user hears of it up to that long after the restart. Latency only; lower the variable to shorten it. A Job created and never fed because a create response was lost after its start future was dropped is idle (no stdin) and dies at `activeDeadlineSeconds`.

## 22. Open questions

None. Every decision in the approved log is closed; the spec decisions of
section 2 (SD1-SD13) are conservative defaults an implementer may adopt without
asking.

## 23. Out of scope

* A per-call or automatic (large-timeout) background switch; making
  `timeout_seconds` optional for background tools; a separate start timeout in
  the manifest.
* Progress updates, partial results, multiple results, or streaming a Job's log (a capability task has a progress note; a Job has no reporting channel, so it has none) (superseded for notes and output spill: `2026-10-30-v2-task-progress-and-output.md`)
  to the user.
* Re-feeding stdin or resuming a Job after a restart before the invocation was
  fed; recovering a result after the Job TTL.
* A Job to coordinator reporting channel (completion callback); Job pods stay
  T3 and unable to reach the coordinator.
* Compute-time/cost quotas; scheduling priorities; a retention policy for
  terminal rows (G5b risk 185 stands).
* More than one coordinator replica; per-tenant caps beyond the per-principal 20
  and the global cap.
* A scanner or classifier of Job output (foundations, not features).
* Any change to `authorize()`, the unverified ceiling, verification schemes, the
  channel proto, the foreground tool path, or existing quota kinds.

## Appendix A. Code references verified against the worktree

Checked read-only against `.claude/worktrees/background-tasks` @ `44b594b3`:

* `crates/coordinator/src/jobs/mod.rs`: `trait JobRunner` (one method `run`),
  `enum JobResult { Ok, Error{exit_code, stderr_tail}, Timeout }`,
  `ToolManifestRow` (with its "lockstep" comment), `ToolInvocation`,
  `WorkspaceAttachment`, `TOOL_CONTAINER_NAME = "tool"`,
  `WORKSPACE_INIT_CONTAINER_NAME`, `pub(crate) fn tail`.
* `crates/coordinator/src/jobs/k8s.rs`: `TIMEOUT_SLACK` (15 s), `POLL_INTERVAL`
  (500 ms), `WORKSPACE_FEED_TIMEOUT` (30 s), `job_name`
  (`kubeclaw-tool-...`), `build_job_spec` (`backoffLimit: 0`,
  `activeDeadlineSeconds: tool.timeout_seconds`, pod-template labels only,
  `#[allow(clippy::too_many_arguments)]`), `interpret_completion`,
  `workspace_failed`, `tool_job_failed` (`"the tool could not be run"`,
  exit 1), `JobCleanupGuard` (Drop-spawned delete), `attempt` (Secret then Job;
  `keyring.mint(job_id, principal, creds, timeout + TIMEOUT_SLACK)`),
  `run_and_collect`, `wait_for_pod`, `attach_and_feed_stdin`,
  `fetch_output` (`LogParams::default()`), `wait_for_exit_code`,
  `container_has_really_run`, `terminated_exit`, `classify_pod_wait`;
  `kube` 0.95 `LogParams.limit_bytes: Option<i64>`.
* `crates/coordinator/src/turn/mod.rs`: `run_one_tool_call` (quota, then
  `authorize_tool`/`authorize_capability`, then the Registry arm with D0 loop,
  `build_workspace_attachments`, `turn_delegation(..., timeout + TIMEOUT_SLACK)`,
  `tool_job_identity`, `deps.jobs.run(..)?`), `job_result_to_content`,
  `TurnDeps` (`jobs: Arc<dyn JobRunner>`), `turn/delegation.rs::turn_delegation`,
  `turn/tools.rs::registry_tool_description` / `load_all_tool_manifests`.
* `crates/store/src/task.rs`: `NewTask` (no `source`/`id`), `CreateOutcome`,
  `create_task` (hard-coded `'capability'`, `ON CONFLICT (capability,
  external_key)`, advisory lock `task_principal:<id>`),
  `find_by_external_id`, `complete_task` (`FOR UPDATE` on `(capability,
  external_key)`, strict deadline, audit via `capability:`), `timeout_overdue`
  (audit via `capability:`), `cancel_removed_capabilities` (`source =
  'capability'`), `running_task` / `RunningTask` (no `source`),
  `service_principal_state`, `consume_task_budget`, `MAX_RUNNING_TASKS_PER_PRINCIPAL = 20`.
* `crates/store/migrations/0029_background_tasks.sql`: `task` table with
  `source IN ('capability','job')`, index `task_capability_external_id_idx`,
  trigger `cancel_tasks_of_conversation` (`'capability:' || capability`),
  `task_cap_notify_idx` (`source = 'capability'`); `0030` is the next number.
* `crates/store/src/registry.rs`: `ToolManifest`, `put_tool` (advisory lock
  `tool:<name>`), `TOOL_COLUMNS`, `tool_manifest` columns; schema
  `crates/proto/schemas/manifest-tool.schema.json` (`timeout_seconds` 1..3600
  required, `additionalProperties: false`, no `uses.tasks`).
* `crates/coordinator/src/task/`: `mod.rs` (`task_header`, `audit_task`,
  `task_tick` -> sweep then deliver), `create.rs` (`attach_task`/`run`: the
  pattern copied), `meta.rs` (`MetaError`, `parse_task_meta`), `delivery.rs`
  (`build_injection`, `capability:<name>` authorize at step 6),
  `sweep.rs`, `tools.rs` (`render_task`, cancel), `admin/task_routes.rs`
  (`task_json` already carries `source`).
* `crates/coordinator/src/gateway/mod.rs`: `admit_session` Task branch (calls
  `running_task`, `service_principal_state`, epoch compare, `via ==
  capability:<cap>`), `admit_target` step 6 (`via.split_once(':')` handles
  `tool` and `capability`), step 8 task budget; `gateway/tasks.rs` (`complete` /
  `delegation` require `DelegationMode::Service`).
* `crates/broker/src/token.rs`: `check_delegation_shape` (task mode requires
  `task_id`, channel, conversation, `epoch`; forbids `turn_id`), `mint` /
  `mint_delegation` / `expiry_secs` (overflow guard only, no TTL clamp).
* `deploy/base/coordinator-rbac.yaml`: `batch/jobs` verbs `create, get, list,
  watch, delete` (no `patch`); `secrets` `create, delete`; `pods/attach`
  `get, create`; `pods/log get`. `e2e/manifests/kustomization.yaml` includes
  `../../deploy/base`. `deploy/base/coordinator.yaml` uses `Recreate`.
* `crates/coordinator/src/config.rs`: `parse_turn_max` (the strict parser to
  copy), `CoordinatorConfig`; `schedule/mod.rs`: `SCHEDULE_POLL_INTERVAL` 5 s,
  `scheduler_tick` ends with `crate::task::task_tick(deps)`.
* `crates/coordinator/src/bin/kubeclaw-coordinator.rs`: `K8sJobRunner::new`
  wiring; the TEST-ONLY seeding flags (`--tool-uses`, `--tool-identity-claims`,
  `--register-tool-resources`) and the `INSERT INTO tool_manifest ...` upsert
  that gains the new column and flag.

## Corrections from planning (2026-10-07; binding over earlier sections)

- P1 `BgObservation::Finished` carries `fed: bool`; a terminated container that was never fed is a start failure (§9.2 row 7).
- P2 `tool_job_identity` takes an explicit ttl; background Jobs pass effective deadline + 60 s (foreground keeps timeout_seconds + 15 s), so the identity file never expires before the Job's deadline.
- P3 Log read over the limit: a `pods/log` read with `limit_bytes = 8 MiB + 1` may cut mid-UTF-8; a decode error whose raw byte length exceeds 8 MiB maps to "tool output too large"; a short undecodable log is a definitive failure (never retried).
- P4 Pod phase `Unknown`: fed ⇒ treated as `Running{fed:true}` (keep polling until the deadline), not fed ⇒ `Pending` (start bound applies).
- P5 Job-source admission reads the original principal's status explicitly and refuses `PrincipalDisabled`.
- P6 A tool name that is not a valid Kubernetes label value (leading `_`, > 63 chars) makes the apiserver refuse the Job; the start path maps this to a failed start ("the tool could not be run"), never an error that ends the turn (risk 204).
- P7 Mutation 7 is "global lock made per-transaction" (the lock-order mutant cannot be killed); the cap race test uses 8 distinct principals.
- P8 A follow-up (G5b and G5c alike) is started only while its channel instance has a live adapter session (`OutboundSink::has_session`); otherwise delivery defers with the normal counted backoff, before the quota peek, slot and lease. After a coordinator restart a result therefore waits for the adapter and is delivered once, with no wasted LLM call. `UnknownInstance` after the check cannot occur (the registry never forgets an instance); if it did, the injection is already committed, so it is logged as an error, not deferred.
- P11 Risk 204 (spec section 21 and PROJECT-STATE) carries the label-name sentence of P6, and says that for a background tool the task (not the call) fails with the text delivered in the follow-up; risk 206 notes that ended-but-unreaped Jobs do not count against the cap; risks 209 (hard user delete orphans Jobs) and 210 (an unfed Job waits out the start bound after a restart) are added.
- P10 Bounded ticks: every runner call in reconcile, reap and the supervisor loop has a timeout (observe/delete 10 s, collect 30 s, `RunnerBounds`); reconcile and reap together obey a 20 s tick budget (leftover rows wait for the next tick; a timed-out call is exactly an errored call); the reconciler never retries a failing database write inline (`finish_with` with no backoffs: the next tick re-collects), only the detached supervisor keeps the 1+5+15 s backoffs; `task_tick` runs sweep, then delivery, then reconcile/reap, so a degraded Kubernetes API can never delay a delivery or the next schedule fire. A result completed by reconcile is therefore delivered by the next tick (about 5 s later).
- P9 Disabled principal: the sweeper's fourth step (`cancel_disabled_principal_jobs`) cancels running `job` rows whose user is not `active` (`system:principal_disabled`, audited with a NULL principal, batched, SKIP LOCKED); the reaper then deletes the Job. Capability rows are not touched (their delivery is refused).
